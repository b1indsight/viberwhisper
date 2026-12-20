//! One diagnostic desktop session. Only a confirmation can publish staged audio.
use std::{
    collections::BTreeMap,
    fs,
    path::PathBuf,
    sync::{
        Arc, Mutex, Weak,
        mpsc::{self, SyncSender},
    },
};

use crate::audio::{WavChunk, chunk::encode_i16_wav};
use anyhow::{Result, ensure};
use hound::{WavReader, WavWriter};
use tokio_util::sync::CancellationToken;

enum Message {
    Http(usize, WavChunk),
    Realtime(usize, Vec<i16>),
    Confirm(String, String),
}

type Queue = Mutex<Option<SyncSender<Message>>>;

#[derive(Clone)]
pub(crate) struct Sample(Arc<Queue>);

#[derive(Default)]
pub(crate) struct Archives {
    shutdown: CancellationToken,
    // Weak ownership lets dropping the last session sender cancel an ordinary preview.
    workers: Vec<(Weak<Queue>, std::thread::JoinHandle<()>)>,
}

impl Archives {
    pub(crate) fn begin(&mut self) -> Option<Sample> {
        self.start(crate::core::config::config_dir()?.join("training-samples"))
    }

    fn start(&mut self, root: PathBuf) -> Option<Sample> {
        if self.shutdown.is_cancelled() {
            return None;
        }
        self.workers.retain(|(_, thread)| !thread.is_finished());
        let shutdown = self.shutdown.clone();
        let (tx, rx) = mpsc::sync_channel(8);
        let thread = std::thread::Builder::new()
            .name("training-sample".into())
            .spawn(move || {
                if archive(root, rx, &shutdown).is_err() {
                    tracing::warn!("Training sample archive failed");
                }
            })
            .map_err(|_| tracing::warn!("Training sample worker unavailable"))
            .ok()?;
        let sample = Sample(Arc::new(Mutex::new(Some(tx))));
        self.workers.push((Arc::downgrade(&sample.0), thread));
        Some(sample)
    }

    pub(crate) fn cancel(&self) {
        self.shutdown.cancel();
        // Wake idle receivers even if a detached recognition worker still owns a sender.
        for (queue, _) in &self.workers {
            if let Some(queue) = queue.upgrade() {
                queue.lock().unwrap().take();
            }
        }
    }

    pub(crate) fn shutdown(&mut self) {
        self.cancel();
        for (_, thread) in self.workers.drain(..) {
            if thread.join().is_err() {
                tracing::warn!("Training sample worker panicked");
            }
        }
    }
}

impl Sample {
    fn send(&self, message: Message) {
        let mut sender = self.0.lock().unwrap();
        let terminal = matches!(message, Message::Confirm(..));
        if let Some(tx) = sender.as_ref() {
            if tx.try_send(message).is_err() {
                tracing::warn!("Training sample queue unavailable");
                *sender = None;
            } else if terminal {
                *sender = None;
            }
        }
    }

    pub(crate) fn http(&self, index: usize, wav: WavChunk) {
        self.send(Message::Http(index, wav));
    }

    pub(crate) fn realtime(&self, index: usize, pcm: Vec<i16>) {
        self.send(Message::Realtime(index, pcm));
    }

    pub(crate) fn confirm(&self, transcript: &str, confirmed: &str) {
        self.send(Message::Confirm(transcript.into(), confirmed.into()));
    }
}

fn archive(root: PathBuf, rx: mpsc::Receiver<Message>, shutdown: &CancellationToken) -> Result<()> {
    fs::create_dir_all(&root)?;
    let staging = tempfile::Builder::new()
        .prefix(".pending-")
        .tempdir_in(&root)?;
    let dir = staging.path();
    let mut parts = BTreeMap::new();
    for message in rx {
        if shutdown.is_cancelled() {
            return Ok(());
        }
        let (index, wav) = match message {
            Message::Http(index, wav) => (index, wav),
            Message::Realtime(index, pcm) => (index, encode_i16_wav(&pcm, 24_000)?),
            Message::Confirm(original, edited) => {
                if parts.is_empty() {
                    return Ok(());
                }
                let audio = dir.join("audio.wav");
                if parts.len() == 1 {
                    fs::rename(parts.into_values().next().unwrap(), audio)?;
                } else {
                    concatenate(parts, audio, shutdown)?;
                    if shutdown.is_cancelled() {
                        return Ok(());
                    }
                }
                fs::write(dir.join("transcript.txt"), original)?;
                fs::write(dir.join("confirmed.txt"), edited)?;
                let suffix = dir.file_name().unwrap().to_string_lossy();
                let name = format!(
                    "{}-{}",
                    chrono::Local::now().format("%Y%m%d-%H%M%S"),
                    suffix.trim_start_matches(".pending-")
                );
                let destination = root.join(name);
                ensure!(!destination.try_exists()?);
                if shutdown.is_cancelled() {
                    return Ok(());
                }
                fs::rename(dir, destination)?;
                let _ = staging.keep();
                return Ok(());
            }
        };
        let path = dir.join(index.to_string());
        fs::write(&path, wav.shared_bytes())?;
        ensure!(parts.insert(index, path).is_none());
    }
    Ok(())
}

fn concatenate(
    parts: BTreeMap<usize, PathBuf>,
    audio: PathBuf,
    shutdown: &CancellationToken,
) -> Result<()> {
    let mut writer = None;
    for path in parts.into_values() {
        let mut reader = WavReader::open(&path)?;
        if writer.is_none() {
            writer = Some(WavWriter::create(&audio, reader.spec())?);
        }
        let output = writer.as_mut().unwrap();
        ensure!(reader.spec() == output.spec());
        for (index, sample) in reader.samples::<i16>().enumerate() {
            if index % 8192 == 0 && shutdown.is_cancelled() {
                return Ok(());
            }
            output.write_sample(sample?)?;
        }
        drop(reader);
        fs::remove_file(path)?;
    }
    writer.unwrap().finalize()?;
    Ok(())
}

#[cfg(test)]
pub(crate) fn fixture() -> (Sample, impl FnOnce(&str, &str) -> Vec<u8>) {
    let (tx, rx) = mpsc::sync_channel(8);
    let sample = Sample(Arc::new(Mutex::new(Some(tx))));
    (sample, move |original, edited| {
        let root = tempfile::tempdir().unwrap();
        archive(root.path().into(), rx, &CancellationToken::new()).unwrap();
        let mut entries = root.path().read_dir().unwrap();
        let dir = entries.next().unwrap().unwrap().path();
        assert!(entries.next().is_none());
        assert_eq!(dir.read_dir().unwrap().count(), 3);
        assert_eq!(
            fs::read_to_string(dir.join("transcript.txt")).unwrap(),
            original
        );
        assert_eq!(
            fs::read_to_string(dir.join("confirmed.txt")).unwrap(),
            edited
        );
        fs::read(dir.join("audio.wav")).unwrap()
    })
}

#[test]
fn out_of_order_parts_preserve_submitted_samples_and_first_confirmation() {
    let (sample, read) = fixture();
    sample.http(3, encode_i16_wav(&[3, 4], 16000).unwrap());
    sample.http(0, encode_i16_wav(&[1, 2], 16000).unwrap());
    sample.confirm("before", "after\nedit");
    sample.confirm("before", "retry");
    assert_eq!(
        read("before", "after\nedit"),
        encode_i16_wav(&[1, 2, 3, 4], 16000).unwrap().bytes()
    );
}

#[test]
fn cancellation_overflow_and_format_errors_discard_staging() {
    let root = tempfile::tempdir().unwrap();
    for count in [0, 1, 2, 3] {
        let (tx, rx) = mpsc::sync_channel(3);
        let sample = Sample(Arc::new(Mutex::new(Some(tx))));
        for index in 0..count {
            sample.http(index, encode_i16_wav(&[1], 16000 + index as u32).unwrap());
        }
        if count != 1 {
            sample.confirm("before", "after");
        }
        drop(sample);
        assert_eq!(
            archive(root.path().into(), rx, &CancellationToken::new()).is_err(),
            count == 2
        );
        assert_eq!(root.path().read_dir().unwrap().count(), 0);
    }
}

#[test]
fn shutdown_cleans_staging_despite_live_senders_and_keeps_published_samples() {
    use std::time::{Duration, Instant};
    let root = tempfile::tempdir().unwrap();
    let mut archives = Archives::default();
    let published = archives.start(root.path().into()).unwrap();
    published.realtime(0, vec![1, 2]);
    published.confirm("original", "edited");
    let preview = archives.start(root.path().into()).unwrap();
    preview.realtime(0, vec![3, 4]);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let paths: Vec<_> = root
            .path()
            .read_dir()
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        if paths.iter().any(|p| p.join("0").exists())
            && paths.iter().any(|p| {
                !p.file_name().unwrap().to_string_lossy().starts_with('.')
                    && p.join("confirmed.txt").exists()
            })
        {
            break;
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    archives.cancel();
    preview.confirm("late", "late");
    archives.shutdown();
    let mut entries = root.path().read_dir().unwrap();
    let kept = entries.next().unwrap().unwrap().path();
    assert_eq!(
        fs::read_to_string(kept.join("confirmed.txt")).unwrap(),
        "edited"
    );
    assert!(entries.next().is_none());
}

#[test]
fn exit_discards_even_a_queued_confirmation() {
    let root = tempfile::tempdir().unwrap();
    let (tx, rx) = mpsc::sync_channel(3);
    let sample = Sample(Arc::new(Mutex::new(Some(tx))));
    sample.realtime(0, vec![1, 2]);
    sample.realtime(1, vec![3, 4]);
    sample.confirm("original", "edited");
    let shutdown = CancellationToken::new();
    shutdown.cancel();
    archive(root.path().into(), rx, &shutdown).unwrap();
    assert_eq!(root.path().read_dir().unwrap().count(), 0);
}
