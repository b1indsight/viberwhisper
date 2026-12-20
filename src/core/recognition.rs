//! Chooses a recording-session implementation without changing the UI state machine.
use super::{
    config::{ConfigDocument, SecretValue, fields},
    orchestrator::{OrchestratorConfig, SessionError, SessionOrchestrator},
};
use crate::{
    audio::recorder::InputFault,
    dictation::{Confirmation, OfflineDictation, Transcript, config::DictationConfig},
    postprocess::{PostProcessConfig, PostProcessor},
    transcriber::{ApiTranscriber, TranscribeError, Transcriber, TranscriberConfig},
};
use anyhow::Result;
use std::path::PathBuf;
use std::sync::Arc;
use tracing::{error, warn};

/// Both desktop recognition modes and evaluation read the same personal memory file.
pub fn memory_path() -> Option<PathBuf> {
    super::config::config_dir().map(|path| path.join("dictation-memory.json"))
}

#[derive(Debug)]
pub enum RecognitionConfig {
    Http {
        transcriber: TranscriberConfig,
        orchestrator: OrchestratorConfig,
    },
    Realtime {
        settings: DictationConfig,
        key: Option<SecretValue>,
        language: Option<String>,
    },
}

pub(crate) enum OfflineRecognizer {
    Http(Box<ApiTranscriber>),
    Realtime(Box<OfflineDictation>),
}

impl OfflineRecognizer {
    pub(crate) fn transcriber(&self) -> &dyn Transcriber {
        match self {
            Self::Http(api) => api.as_ref(),
            Self::Realtime(offline) => offline.as_ref(),
        }
    }
}

impl RecognitionConfig {
    pub(crate) fn cleanup(&self, document: &ConfigDocument) -> Result<PostProcessConfig> {
        match self {
            Self::Http { .. } => PostProcessConfig::from_config(document),
            Self::Realtime { .. } => Ok(PostProcessConfig::Disabled),
        }
    }

    /// Setup verifies individual chunks. File conversion keeps a continuous Realtime stream.
    pub(crate) fn build_offline(self) -> Result<OfflineRecognizer> {
        Ok(match self {
            Self::Http { transcriber, .. } => {
                OfflineRecognizer::Http(Box::new(ApiTranscriber::new(transcriber)?))
            }
            Self::Realtime {
                mut settings,
                key,
                language,
            } => {
                settings.memory.enabled = false;
                OfflineRecognizer::Realtime(Box::new(OfflineDictation::new(
                    settings, key, language,
                )?))
            }
        })
    }

    pub(crate) fn from_config(document: &ConfigDocument, raw_capture: bool) -> Result<Self> {
        if document.dictation.enabled && !raw_capture {
            document.dictation.validate()?;
            Ok(Self::Realtime {
                settings: document.dictation.clone(),
                key: document.dictation_key(),
                language: document.transcription.language.clone(),
            })
        } else {
            Ok(Self::Http {
                transcriber: TranscriberConfig::from_config(document)?,
                orchestrator: document
                    .select(fields::TranscriptionLanguage, OrchestratorConfig::new),
            })
        }
    }

    pub fn is_realtime(&self) -> bool {
        matches!(self, Self::Realtime { .. })
    }

    #[cfg(feature = "dev-tools")]
    pub(crate) fn metadata(&self) -> Option<crate::transcriber::TranscriberMetadata> {
        match self {
            Self::Http { transcriber, .. } => Some(transcriber.metadata()),
            _ => None,
        }
    }

    pub(crate) fn build(self) -> Result<SessionOrchestrator> {
        self.build_with_memory_path(memory_path())
    }

    /// File evaluation supplies isolated storage; desktop keeps its discovered path.
    pub fn build_with_memory_path(self, path: Option<PathBuf>) -> Result<SessionOrchestrator> {
        match self {
            Self::Http {
                transcriber,
                orchestrator,
            } => {
                let transcriber = Arc::new(ApiTranscriber::new(transcriber)?);
                Ok(SessionOrchestrator::new(transcriber, orchestrator))
            }
            Self::Realtime {
                settings,
                key,
                language,
            } => SessionOrchestrator::new_realtime(settings, key, path, language),
        }
    }
}

/// Editable final text and the capability to learn only after successful acceptance.
#[derive(Debug)]
pub struct FinalizedTranscription {
    pub text: String,
    pub warning: Option<String>,
    pub confirmation: Option<Confirmation>,
}

impl From<(String, Option<String>)> for FinalizedTranscription {
    fn from((text, warning): (String, Option<String>)) -> Self {
        Self {
            text,
            warning,
            confirmation: None,
        }
    }
}

/// Map only trusted categories to UI text. Provider bodies can contain audio,
/// transcript fragments, endpoint credentials or other sensitive details.
fn recognition_warning(error: &TranscribeError) -> &'static str {
    match error {
        TranscribeError::Api {
            status: 401 | 403, ..
        } => "服务认证失败，请检查 API 密钥和访问权限。",
        TranscribeError::Api { status: 429, .. } => "识别服务请求受限，请稍后重试。",
        TranscribeError::Api {
            status: 500..=599, ..
        } => "识别服务暂时不可用。",
        TranscribeError::Api { .. } | TranscribeError::Service(_) => {
            "识别服务拒绝了请求，请检查服务配置。"
        }
        TranscribeError::Network(_) => "无法连接识别服务，请检查网络和服务地址。",
        TranscribeError::InvalidResponse(_) => "识别服务返回了无法解析的结果。",
        TranscribeError::Backlog => "待识别的音频积压过多。",
        TranscribeError::Internal(_) => "本地音频处理失败。",
        TranscribeError::Timeout => "识别等待超时。",
    }
}

fn interrupted(text: String, reason: &str) -> (String, Option<String>) {
    let action = if text.trim().is_empty() {
        "\n按 Esc 关闭或重新开始录音。"
    } else {
        "结果可能不完整，请核对后输入。"
    };
    (text, Some(format!("{reason}{action}")))
}

/// Shared desktop finalization, retaining warnings when no text can be delivered.
pub fn finish_transcription(
    result: Result<Transcript, SessionError>,
    post_processor: &PostProcessor,
) -> Option<FinalizedTranscription> {
    let (result, mut confirmation) = match result {
        Ok(transcript) => (Ok(transcript.text), transcript.confirmation),
        Err(error) => (Err(error), None),
    };
    let prepared = match result {
        Ok(stt_text) => {
            let processed = crate::postprocess::cleanup_or_original(stt_text, |text| {
                post_processor.process_for_delivery(text)
            })?;
            confirmation = processed.confirmation.or(confirmation);
            Some((processed.text, None))
        }
        Err(SessionError::NoChunks | SessionError::Cancelled) => None,
        Err(SessionError::RecognitionFailure(error)) => {
            Some(interrupted(String::new(), recognition_warning(&error)))
        }
        Err(SessionError::Routing(error)) => {
            error!(error = %error, "Session routing failed while finalizing");
            None
        }
        Err(SessionError::InputFailure {
            error,
            partial_text,
        }) => {
            error!(%error, "Recording input is incomplete");
            let reason = match error {
                InputFault::Stream => "麦克风输入中断，请检查设备连接。",
                InputFault::Overflow => "音频积压过多，录音已停止。",
                InputFault::Processing(_) => "录音数据处理失败。",
            };
            Some(interrupted(partial_text, reason))
        }
        Err(SessionError::PartialFailure {
            errors,
            partial_text,
        }) => {
            error!(
                failed_chunks = errors.len(),
                "Partial transcription failure"
            );
            let reason = errors
                .first()
                .map_or("识别失败。", |(_, error)| recognition_warning(error));
            Some(interrupted(partial_text, reason))
        }
        Err(SessionError::ConvergenceTimeout {
            pending_count,
            partial_text,
        }) => {
            warn!(pending_count, "Convergence timeout");
            Some(interrupted(
                partial_text,
                recognition_warning(&TranscribeError::Timeout),
            ))
        }
    };
    prepared
        .filter(|(text, warning)| !text.trim().is_empty() || warning.is_some())
        .map(|(text, warning)| FinalizedTranscription {
            text: if text.trim().is_empty() {
                String::new()
            } else {
                text
            },
            warning,
            confirmation,
        })
}
