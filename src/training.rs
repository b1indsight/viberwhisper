//! One diagnostic desktop session. Only a confirmation can publish staged audio.
use std::{
    collections::BTreeMap,
    fs,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        mpsc::{self, SyncSender},
    },
};

use crate::audio::{WavChunk, chunk::encode_i16_wav};
use anyhow::{Result, ensure};
use hound::{WavReader, WavWriter};

enum Message {
    Http(usize, WavChunk),
    Realtime(usize, Vec<i16>),
    Confirm(String, String),
}

#[derive(Clone)]
pub(crate) struct Sample(Arc<Mutex<Option<SyncSender<Message>>>>);

impl Sample {
    pub(crate) fn begin() -> Option<Self> {
        let root = crate::core::config::config_dir()?.join("training-samples");
        let (tx, rx) = mpsc::sync_channel(8);
        std::thread::Builder::new()
            .name("training-sample".into())
            .spawn(move || {
                if archive(root, rx).is_err() {
                    tracing::warn!("Training sample archive failed");
                }
            })
            .map_err(|_| tracing::warn!("Training sample worker unavailable"))
            .ok()?;
        Some(Self(Arc::new(Mutex::new(Some(tx)))))
    }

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

fn archive(root: PathBuf, rx: mpsc::Receiver<Message>) -> Result<()> {
    fs::create_dir_all(&root)?;
    let staging = tempfile::Builder::new()
        .prefix(".pending-")
        .tempdir_in(&root)?;
    let dir = staging.path();
    let mut parts = BTreeMap::new();
    for message in rx {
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
                    concatenate(parts, audio)?;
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

fn concatenate(parts: BTreeMap<usize, PathBuf>, audio: PathBuf) -> Result<()> {
    let mut writer = None;
    for path in parts.into_values() {
        let mut reader = WavReader::open(&path)?;
        if writer.is_none() {
            writer = Some(WavWriter::create(&audio, reader.spec())?);
        }
        let output = writer.as_mut().unwrap();
        ensure!(reader.spec() == output.spec());
        for sample in reader.samples::<i16>() {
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
        archive(root.path().into(), rx).unwrap();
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
        assert_eq!(archive(root.path().into(), rx).is_err(), count == 2);
        assert_eq!(root.path().read_dir().unwrap().count(), 0);
    }
}
