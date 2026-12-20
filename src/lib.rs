mod audio;
mod core;
#[cfg(feature = "dev-tools")]
pub mod development;
mod dictation;
mod history;
mod input;
mod platform;
mod postprocess;
mod session;
mod text;
#[cfg(feature = "diagnostic-logs")]
mod training;
mod transcriber;
mod ui;

pub use core::{run, run_desktop};

#[cfg(feature = "integration")]
pub use ui::preview_demo::run_preview_demo;
