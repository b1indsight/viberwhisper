use std::sync::Arc;

use anyhow::Result;
use rdev::EventType;

use crate::input::hotkey::HotkeyPolicy;
use crate::input::tray::TrayPolicy;
use crate::input::typer::TextTyper;
use crate::platform::ValidatedFocus;

pub(crate) type HotkeyFilter = Box<dyn Fn(EventType) -> Option<EventType> + Send + 'static>;

/// Private contract implemented by the one backend selected for the build target.
pub(crate) trait PlatformBackend: 'static {
    type Hotkeys: HotkeyPolicy;
    type Tray: TrayPolicy;

    fn text_typer_and_hotkey_filter() -> (Arc<dyn TextTyper<ValidatedFocus>>, HotkeyFilter);
    fn copy_to_clipboard(text: &str) -> Result<()>;
    /// Read synchronously in the input callback; native hit testing stays on the target worker.
    fn pointer_location() -> Option<(f64, f64)>;
}
