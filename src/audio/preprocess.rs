//! Shared speech detection for sealed segments and loudness adjustment for HTTP.

use std::io::Cursor;

use anyhow::{Result, ensure};
use hound::{SampleFormat, WavReader, WavSpec};
use tracing::{info, warn};

use super::{MAX_CHUNK_SIZE_BYTES, WavChunk, contains_audible_window, vad};

/// Only positive evidence permits upload. Keep detection errors distinct from silence.
fn speech_pcm(chunk: &WavChunk) -> Result<Option<DecodedWav>> {
    if !contains_audible_window(chunk)? {
        info!("Skipping effectively silent audio chunk");
        return Ok(None);
    }
    let pcm = DecodedWav::read(chunk)?;
    let speech = chunk
        .speech
        .map_or_else(|| vad::contains_speech(&pcm), Ok)?;
    if !speech {
        info!("Skipping audio chunk without detected speech");
        return Ok(None);
    }
    Ok(Some(pcm))
}

/// Check a sealed Realtime segment when streaming analysis has not opened the upload.
pub(crate) fn contains_speech_for_dictation(chunk: &WavChunk) -> Result<bool> {
    Ok(speech_pcm(chunk)?.is_some())
}

/// Returns one immutable HTTP payload for retries, `None` for non-speech, or a detection error.
pub fn prepare_for_transcription(chunk: &WavChunk) -> Result<Option<WavChunk>> {
    let Some(pcm) = speech_pcm(chunk)? else {
        return Ok(None);
    };
    Ok(Some(pcm.adjust(chunk).unwrap_or_else(|error| {
        warn!(%error, "Could not adjust audio loudness; preserving original upload");
        chunk.clone()
    })))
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
    fn both_backends_reject_audible_non_speech_across_the_frame_boundary() {
        // A click on key release can be shorter than one VAD frame. At 48 kHz
        // even 1,535 samples round up to a complete frame during resampling.
        for samples in [480, 1_535, 1_536] {
            let tail = encode_i16_wav(&vec![1_000; samples], 48_000).unwrap();
            assert!(contains_audible_window(&tail).unwrap());
            assert!(prepare_for_transcription(&tail).unwrap().is_none());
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
                prepare_for_transcription(&cached).unwrap().is_some(),
                speech
            );
        }
        let silent = encode_i16_wav(&[0; 800], 16_000)
            .unwrap()
            .with_speech(Some(true));
        assert!(!contains_speech_for_dictation(&silent).unwrap());
        assert!(prepare_for_transcription(&silent).unwrap().is_none());
    }

    #[test]
    fn silence_precedes_vad_but_an_unclassifiable_sound_is_an_error() {
        // Even a 20 ms tail at an unsupported rate cannot bypass detection.
        let silent = encode_i16_wav(&[0; 80], 4_000).unwrap();
        assert!(prepare_for_transcription(&silent).unwrap().is_none());
        let audible = encode_i16_wav(&[1_000; 80], 4_000).unwrap();
        for err in [
            prepare_for_transcription(&audible).unwrap_err(),
            contains_speech_for_dictation(&audible).unwrap_err(),
        ] {
            assert!(err.to_string().contains("unsupported VAD input rate"));
        }
    }
}
