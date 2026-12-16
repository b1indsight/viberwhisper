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
    fn cached_segment_evidence_skips_inference_but_not_energy_validation() {
        // Whole-segment VAD rejects 4 kHz, so either cached decision would
        // fail if the shared gate unnecessarily ran inference a second time.
        let audible = encode_i16_wav(&[1_000; 80], 4_000).unwrap();
        let err = contains_speech_for_dictation(&audible).unwrap_err();
        assert!(err.to_string().contains("unsupported VAD input rate"));
        for speech in [false, true] {
            let cached = audible.clone().with_speech(Some(speech));
            assert_eq!(speech_pcm(&cached).unwrap().is_some(), speech);
        }
        let silent = encode_i16_wav(&[0; 80], 4_000).unwrap();
        assert!(speech_pcm(&silent).unwrap().is_none());
        let cached = silent.with_speech(Some(true));
        assert!(speech_pcm(&cached).unwrap().is_none());
    }
}
