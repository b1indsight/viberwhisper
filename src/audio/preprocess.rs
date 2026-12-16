//! Shared upload preparation with separate Realtime and HTTP fallback policies.

use std::io::Cursor;

use anyhow::{Result, ensure};
use hound::{SampleFormat, WavReader, WavSpec};
use tracing::{info, warn};

use super::{MAX_CHUNK_SIZE_BYTES, WavChunk, contains_audible_window, vad};

/// Check a sealed Realtime segment when streaming analysis has not opened the upload.
pub(crate) fn contains_speech_for_dictation(chunk: &WavChunk) -> Result<bool> {
    if !contains_audible_window(chunk)? {
        return Ok(false);
    }
    let pcm = DecodedWav::read(chunk)?;
    chunk
        .speech
        .map_or_else(|| vad::contains_speech(&pcm, vad::ShortInput::Classify), Ok)
}

/// Returns `None` for silence/non-speech, otherwise one immutable payload for all retries.
pub fn prepare_for_transcription(chunk: &WavChunk) -> Option<WavChunk> {
    prepare_with_vad(chunk, |pcm| {
        vad::contains_speech(pcm, vad::ShortInput::Accept)
    })
}

fn prepare_with_vad(
    chunk: &WavChunk,
    classify: impl FnOnce(&DecodedWav) -> Result<bool>,
) -> Option<WavChunk> {
    match contains_audible_window(chunk) {
        Ok(false) => {
            info!("Skipping effectively silent audio chunk");
            return None;
        }
        Ok(true) => {}
        Err(error) => {
            warn!(%error, "Could not classify audio signal; preserving original upload");
            return Some(chunk.clone());
        }
    }
    let pcm = match DecodedWav::read(chunk) {
        Ok(pcm) => pcm,
        Err(error) => {
            warn!(%error, "Could not decode audio for preprocessing; preserving original upload");
            return Some(chunk.clone());
        }
    };
    match chunk.speech.map_or_else(|| classify(&pcm), Ok) {
        Ok(false) => {
            info!("Skipping audio chunk without detected speech");
            return None;
        }
        Ok(true) => {}
        Err(error) => warn!(%error, "Voice detection unavailable; continuing transcription"),
    }
    Some(pcm.adjust(chunk).unwrap_or_else(|error| {
        warn!(%error, "Could not adjust audio loudness; preserving original upload");
        chunk.clone()
    }))
}

/// Fully validated, interleaved samples normalized to digital full scale.
pub(super) struct DecodedWav {
    pub(super) spec: WavSpec,
    pub(super) samples: Vec<f64>,
}

impl DecodedWav {
    pub(super) fn read(chunk: &WavChunk) -> Result<Self> {
        ensure!(
            chunk.len() as u64 <= MAX_CHUNK_SIZE_BYTES,
            "audio exceeds chunk byte limit"
        );
        let mut reader = WavReader::new(Cursor::new(chunk.shared_bytes()))?;
        let spec = reader.spec();
        ensure!(
            spec.channels > 0 && spec.sample_rate > 0,
            "invalid WAV channel count or sample rate"
        );
        let declared = reader.len() as usize;
        ensure!(
            declared.is_multiple_of(usize::from(spec.channels)),
            "incomplete audio frame"
        );
        // Do not trust header lengths to reserve unbounded memory on malformed input.
        ensure!(declared <= chunk.len(), "invalid WAV sample count");
        let samples = match spec.sample_format {
            SampleFormat::Int => {
                ensure!(
                    matches!(spec.bits_per_sample, 8 | 16 | 24 | 32),
                    "unsupported integer WAV depth"
                );
                let scale = 2_f64.powi(i32::from(spec.bits_per_sample) - 1);
                reader
                    .samples::<i32>()
                    .map(|s| s.map(|v| f64::from(v) / scale))
                    .collect::<Result<Vec<_>, _>>()?
            }
            SampleFormat::Float => {
                ensure!(spec.bits_per_sample == 32, "unsupported float WAV depth");
                reader
                    .samples::<f32>()
                    .map(|s| s.map(f64::from))
                    .collect::<Result<Vec<_>, _>>()?
            }
        };
        ensure!(samples.len() == declared, "truncated WAV samples");
        ensure!(
            samples.iter().all(|s| s.is_finite()),
            "non-finite audio sample"
        );
        Ok(Self { spec, samples })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::chunk::encode_i16_wav;

    #[test]
    fn short_tail_policy_uses_source_duration_before_resampling() {
        // Releasing the key one sample before 32 ms at 48 kHz still produces
        // 512 resampled samples. Only HTTP preserves that audible tail by default.
        for samples in [1_535, 1_536] {
            let tail = encode_i16_wav(&vec![1_000; samples], 48_000).unwrap();
            assert!(contains_audible_window(&tail).unwrap());
            assert_eq!(prepare_for_transcription(&tail).is_some(), samples < 1_536);
            assert!(!contains_speech_for_dictation(&tail).unwrap());
        }
    }

    #[test]
    fn cached_segment_evidence_skips_inference_but_not_energy_validation() {
        // Recorder evidence belongs to this immutable WAV; HTTP and Realtime
        // must not start a second detector with a different recurrent state.
        let audible = encode_i16_wav(&[1_000; 800], 16_000).unwrap();
        for speech in [false, true] {
            let cached = audible.clone().with_speech(Some(speech));
            assert_eq!(cached.shared_bytes(), audible.shared_bytes());
            assert_eq!(contains_speech_for_dictation(&cached).unwrap(), speech);
            assert_eq!(
                prepare_with_vad(&cached, |_| panic!("cached evidence must skip inference"))
                    .is_some(),
                speech
            );
        }
        let silent = encode_i16_wav(&[0; 800], 16_000)
            .unwrap()
            .with_speech(Some(true));
        assert!(!contains_speech_for_dictation(&silent).unwrap());
        assert!(prepare_with_vad(&silent, |_| panic!("silence must skip inference")).is_none());
    }

    #[test]
    fn silence_precedes_vad_and_vad_failure_still_prepares_upload() {
        let silent = encode_i16_wav(&[0; 800], 16_000).unwrap();
        assert!(prepare_with_vad(&silent, |_| panic!("silence must skip inference")).is_none());
        let audible = encode_i16_wav(&[1_000; 800], 16_000).unwrap();
        assert!(prepare_with_vad(&audible, |_| Ok(false)).is_none());
        let prepared = prepare_with_vad(&audible, |_| anyhow::bail!("inference failed")).unwrap();
        assert_eq!(DecodedWav::read(&prepared).unwrap().samples.len(), 800);
        assert!(DecodedWav::read(&prepared).unwrap().samples[0] > 0.09);
    }
}
