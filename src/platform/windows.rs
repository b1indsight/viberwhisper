use std::sync::Arc;
use std::{fs::OpenOptions, io, os::windows::io::AsRawHandle};

use anyhow::{Result, bail, ensure};
use rdev::Key;
use windows_sys::Win32::System::Threading::GetCurrentProcess;
use windows_sys::Win32::UI::HiDpi::{
    AreDpiAwarenessContextsEqual, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    GetDpiAwarenessContextForProcess, GetThreadDpiAwarenessContext, SetProcessDpiAwarenessContext,
};

use super::backend::{HotkeyFilter, PlatformBackend};
use crate::input::hotkey::HotkeyPolicy;
use crate::input::tray::TrayPolicy;
use crate::input::typer::TextTyper;
use crate::platform::ValidatedFocus;
use tracing::info;

mod clipboard;
#[cfg(not(test))]
pub(super) mod gain;
pub(super) mod preview;

pub(crate) struct WindowsBackend;
pub(crate) struct WindowsHotkeys;
pub(crate) struct WindowsTray;

struct WindowsTyper;

pub(super) fn initialize_dpi_awareness() -> Result<()> {
    // winit initializes DPI only when its event loop is built; first-run and explicit setup
    // create HWNDs earlier. Accept an already-established PMv2 context, but never silently
    // continue with an incompatible manifest/host context and bitmap-scaled native dialogs.
    // SAFETY: The context is a documented constant and GetCurrentProcess returns a valid handle.
    unsafe {
        let initialized = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let error = io::Error::last_os_error();
        ensure!(
            AreDpiAwarenessContextsEqual(
                GetDpiAwarenessContextForProcess(GetCurrentProcess()),
                DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
            ) != 0,
            "Windows Per-Monitor V2 DPI initialization failed (result {initialized}): {error}"
        );
        ensure!(
            AreDpiAwarenessContextsEqual(
                GetThreadDpiAwarenessContext(),
                DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
            ) != 0,
            "Windows UI thread does not use Per-Monitor V2 DPI awareness"
        );
    }
    Ok(())
}

pub(super) fn prepare_desktop_output() -> io::Result<()> {
    redirect_standard_handle(ffi::STD_OUTPUT_HANDLE)?;
    redirect_standard_handle(ffi::STD_ERROR_HANDLE)
}

fn redirect_standard_handle(identifier: u32) -> io::Result<()> {
    let sink = OpenOptions::new().write(true).open("NUL")?;
    // SAFETY: `sink` owns a valid Windows handle. SetStdHandle stores the handle value for later
    // process-wide use, so the file is deliberately kept alive for the rest of the process.
    if unsafe { ffi::SetStdHandle(identifier, sink.as_raw_handle()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    std::mem::forget(sink);
    Ok(())
}

pub(super) fn show_startup_error(error: &anyhow::Error) {
    let title = nul_terminated_utf16("ViberWhisper startup failed");
    let message = nul_terminated_utf16(&format!("ViberWhisper could not start:\n\n{error:#}"));
    // SAFETY: Both buffers are live, NUL-terminated UTF-16 for the duration of the call, and a
    // null owner is valid for a process-level startup error dialog.
    unsafe {
        ffi::MessageBoxW(
            std::ptr::null_mut(),
            message.as_ptr(),
            title.as_ptr(),
            ffi::MB_OK | ffi::MB_ICONERROR | ffi::MB_SETFOREGROUND,
        );
    }
}

fn nul_terminated_utf16(text: &str) -> Vec<u16> {
    text.encode_utf16()
        .map(|unit| if unit == 0 { 0xfffd } else { unit })
        .chain(std::iter::once(0))
        .collect()
}

impl PlatformBackend for WindowsBackend {
    type Hotkeys = WindowsHotkeys;
    type Tray = WindowsTray;

    fn text_typer_and_hotkey_filter() -> (Arc<dyn TextTyper<ValidatedFocus>>, HotkeyFilter) {
        (Arc::new(WindowsTyper), Box::new(Some))
    }

    fn pointer_location() -> Option<(f64, f64)> {
        let mut point = windows_sys::Win32::Foundation::POINT::default();
        // The low-level mouse callback records pixels before its event reaches the worker.
        // Do not inherit DPI virtualization from the hook thread or the clicked application.
        (unsafe { windows_sys::Win32::UI::WindowsAndMessaging::GetPhysicalCursorPos(&mut point) }
            != 0)
            .then_some((f64::from(point.x), f64::from(point.y)))
    }

    fn copy_to_clipboard(text: &str) -> Result<()> {
        clipboard::set_text(text).map_err(Into::into)
    }
}

impl HotkeyPolicy for WindowsHotkeys {
    fn unsupported_reason(key: Key) -> Option<&'static str> {
        match key {
            Key::MetaRight => Some("the current rdev Windows backend does not emit RIGHTMETA"),
            Key::Function => Some("Windows does not expose the Fn key to rdev"),
            Key::KpReturn => {
                Some("the current rdev Windows backend cannot distinguish it from ENTER")
            }
            _ => None,
        }
    }

    fn pair_conflict(first: Option<Key>, second: Option<Key>) -> Option<&'static str> {
        matches!(
            (first, second),
            (Some(Key::ControlLeft), Some(Key::AltGr)) | (Some(Key::AltGr), Some(Key::ControlLeft))
        )
        .then_some(
            "LEFTCTRL and RIGHTALT cannot be used together because Windows AltGr emits both keys",
        )
    }

    fn additional_warning(key: Key) -> Option<&'static str> {
        (key == Key::ControlLeft)
            .then_some("LEFTCTRL may also be emitted when Windows handles RIGHTALT as AltGr")
    }
}

impl TrayPolicy for WindowsTray {
    fn idle_icon_is_template() -> bool {
        false
    }

    #[cfg(not(test))]
    fn prepare_application() -> Result<()> {
        Ok(())
    }

    #[cfg(not(test))]
    fn double_click_interval() -> Option<std::time::Duration> {
        Some(std::time::Duration::from_millis(
            unsafe { ffi::GetDoubleClickTime() } as u64,
        ))
    }

    #[cfg(not(test))]
    fn set_icon(
        tray_icon: &tray_icon::TrayIcon,
        icon: tray_icon::Icon,
        _is_template: bool,
    ) -> tray_icon::Result<()> {
        tray_icon.set_icon(Some(icon))
    }
}

fn unicode_events(text: &str) -> Vec<(u16, bool)> {
    text.encode_utf16()
        .flat_map(|code_unit| [(code_unit, false), (code_unit, true)])
        .collect()
}

impl TextTyper<ValidatedFocus> for WindowsTyper {
    fn type_text(&self, text: &str) -> Result<()> {
        self.type_text_checked(text, &|| Ok(Default::default()))
    }

    fn type_text_checked(
        &self,
        text: &str,
        validate: &dyn Fn() -> Result<ValidatedFocus>,
    ) -> Result<()> {
        // Give the target window time to regain focus
        std::thread::sleep(std::time::Duration::from_millis(100));
        let events = unicode_events(text);
        if events.is_empty() {
            return Ok(());
        }

        let mut inputs: Vec<ffi::INPUT> = events
            .into_iter()
            .map(|(code_unit, key_up)| ffi::make_key_input(code_unit, key_up))
            .collect();

        validate()?;
        let sent = unsafe {
            ffi::SendInput(
                inputs.len() as u32,
                inputs.as_mut_ptr(),
                std::mem::size_of::<ffi::INPUT>() as i32,
            )
        };

        if sent as usize != inputs.len() {
            if sent > 0 {
                return Err(crate::input::typer::PartialTextDelivery.into());
            }
            bail!("SendInput only sent {}/{} events", sent, inputs.len());
        }

        info!(chars = text.chars().count(), "Text typed");
        Ok(())
    }
}

#[allow(clippy::upper_case_acronyms)]
mod ffi {
    use std::ffi::c_void;
    use std::mem::ManuallyDrop;

    pub const INPUT_KEYBOARD: u32 = 1;
    pub const KEYEVENTF_UNICODE: u32 = 0x0004;
    pub const KEYEVENTF_KEYUP: u32 = 0x0002;
    pub const MB_OK: u32 = 0x0000;
    pub const MB_ICONERROR: u32 = 0x0010;
    pub const MB_SETFOREGROUND: u32 = 0x0001_0000;
    pub const STD_OUTPUT_HANDLE: u32 = -11_i32 as u32;
    pub const STD_ERROR_HANDLE: u32 = -12_i32 as u32;

    #[repr(C)]
    #[derive(Clone, Copy)]
    #[allow(non_snake_case)]
    pub struct KEYBDINPUT {
        pub wVk: u16,
        pub wScan: u16,
        pub dwFlags: u32,
        pub time: u32,
        pub dwExtraInfo: usize,
    }

    #[repr(C)]
    pub union INPUT_UNION {
        pub ki: ManuallyDrop<KEYBDINPUT>,
        pub _padding: [u8; 32],
    }

    #[repr(C)]
    pub struct INPUT {
        pub r#type: u32,
        pub _union: INPUT_UNION,
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        pub fn SendInput(nInputs: u32, pInputs: *mut INPUT, cbSize: i32) -> u32;
        #[cfg(not(test))]
        pub fn GetDoubleClickTime() -> u32;
        pub fn MessageBoxW(
            hWnd: *mut c_void,
            lpText: *const u16,
            lpCaption: *const u16,
            uType: u32,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        pub fn SetStdHandle(nStdHandle: u32, hHandle: *mut c_void) -> i32;
    }

    pub fn make_key_input(scan_code: u16, key_up: bool) -> INPUT {
        let flags = if key_up {
            KEYEVENTF_UNICODE | KEYEVENTF_KEYUP
        } else {
            KEYEVENTF_UNICODE
        };
        INPUT {
            r#type: INPUT_KEYBOARD,
            _union: INPUT_UNION {
                ki: ManuallyDrop::new(KEYBDINPUT {
                    wVk: 0,
                    wScan: scan_code,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                }),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::config::InputSection;
    use crate::input::hotkey::HotkeyConfig;

    #[test]
    fn windows_policy_owns_altgr_key_and_icon_rules() {
        let error = HotkeyConfig::from_section::<WindowsHotkeys>(&InputSection {
            hold_hotkey: "LEFTCTRL".to_string(),
            toggle_hotkey: "RIGHTALT".to_string(),
        })
        .unwrap_err();

        assert!(error.to_string().contains("Windows AltGr emits both keys"));
        for key in [Key::MetaRight, Key::Function, Key::KpReturn] {
            assert!(WindowsHotkeys::unsupported_reason(key).is_some(), "{key:?}");
        }
        assert!(WindowsHotkeys::additional_warning(Key::ControlLeft).is_some());
        assert_eq!(WindowsHotkeys::additional_warning(Key::AltGr), None);
        assert!(!WindowsTray::idle_icon_is_template());
    }

    #[test]
    fn unicode_input_pairs_each_utf16_unit_including_surrogates() {
        assert_eq!(
            unicode_events("A😀"),
            vec![
                (0x0041, false),
                (0x0041, true),
                (0xd83d, false),
                (0xd83d, true),
                (0xde00, false),
                (0xde00, true),
            ]
        );
    }
}
