use std::cell::{Cell, RefCell};
use std::ptr::{null, null_mut};
use std::sync::OnceLock;

use anyhow::{Result, anyhow, ensure};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, COLOR_WINDOW, COLOR_WINDOWTEXT, CreateFontIndirectW, CreateRoundRectRgn, DC_BRUSH,
    DC_PEN, DT_CALCRECT, DT_EDITCONTROL, DT_EXPANDTABS, DT_NOPREFIX, DT_WORDBREAK, DeleteObject,
    DrawTextW, EndPaint, FillRect, GetDC, GetStockObject, GetSysColor, GetTextMetricsW, HDC, HFONT,
    PAINTSTRUCT, RDW_ALLCHILDREN, RDW_ERASE, RDW_FRAME, RDW_INVALIDATE, RedrawWindow, ReleaseDC,
    RestoreDC, RoundRect, SaveDC, SelectObject, SetBkColor, SetDCBrushColor, SetDCPenColor,
    SetTextColor, SetWindowRgn, TEXTMETRICW,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW};
use windows_sys::Win32::UI::Controls::{
    EM_EMPTYUNDOBUFFER, EM_GETFIRSTVISIBLELINE, EM_GETLINECOUNT, EM_GETMARGINS, EM_GETRECT,
    EM_GETSEL, EM_LINESCROLL, EM_REPLACESEL, EM_SCROLLCARET, EM_SETLIMITTEXT, EM_SETMODIFY,
    EM_SETREADONLY, EM_SETRECTNP, EM_SETSEL, ShowScrollBar,
};
use windows_sys::Win32::UI::HiDpi::{GetDpiForWindow, SystemParametersInfoForDpi};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, SetFocus, VK_CONTROL, VK_ESCAPE, VK_LWIN, VK_MENU, VK_RETURN, VK_RWIN, VK_SHIFT,
};
use windows_sys::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::platform::preview::{
    ConfirmationKey, DeliveryTarget, DisplayedDestination, PreviewAction, PreviewKey,
    PreviewNotify, PreviewRect, TextPatch, preview_origin, wait_for_activation, wait_for_click,
};

#[path = "preview/position.rs"]
mod position;

#[path = "preview/scrollbar.rs"]
mod scrollbar;

#[cfg(any(test, feature = "integration"))]
#[path = "preview/smoke.rs"]
mod smoke;

#[cfg(test)]
#[path = "preview/geometry_probe.rs"]
mod geometry_probe;

pub(crate) struct NativeTarget {
    window: HWND,
    focus: HWND,
    input: position::Input,
    thread: u32,
    process: u32,
    title: String,
    anchor: Option<PreviewRect>,
}

fn thread_focus(thread: u32) -> Result<HWND> {
    let mut info = GUITHREADINFO {
        cbSize: size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: `info` is correctly sized and live for this call.
    ensure!(
        unsafe { GetGUIThreadInfo(thread, &mut info) } != 0,
        "无法获取原输入框焦点"
    );
    ensure!(!info.hwndFocus.is_null(), "原窗口没有可用的输入焦点");
    Ok(info.hwndFocus)
}

fn reject_password(control: HWND) -> Result<()> {
    let mut name = [0u16; 32];
    // SAFETY: The caller has validated this HWND; `name` is a writable UTF-16 buffer.
    let count = unsafe { GetClassNameW(control, name.as_mut_ptr(), name.len() as i32) };
    if count > 0 && String::from_utf16_lossy(&name[..count as usize]).eq_ignore_ascii_case("Edit") {
        let style = unsafe { GetWindowLongPtrW(control, GWL_STYLE) };
        ensure!(
            style as i32 & ES_PASSWORD == 0,
            "不能向密码输入框写入识别文字"
        );
    }
    Ok(())
}

impl NativeTarget {
    pub(crate) fn capture() -> Result<Self> {
        let mut target = Self::capture_focused()?;
        (target.input, target.anchor) = position::capture(target.thread, target.focus)?;
        target.validate()?;
        Ok(target)
    }

    /// A keyboard switch must be backed by a writable focused editor.
    pub(crate) fn capture_at_stop() -> Result<Self> {
        let target = Self::capture()?;
        ensure!(
            matches!(target.input, position::Input::Editor(_)),
            "未找到可编辑的输入框"
        );
        Ok(target)
    }

    /// Capture only when this release hit the currently focused writable input. A hook
    /// can run before the destination processes the click, so retry that correspondence
    /// on this worker, never by activating a window or waiting for identical samples.
    pub(crate) fn capture_after_click(
        point: (f64, f64),
        occurred_at: std::time::Instant,
    ) -> Result<Self> {
        let mut captured = None;
        wait_for_click(occurred_at, || {
            let mut target = Self::capture_focused()?;
            (target.input, target.anchor) =
                position::capture_after_click(target.thread, target.focus, point)?;
            target.validate()?;
            captured = Some(target);
            Ok(())
        })?;
        captured.ok_or_else(|| anyhow!("未找到点击的输入位置"))
    }

    fn capture_focused() -> Result<Self> {
        // SAFETY: This query has no caller-side pointer requirements.
        let window = unsafe { GetForegroundWindow() };
        ensure!(!window.is_null(), "未找到输入目标窗口");
        let mut process = 0;
        let thread = unsafe { GetWindowThreadProcessId(window, &mut process) };
        ensure!(
            thread != 0 && process != std::process::id(),
            "请先在目标应用中选择输入框"
        );
        let focus = thread_focus(thread)?;
        reject_password(focus)?;
        let mut title = [0u16; 512];
        let count = unsafe { GetWindowTextW(window, title.as_mut_ptr(), title.len() as i32) };
        Ok(Self {
            window,
            focus,
            input: position::Input::Native,
            thread,
            process,
            title: String::from_utf16_lossy(&title[..count.max(0) as usize]),
            anchor: None,
        })
    }

    fn valid_window(&self) -> Result<()> {
        let mut process = 0;
        // SAFETY: Win32 rejects stale handles; the process output is a live pointer.
        let thread = unsafe { GetWindowThreadProcessId(self.window, &mut process) };
        ensure!(
            thread == self.thread
                && process == self.process
                && unsafe { IsWindow(self.focus) } != 0,
            "原输入窗口已关闭，请复制文字后手动输入"
        );
        Ok(())
    }
}

impl DeliveryTarget for NativeTarget {
    fn same_input(&self, other: &Self) -> bool {
        self.window == other.window
            && self.focus == other.focus
            && self.process == other.process
            && self.thread == other.thread
            && matches!((&self.input, &other.input),
                (position::Input::Editor(left), position::Input::Editor(right)) if left.same_input(right))
    }

    fn scene_key(&self) -> Option<u64> {
        (!self.title.trim().is_empty()).then(|| {
            crate::platform::preview::scene_key((self.process, self.window as usize, &self.title))
        })
    }

    fn preview_anchor(&self) -> Option<PreviewRect> {
        self.anchor
    }
    fn name(&self) -> String {
        if self.title.is_empty() {
            "原窗口".into()
        } else {
            self.title.clone()
        }
    }

    fn restore(&self) -> Result<()> {
        self.valid_window()?;
        // SAFETY: The saved window identity was just validated. Failure is surfaced,
        // without attaching input threads or bypassing the foreground restrictions.
        unsafe {
            if IsIconic(self.window) != 0 {
                ShowWindow(self.window, SW_RESTORE);
            }
            ensure!(
                SetForegroundWindow(self.window) != 0,
                "无法恢复原窗口，请重试或复制文字后手动输入"
            );
        }
        wait_for_activation(|| self.validate())
    }

    fn validate(&self) -> Result<()> {
        self.valid_window()?;
        // UIA providers can take time to answer. Check native focus after that call.
        if let position::Input::Editor(editor) = &self.input {
            editor.validate()?;
        }
        ensure!(
            unsafe { GetForegroundWindow() } == self.window,
            "输入目标已切换，请重试或复制文字"
        );
        ensure!(
            thread_focus(self.thread)? == self.focus,
            "原输入框已变化，请复制文字后手动输入"
        );
        reject_password(self.focus)
    }
}

/// Owned by the preview, not by its controls. Replace only after both controls switch fonts.
struct PreviewFont {
    body: HFONT,
    status: HFONT,
}

impl PreviewFont {
    fn new(dpi: u32) -> Result<Self> {
        ensure!(dpi > 0, "无法获取预览窗口 DPI");
        let mut metrics = NONCLIENTMETRICSW {
            cbSize: size_of::<NONCLIENTMETRICSW>() as u32,
            ..Default::default()
        };
        // SAFETY: The struct is correctly sized; Win32 supplies the system UI font at this DPI.
        ensure!(
            unsafe {
                SystemParametersInfoForDpi(
                    SPI_GETNONCLIENTMETRICS,
                    metrics.cbSize,
                    (&raw mut metrics).cast(),
                    0,
                    dpi,
                )
            } != 0,
            "无法获取预览字体：{}",
            std::io::Error::last_os_error()
        );
        let status = unsafe { CreateFontIndirectW(&metrics.lfMessageFont) };
        ensure!(
            !status.is_null(),
            "无法创建预览字体：{}",
            std::io::Error::last_os_error()
        );
        // Match the 15/12 body/status proportions without converting macOS points to Windows pt.
        let height = metrics.lfMessageFont.lfHeight;
        metrics.lfMessageFont.lfHeight = (height * 15 + height.signum() * 6) / 12;
        let body = unsafe { CreateFontIndirectW(&metrics.lfMessageFont) };
        if body.is_null() {
            let error = std::io::Error::last_os_error();
            unsafe { DeleteObject(status) };
            anyhow::bail!("无法创建预览正文字体：{error}");
        }
        Ok(Self { body, status })
    }
}

impl Drop for PreviewFont {
    fn drop(&mut self) {
        // SAFETY: All controls have switched to a replacement or have already been destroyed.
        unsafe {
            DeleteObject(self.body);
            DeleteObject(self.status);
        }
    }
}

#[derive(Clone, Copy)]
struct PreviewStyle {
    background: u32,
    foreground: u32,
    secondary: u32,
    border: u32,
    high_contrast: bool,
}

impl PreviewStyle {
    fn system() -> Self {
        // Use readable system text for both controls in the accessibility fallback.
        let background = unsafe { GetSysColor(COLOR_WINDOW) };
        let foreground = unsafe { GetSysColor(COLOR_WINDOWTEXT) };
        Self {
            background,
            foreground,
            secondary: foreground,
            border: foreground,
            high_contrast: true,
        }
    }

    fn current() -> Self {
        let mut contrast = HIGHCONTRASTW {
            cbSize: size_of::<HIGHCONTRASTW>() as u32,
            ..Default::default()
        };
        // Query only; never change the user's global appearance or scrollbar metrics.
        if unsafe {
            SystemParametersInfoW(
                SPI_GETHIGHCONTRAST,
                contrast.cbSize,
                (&raw mut contrast).cast(),
                0,
            )
        } == 0
        {
            tracing::warn!(error = %std::io::Error::last_os_error(), "Could not query high contrast; using system colors");
            return Self::system();
        }
        if contrast.dwFlags & HCF_HIGHCONTRASTON != 0 {
            return Self::system();
        }
        // Approximate the supplied macOS dark screenshot, not universal AppKit color constants.
        Self {
            background: 0x001e1e1e,
            foreground: 0x00ffffff,
            secondary: 0x00a4a4a4,
            border: 0x00343434,
            high_contrast: false,
        }
    }
}

struct WindowState {
    notify: PreviewNotify,
    displayed: Cell<Option<DisplayedDestination>>,
    window: Cell<HWND>,
    text: Cell<HWND>,
    status: Cell<HWND>,
    keys: RefCell<ConfirmationKey>,
    held_keys: Cell<u8>,
    composing: Cell<bool>,
    retry_allowed: Cell<bool>,
    message_visible: Cell<bool>,
    laying_out: Cell<bool>,
    dpi: Cell<u32>,
    pending_dpi: Cell<Option<u32>>,
    font: RefCell<Option<PreviewFont>>,
    style: Cell<PreviewStyle>,
    anchor: Cell<Option<PreviewRect>>,
}

impl WindowState {
    fn paint(&self, dc: HDC) {
        let style = self.style.get();
        let mut bounds = RECT::default();
        // Stock DC objects belong to Windows; the callback's DC state is restored afterwards.
        unsafe {
            let saved = SaveDC(dc);
            GetClientRect(self.window.get(), &mut bounds);
            SetDCBrushColor(dc, style.background);
            FillRect(dc, &bounds, GetStockObject(DC_BRUSH));
            SelectObject(dc, GetStockObject(DC_BRUSH));
            SelectObject(dc, GetStockObject(DC_PEN));
            SetDCPenColor(dc, style.border);
            RoundRect(
                dc,
                0,
                0,
                bounds.right,
                bounds.bottom,
                self.pixels(28),
                self.pixels(28),
            );
            RestoreDC(dc, saved);
        }
    }

    fn pixels(&self, logical: i32) -> i32 {
        ((i64::from(logical) * i64::from(self.dpi.get()) + 48) / 96) as i32
    }

    fn apply_dpi(&self, dpi: u32) -> Result<()> {
        if self.dpi.get() == dpi && self.font.borrow().is_some() {
            return Ok(());
        }
        let font = PreviewFont::new(dpi)?;
        self.dpi.set(dpi);
        // SendMessage can re-enter layout. Keep the old font alive without a RefCell borrow
        // until neither native control refers to it anymore.
        for (control, handle) in [
            (self.text.get(), font.body),
            (self.status.get(), font.status),
        ] {
            unsafe { SendMessageW(control, WM_SETFONT, handle as usize, 1) };
        }
        self.font.replace(Some(font));
        Ok(())
    }

    fn normalized_text(&self) -> Result<String> {
        let length = unsafe { GetWindowTextLengthW(self.text.get()) };
        let mut text = vec![0u16; length as usize + 1];
        let count =
            unsafe { GetWindowTextW(self.text.get(), text.as_mut_ptr(), text.len() as i32) };
        ensure!(length == 0 || count > 0, "无法读取预览文字");
        Ok(String::from_utf16_lossy(&text[..count as usize]).replace("\r\n", "\n"))
    }

    fn set_read_only(&self, read_only: bool) {
        unsafe {
            SendMessageW(self.text.get(), EM_SETREADONLY, read_only as usize, 0);
        }
    }

    fn clear_programmatic_undo(&self) {
        unsafe {
            SendMessageW(self.text.get(), EM_EMPTYUNDOBUFFER, 0, 0);
            SendMessageW(self.text.get(), EM_SETMODIFY, 0, 0);
        }
    }

    fn max_first_visible_line(&self) -> Result<i32> {
        let lines = unsafe { SendMessageW(self.text.get(), EM_GETLINECOUNT, 0, 0) } as i32;
        let mut viewport = RECT::default();
        // EDIT's formatting rectangle counts only the fully visible native text lines.
        unsafe { SendMessageW(self.text.get(), EM_GETRECT, 0, (&raw mut viewport) as isize) };
        let (_, line_height) = self.measure_text(self.text.get(), None)?;
        let visible_lines = ((viewport.bottom - viewport.top) / line_height).max(1);
        Ok((lines - visible_lines).max(0))
    }

    fn restore_first_visible_line(&self, first: i32) -> Result<()> {
        // Retraction can invalidate a saved first line even when its scrollbar disappears.
        let target = first.min(self.max_first_visible_line()?);
        let current = unsafe { SendMessageW(self.text.get(), EM_GETFIRSTVISIBLELINE, 0, 0) } as i32;
        unsafe {
            SendMessageW(
                self.text.get(),
                EM_LINESCROLL,
                0,
                (target - current) as isize,
            );
        }
        Ok(())
    }

    fn scroll_to_tail(&self) {
        let length = unsafe { GetWindowTextLengthW(self.text.get()) } as usize;
        unsafe {
            SendMessageW(self.text.get(), EM_SETSEL, length, length as isize);
            SendMessageW(self.text.get(), EM_SCROLLCARET, 0, 0);
        }
    }

    fn disarm_held_keys(&self) {
        let held = [(VK_RETURN, 1), (VK_ESCAPE, 2)]
            .into_iter()
            .filter(|(key, _)| unsafe { GetKeyState(*key as i32) } < 0)
            .fold(0, |held, (_, flag)| held | flag);
        self.held_keys.set(held);
    }

    fn set_message(&self, message: Option<&str>) -> Result<()> {
        let text = super::nul_terminated_utf16(message.unwrap_or(""));
        self.message_visible.set(message.is_some());
        unsafe {
            SetWindowTextW(self.status.get(), text.as_ptr());
            ShowWindow(
                self.status.get(),
                if message.is_some() { SW_SHOW } else { SW_HIDE },
            );
        }
        self.layout()
    }

    /// Measure the control's actual font, optionally wrapping status text to its final width.
    fn measure_text(&self, control: HWND, width: Option<i32>) -> Result<(RECT, i32)> {
        let length = unsafe { GetWindowTextLengthW(control) };
        let mut text = vec![0u16; length as usize + 1];
        let count = unsafe { GetWindowTextW(control, text.as_mut_ptr(), text.len() as i32) };
        ensure!(length == 0 || count > 0, "无法测量预览文字");
        // Match the edit control's actual font; the screen DC's default font can differ.
        let font = unsafe { SendMessageW(control, WM_GETFONT, 0, 0) } as _;
        let dc = unsafe { GetDC(control) };
        ensure!(!dc.is_null(), "无法测量预览文字");
        let previous = unsafe { SelectObject(dc, font) };
        let mut metrics = TEXTMETRICW::default();
        let measured = !previous.is_null() && unsafe { GetTextMetricsW(dc, &mut metrics) } != 0;
        let mut bounds = RECT {
            right: width.unwrap_or(0),
            ..Default::default()
        };
        let drawn = if measured && count > 0 {
            unsafe {
                DrawTextW(
                    dc,
                    text.as_ptr(),
                    count,
                    &mut bounds,
                    DT_CALCRECT
                        | DT_NOPREFIX
                        | DT_EXPANDTABS
                        | DT_EDITCONTROL
                        | if width.is_some() { DT_WORDBREAK } else { 0 },
                )
            }
        } else {
            0
        };
        unsafe {
            if !previous.is_null() {
                SelectObject(dc, previous);
            }
            ReleaseDC(control, dc);
        }
        ensure!(
            measured && metrics.tmHeight > 0 && (count == 0 || drawn > 0),
            "无法测量预览字体"
        );
        Ok((bounds, metrics.tmHeight))
    }

    /// Fit candidates to their native text lines, wrapping at the width limit.
    fn layout(&self) -> Result<()> {
        // Resizing a native edit control can synchronously send more notifications.
        if self.laying_out.replace(true) {
            return Ok(());
        }
        // Measuring without a scrollbar can temporarily reflow and clamp the current scroll.
        let first_visible_line =
            unsafe { SendMessageW(self.text.get(), EM_GETFIRSTVISIBLELINE, 0, 0) } as i32;
        let result = (|| loop {
            let mut bounds = RECT::default();
            let window = self.window.get();
            let dpi = self
                .pending_dpi
                .take()
                .unwrap_or_else(|| unsafe { GetDpiForWindow(window) });
            self.apply_dpi(dpi)?;
            let pixels = |logical| self.pixels(logical);
            ensure!(
                unsafe { GetWindowRect(window, &mut bounds) } != 0,
                "无法获取预览尺寸"
            );
            let work = self
                .anchor
                .get()
                .or_else(|| {
                    PreviewRect::new(
                        bounds.left as f64,
                        bounds.top as f64,
                        (bounds.right - bounds.left) as f64,
                        (bounds.bottom - bounds.top) as f64,
                    )
                })
                .and_then(position::work_area);
            let max_width = work.map_or(pixels(420), |work| {
                pixels(420).min((work.width as i32 - 16).max(pixels(96)))
            });
            let (natural, line_height) = self.measure_text(self.text.get(), None)?;
            let margins = unsafe { SendMessageW(self.text.get(), EM_GETMARGINS, 0, 0) } as u32;
            let padding = pixels(22) + (margins & 0xffff) as i32 + (margins >> 16) as i32;
            // Like macOS, only a read-only empty preview fits the warning instead of its body.
            let message_only = self.message_visible.get()
                && unsafe { GetWindowLongPtrW(self.text.get(), GWL_STYLE) } & ES_READONLY as isize
                    != 0
                && self.normalized_text()?.trim().is_empty();
            let mut width = if message_only {
                let (message, _) = self.measure_text(self.status.get(), None)?;
                message
                    .right
                    .saturating_add(pixels(28))
                    .clamp(pixels(96), max_width)
            } else if self.message_visible.get() {
                max_width
            } else {
                natural
                    .right
                    .saturating_add(padding)
                    .clamp(pixels(96), max_width)
            };
            let mut viewport = RECT::default();
            let mut editor_bounds = RECT::default();
            ensure!(
                unsafe { GetClientRect(self.text.get(), &mut viewport) } != 0
                    && unsafe { GetWindowRect(self.text.get(), &mut editor_bounds) } != 0,
                "无法获取输入框尺寸"
            );
            // Count lines at the no-scrollbar client width, without toggling the bar on
            // every update. Use the actual non-client width, including its current DPI.
            let measure_width =
                width - pixels(20) + editor_bounds.right - editor_bounds.left - viewport.right;
            if editor_bounds.right - editor_bounds.left != measure_width {
                ensure!(
                    unsafe {
                        SetWindowPos(
                            self.text.get(),
                            null_mut(),
                            pixels(10),
                            pixels(3),
                            measure_width,
                            viewport.bottom,
                            SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOREDRAW,
                        )
                    } != 0,
                    "无法调整预览输入框"
                );
            }
            unsafe {
                SendMessageW(self.text.get(), EM_SETRECTNP, 0, 0);
            }
            let lines = unsafe { SendMessageW(self.text.get(), EM_GETLINECOUNT, 0, 0) } as i32;
            let content_height = lines.max(1).saturating_mul(line_height);
            let overflow = !message_only && content_height > pixels(196);
            if (unsafe { GetWindowLongPtrW(self.text.get(), GWL_STYLE) } & WS_VSCROLL as isize != 0)
                != overflow
            {
                ensure!(
                    unsafe { ShowScrollBar(self.text.get(), SB_VERT, overflow as i32) } != 0,
                    "无法调整预览滚动条"
                );
            }
            if overflow {
                ensure!(
                    unsafe { GetClientRect(self.text.get(), &mut viewport) } != 0,
                    "无法获取输入框尺寸"
                );
                // Keep the measured wrapping when the width cap leaves room for the bar.
                // At the cap, extra wrapping cannot change the already capped height.
                width = (width + measure_width - viewport.right).min(max_width);
            }
            // Fit the actual text lines without a padded minimum; taller text stays scrollable.
            let editor_height = if message_only {
                0
            } else {
                content_height.min(pixels(196))
            };
            let message_height = if self.message_visible.get() {
                let (message, _) =
                    self.measure_text(self.status.get(), Some(width - pixels(28)))?;
                message.bottom.max(pixels(32))
            } else {
                0
            };
            let message_gap = if message_only { 0 } else { pixels(3) };
            let height = editor_height
                + pixels(3) * 2
                + if self.message_visible.get() {
                    message_height + message_gap
                } else {
                    0
                };
            // Re-evaluate placement at the new size, including the warning footer.
            let origin =
                self.anchor.get().zip(work).map(|(anchor, work)| {
                    preview_origin(anchor, (width as f64, height as f64), work)
                });
            unsafe {
                ensure!(
                    SetWindowPos(
                        window,
                        null_mut(),
                        origin.map_or(
                            bounds.left + (bounds.right - bounds.left) / 2 - width / 2,
                            |(x, _)| x.round() as i32
                        ),
                        origin.map_or(bounds.top, |(_, y)| y.round() as i32),
                        width,
                        height,
                        SWP_NOZORDER | SWP_NOACTIVATE
                    ) != 0,
                    "无法调整预览尺寸"
                );
                ensure!(
                    SetWindowPos(
                        self.text.get(),
                        null_mut(),
                        pixels(10),
                        pixels(3),
                        width - pixels(20),
                        editor_height,
                        SWP_NOZORDER | SWP_NOACTIVATE
                    ) != 0,
                    "无法调整预览输入框"
                );
                ShowWindow(
                    self.text.get(),
                    if message_only { SW_HIDE } else { SW_SHOWNA },
                );
                SendMessageW(self.text.get(), EM_SETRECTNP, 0, 0);
                ensure!(
                    SetWindowPos(
                        self.status.get(),
                        null_mut(),
                        pixels(14),
                        editor_height + pixels(3) + message_gap,
                        width - pixels(28),
                        message_height,
                        SWP_NOZORDER | SWP_NOACTIVATE
                    ) != 0,
                    "无法调整预览提示"
                );
                let region =
                    CreateRoundRectRgn(0, 0, width + 1, height + 1, pixels(28), pixels(28));
                ensure!(!region.is_null(), "无法创建气泡边缘");
                if SetWindowRgn(window, region, 1) == 0 {
                    DeleteObject(region);
                    anyhow::bail!("无法设置气泡边缘");
                }
                // Windows owns the region after successful SetWindowRgn.
            }
            // Moving to the caret's monitor can deliver WM_DPICHANGED synchronously. Its
            // pending DPI must be applied after this layout, rather than dropped by the guard.
            if self.pending_dpi.get().is_none() {
                self.restore_first_visible_line(first_visible_line)?;
                // Size changes can preserve the old rounded outline in the parent's client
                // pixels. Repaint the final region and children, not just the resized EDIT.
                ensure!(
                    unsafe {
                        RedrawWindow(
                            window,
                            null(),
                            null_mut(),
                            RDW_INVALIDATE | RDW_ERASE | RDW_FRAME | RDW_ALLCHILDREN,
                        )
                    } != 0,
                    "无法重绘预览窗口"
                );
                break Ok(());
            }
        })();
        self.laying_out.set(false);
        result
    }

    fn notify(&self, action: PreviewAction) {
        if let Some(displayed) = self.displayed.get() {
            (self.notify)(displayed.event(action));
        }
    }

    fn key(&self, key: WPARAM, pressed: bool, is_repeat: bool) -> bool {
        let (action, held_flag) = match key as u16 {
            VK_RETURN => (PreviewKey::Confirm, 1),
            VK_ESCAPE => (PreviewKey::Cancel, 2),
            _ => return false,
        };
        if self.held_keys.get() & held_flag != 0 {
            if !pressed {
                self.held_keys.set(self.held_keys.get() & !held_flag);
            }
            return true;
        }
        if !pressed {
            let action = self.keys.borrow_mut().release(action);
            if let Some(action) = action {
                match action {
                    PreviewKey::Confirm if self.retry_allowed.get() => {
                        let released_at = std::time::Instant::now();
                        let length = unsafe { GetWindowTextLengthW(self.text.get()) };
                        let mut text = vec![0u16; length as usize + 1];
                        let count = unsafe {
                            GetWindowTextW(self.text.get(), text.as_mut_ptr(), text.len() as i32)
                        };
                        if length > 0 && count == 0 {
                            if let Err(error) =
                                self.set_message(Some("无法读取编辑后的文字，请重试。"))
                            {
                                tracing::error!(%error, "Could not display preview error");
                            }
                        } else {
                            self.notify(PreviewAction::Confirm {
                                released_at,
                                text: String::from_utf16_lossy(&text[..count as usize])
                                    .replace("\r\n", "\n"),
                            });
                        }
                    }
                    PreviewKey::Cancel => self.notify(PreviewAction::Cancel),
                    PreviewKey::Confirm => {}
                }
                return true;
            }
            return false;
        }
        if self.modified_or_composing() {
            self.keys.borrow_mut().reset();
            return false;
        }
        self.keys.borrow_mut().press(action, is_repeat);
        true
    }

    fn modified_or_composing(&self) -> bool {
        self.composing.get()
            || [VK_CONTROL, VK_MENU, VK_SHIFT, VK_LWIN, VK_RWIN]
                .iter()
                .any(|key| unsafe { GetKeyState(*key as i32) } < 0)
    }
}

// SAFETY: `reference` points to a stable Box<WindowState> owned by NativePreview.
// The window and all its controls are destroyed before that Box is released.
unsafe extern "system" fn control_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    subclass: usize,
    reference: usize,
) -> LRESULT {
    let state = unsafe { &*(reference as *const WindowState) };
    if matches!(message, WM_IME_STARTCOMPOSITION | WM_IME_ENDCOMPOSITION) {
        state.composing.set(message == WM_IME_STARTCOMPOSITION);
        state.keys.borrow_mut().reset();
    }
    if matches!(message, WM_KEYDOWN | WM_KEYUP)
        && state.key(
            wparam,
            message == WM_KEYDOWN,
            lparam as usize & (1 << 30) != 0,
        )
    {
        return 0;
    }
    if message == WM_CHAR {
        // TranslateMessage also posts WM_CHAR for repeats we consumed without
        // arming. Those must not silently insert a newline into the candidate.
        if matches!(wparam as u16, VK_RETURN | VK_ESCAPE) && !state.modified_or_composing() {
            return 0;
        }
    }
    if message == WM_NCDESTROY {
        unsafe {
            RemoveWindowSubclass(window, Some(control_proc), subclass);
        }
    }
    unsafe { DefSubclassProc(window, message, wparam, lparam) }
}

// SAFETY: WM_NCCREATE installs the stable state pointer. Later callbacks borrow it
// without mutable aliasing; native calls run on the winit UI thread.
unsafe extern "system" fn window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message == WM_NCCREATE {
        let create = unsafe { &*(lparam as *const CREATESTRUCTW) };
        let state = create.lpCreateParams as *const WindowState;
        unsafe {
            SetWindowLongPtrW(window, GWLP_USERDATA, state as isize);
        }
        unsafe { &*state }.window.set(window);
    }
    let state = unsafe { GetWindowLongPtrW(window, GWLP_USERDATA) } as *const WindowState;
    if !state.is_null() {
        let state = unsafe { &*state };
        match message {
            WM_ERASEBKGND | WM_PRINTCLIENT => {
                state.paint(wparam as HDC);
                return 1;
            }
            WM_PAINT => {
                let mut paint = PAINTSTRUCT::default();
                let dc = unsafe { BeginPaint(window, &mut paint) };
                state.paint(dc);
                unsafe { EndPaint(window, &paint) };
                return 0;
            }
            WM_CTLCOLOREDIT | WM_CTLCOLORSTATIC
                if lparam as HWND == state.text.get() || lparam as HWND == state.status.get() =>
            {
                let style = state.style.get();
                let dc = wparam as HDC;
                // A read-only EDIT sends WM_CTLCOLORSTATIC too; distinguish it by HWND.
                unsafe {
                    SetTextColor(
                        dc,
                        if lparam as HWND == state.text.get() {
                            style.foreground
                        } else {
                            style.secondary
                        },
                    );
                    SetBkColor(dc, style.background);
                    SetDCBrushColor(dc, style.background);
                    return GetStockObject(DC_BRUSH) as isize;
                }
            }
            WM_SETTINGCHANGE | WM_SYSCOLORCHANGE | WM_THEMECHANGED => {
                state.style.set(PreviewStyle::current());
                unsafe {
                    RedrawWindow(
                        window,
                        null(),
                        null_mut(),
                        RDW_INVALIDATE | RDW_ERASE | RDW_FRAME | RDW_ALLCHILDREN,
                    );
                }
            }
            WM_DPICHANGED => {
                state.pending_dpi.set(Some((wparam & 0xffff) as u32));
                // SAFETY: WM_DPICHANGED supplies a RECT valid for this synchronous callback.
                let suggested = unsafe { &*(lparam as *const RECT) };
                let resized = unsafe {
                    SetWindowPos(
                        window,
                        null_mut(),
                        suggested.left,
                        suggested.top,
                        suggested.right - suggested.left,
                        suggested.bottom - suggested.top,
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    )
                };
                if resized == 0 {
                    tracing::error!(error = %std::io::Error::last_os_error(), "Could not apply suggested DPI bounds");
                }
                if !state.text.get().is_null()
                    && !state.status.get().is_null()
                    && let Err(error) = state.layout()
                {
                    tracing::error!(%error, "Could not rescale preview for DPI change");
                }
                return 0;
            }
            WM_COMMAND
                if (wparam >> 16) as u16 == EN_CHANGE as u16
                    && lparam as HWND == state.text.get() =>
            {
                if let Err(error) = state.layout() {
                    tracing::error!(%error, "Could not resize edited preview");
                }
                return 0;
            }
            WM_CLOSE => {
                state.notify(PreviewAction::Cancel);
                return 0;
            }
            WM_ACTIVATE if wparam as u16 == WA_INACTIVE as u16 => state.keys.borrow_mut().reset(),
            WM_KEYDOWN | WM_KEYUP
                if state.key(
                    wparam,
                    message == WM_KEYDOWN,
                    lparam as usize & (1 << 30) != 0,
                ) =>
            {
                return 0;
            }
            WM_NCDESTROY => unsafe {
                SetWindowLongPtrW(window, GWLP_USERDATA, 0);
            },
            _ => {}
        }
    }
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

pub(crate) struct NativePreview {
    scrollbar: Option<Box<scrollbar::Scrollbar>>,
    state: Box<WindowState>,
}

impl NativePreview {
    pub(crate) fn new(notify: PreviewNotify) -> Self {
        Self {
            scrollbar: None,
            state: Box::new(WindowState {
                notify,
                displayed: Cell::new(None),
                window: Cell::new(null_mut()),
                text: Cell::new(null_mut()),
                status: Cell::new(null_mut()),
                keys: RefCell::new(ConfirmationKey::default()),
                held_keys: Cell::new(0),
                composing: Cell::new(false),
                retry_allowed: Cell::new(true),
                message_visible: Cell::new(false),
                laying_out: Cell::new(false),
                dpi: Cell::new(96),
                pending_dpi: Cell::new(None),
                font: RefCell::new(None),
                style: Cell::new(PreviewStyle::system()),
                anchor: Cell::new(None),
            }),
        }
    }

    fn create(&mut self) -> Result<()> {
        static CLASS: OnceLock<Result<u16, String>> = OnceLock::new();
        self.state.style.set(PreviewStyle::current());
        tracing::debug!(
            system_colors = self.state.style.get().high_contrast,
            "Configured Windows preview appearance"
        );
        let class_name = super::nul_terminated_utf16("ViberWhisperConfirmationPreview");
        let instance = unsafe { GetModuleHandleW(null()) };
        let registered = CLASS.get_or_init(|| {
            let class = WNDCLASSW {
                lpfnWndProc: Some(window_proc),
                hInstance: instance,
                hCursor: unsafe { LoadCursorW(null_mut(), IDC_ARROW) },
                lpszClassName: class_name.as_ptr(),
                ..Default::default()
            };
            let atom = unsafe { RegisterClassW(&class) };
            if atom == 0 {
                Err(std::io::Error::last_os_error().to_string())
            } else {
                Ok(atom)
            }
        });
        registered
            .as_ref()
            .map_err(|error| anyhow!("无法创建预览窗口：{error}"))?;
        let title = super::nul_terminated_utf16("ViberWhisper · 待确认");
        let mut work = RECT {
            left: 0,
            top: 0,
            right: unsafe { GetSystemMetrics(SM_CXSCREEN) },
            bottom: unsafe { GetSystemMetrics(SM_CYSCREEN) },
        };
        unsafe {
            SystemParametersInfoW(SPI_GETWORKAREA, 0, (&raw mut work).cast(), 0);
        }
        let width = 420.min((work.right - work.left - 20).max(240));
        let height = 104;
        let x = work.left + (work.right - work.left - width) / 2;
        let y = work.top + (work.bottom - work.top - height) / 2;
        let state = &*self.state as *const WindowState;
        // SAFETY: State is boxed and outlives this HWND and all child callbacks.
        let window = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_CONTROLPARENT,
                class_name.as_ptr(),
                title.as_ptr(),
                WS_POPUP,
                x,
                y,
                width,
                height,
                null_mut(),
                null_mut(),
                instance,
                state.cast(),
            )
        };
        ensure!(
            !window.is_null(),
            "无法创建预览窗口：{}",
            std::io::Error::last_os_error()
        );
        let setup = (|| {
            let control = |class: &str, style, id: u16| -> Result<HWND> {
                let class = super::nul_terminated_utf16(class);
                let text = [0u16];
                let handle = unsafe {
                    CreateWindowExW(
                        0,
                        class.as_ptr(),
                        text.as_ptr(),
                        WS_CHILD | WS_VISIBLE | style,
                        0,
                        0,
                        0,
                        0,
                        window,
                        id as usize as _,
                        instance,
                        null(),
                    )
                };
                ensure!(
                    !handle.is_null(),
                    "无法创建预览控件：{}",
                    std::io::Error::last_os_error()
                );
                unsafe {
                    ensure!(
                        SetWindowSubclass(handle, Some(control_proc), 1, state as usize) != 0,
                        "无法处理预览确认按键"
                    );
                }
                Ok(handle)
            };
            self.state.status.set(control("STATIC", 0, 4)?);
            self.state.text.set(control(
                "EDIT",
                WS_TABSTOP | WS_VSCROLL | (ES_MULTILINE | ES_WANTRETURN | ES_AUTOVSCROLL) as u32,
                5,
            )?);
            unsafe {
                SendMessageW(self.state.text.get(), EM_SETLIMITTEXT, 0x7ffffffe, 0);
                ShowWindow(self.state.status.get(), SW_HIDE);
            }
            self.state.set_message(None)?;
            Ok(())
        })();
        if setup.is_err() {
            unsafe {
                DestroyWindow(window);
            }
            self.state.window.set(null_mut());
            self.state.text.set(null_mut());
            self.state.status.set(null_mut());
            self.state.font.borrow_mut().take();
            self.state.pending_dpi.set(None);
        } else {
            // SAFETY: State is boxed, both HWNDs are live on this thread, and Drop removes
            // this sole decoration before destroying them. Preview notifications only queue events.
            match unsafe { scrollbar::Scrollbar::new(&self.state) } {
                Ok(scrollbar) => self.scrollbar = Some(scrollbar),
                Err(error) => {
                    tracing::warn!(%error, "Could not decorate preview; using native scrollbar");
                }
            }
        }
        setup
    }

    pub(crate) fn show(
        &mut self,
        displayed: DisplayedDestination,
        text: &str,
        destination: &str,
        anchor: Option<PreviewRect>,
        warning: Option<&str>,
    ) -> Result<()> {
        if self.state.window.get().is_null() {
            self.create()?;
        }
        self.state.displayed.set(Some(displayed));
        self.state.anchor.set(anchor);
        self.state.keys.borrow_mut().reset();
        self.state.held_keys.set(0);
        self.state.retry_allowed.set(true);
        self.state.composing.set(false);
        let title = super::nul_terminated_utf16(&format!("ViberWhisper · {destination}"));
        let text = super::nul_terminated_utf16(&text.replace("\r\n", "\n").replace('\n', "\r\n"));
        unsafe {
            ensure!(
                SetWindowTextW(self.state.text.get(), text.as_ptr()) != 0,
                "无法显示识别文字"
            );
            SetWindowTextW(self.state.window.get(), title.as_ptr());
            SendMessageW(
                self.state.text.get(),
                EM_SETSEL,
                text.len() - 1,
                (text.len() - 1) as isize,
            );
        }
        self.state.set_read_only(false);
        self.state.clear_programmatic_undo();
        self.state.set_message(warning)?;
        if anchor.is_none() {
            position::center(self.state.window.get());
        }
        self.state.scroll_to_tail();
        self.focus();
        Ok(())
    }

    /// Show provisional transcription without taking focus unless the recording has stopped.
    pub(crate) fn show_streaming(
        &mut self,
        displayed: DisplayedDestination,
        text: &str,
        destination: &str,
        anchor: Option<PreviewRect>,
        activate: bool,
    ) -> Result<()> {
        if self.state.window.get().is_null() {
            self.create()?;
        }
        self.state.displayed.set(Some(displayed));
        self.state.anchor.set(anchor);
        self.state.keys.borrow_mut().reset();
        self.state.held_keys.set(0);
        self.state.retry_allowed.set(false);
        self.state.composing.set(false);
        let title = super::nul_terminated_utf16(&format!("ViberWhisper · {destination}"));
        let text = super::nul_terminated_utf16(&text.replace("\r\n", "\n").replace('\n', "\r\n"));
        unsafe {
            ensure!(
                SetWindowTextW(self.state.text.get(), text.as_ptr()) != 0,
                "无法显示识别文字"
            );
            SetWindowTextW(self.state.window.get(), title.as_ptr());
            SendMessageW(
                self.state.text.get(),
                EM_SETSEL,
                text.len() - 1,
                (text.len() - 1) as isize,
            );
        }
        self.state.set_read_only(true);
        self.state.clear_programmatic_undo();
        self.state.set_message(None)?;
        if anchor.is_none() {
            position::center(self.state.window.get());
        }
        self.state.scroll_to_tail();
        if activate {
            self.focus();
        } else {
            unsafe {
                ShowWindow(self.state.window.get(), SW_SHOWNOACTIVATE);
            }
        }
        Ok(())
    }

    /// Move an existing session to a newly qualified destination without resetting the
    /// native editor, its undo buffer or focus. The warning is the caller's updated source
    /// warning; delivery errors remain owned by the confirmation/retry path.
    pub(crate) fn relocate(
        &mut self,
        displayed: DisplayedDestination,
        destination: &str,
        anchor: Option<PreviewRect>,
        warning: Option<&str>,
    ) -> Result<()> {
        ensure!(
            !self.state.window.get().is_null() && self.state.displayed.get().is_some(),
            "预览窗口尚未创建"
        );
        if self.state.displayed.get() == Some(displayed) {
            return Ok(());
        }
        self.state.anchor.set(anchor);
        let title = super::nul_terminated_utf16(&format!("ViberWhisper · {destination}"));
        ensure!(
            unsafe { SetWindowTextW(self.state.window.get(), title.as_ptr()) } != 0,
            "无法更新输入目标"
        );
        self.state.set_message(warning)?;
        if anchor.is_none() {
            position::center(self.state.window.get());
        }
        self.state.displayed.set(Some(displayed));
        Ok(())
    }

    /// Apply a word-aligned tail patch while preserving selection and user scroll state.
    pub(crate) fn update_text(
        &mut self,
        text: &str,
        ready: bool,
        warning: Option<&str>,
    ) -> Result<()> {
        let old = self.state.normalized_text()?;
        let text = text.replace("\r\n", "\n");
        let mut restore_selection = None;
        let mut first_visible_line = None;
        let mut follow_tail = false;
        if let Some(patch) = TextPatch::between(&old, &text) {
            let prefix = &old[..patch.start];
            let prefix_units = prefix
                .encode_utf16()
                .map(|unit| if unit == b'\n' as u16 { 2 } else { 1 })
                .sum::<usize>();
            let replacement = patch.replacement.replace('\n', "\r\n");
            let replacement_units = replacement.encode_utf16().count();
            let replacement_utf16 = super::nul_terminated_utf16(&replacement);
            let mut selection_start = 0u32;
            let mut selection_end = 0u32;
            unsafe {
                SendMessageW(
                    self.state.text.get(),
                    EM_GETSEL,
                    (&raw mut selection_start) as usize,
                    (&raw mut selection_end) as isize,
                );
            }
            let first =
                unsafe { SendMessageW(self.state.text.get(), EM_GETFIRSTVISIBLELINE, 0, 0) } as i32;
            follow_tail = first >= self.state.max_first_visible_line()?;
            if !follow_tail {
                first_visible_line = Some(first);
            }
            // EM_REPLACESEL accepts a programmatic replacement while read-only is
            // temporarily lifted; callers all run on the UI thread, so no user input can race it.
            self.state.set_read_only(false);
            unsafe {
                SendMessageW(self.state.text.get(), EM_SETSEL, prefix_units, -1);
                SendMessageW(
                    self.state.text.get(),
                    EM_REPLACESEL,
                    0,
                    replacement_utf16.as_ptr() as isize,
                );
            }
            let replacement_end = prefix_units + replacement_units;
            let map_selection = |index: u32| {
                if index as usize <= prefix_units {
                    index as usize
                } else {
                    replacement_end
                }
            };
            restore_selection =
                Some((map_selection(selection_start), map_selection(selection_end)));
            self.state.clear_programmatic_undo();
        }
        if ready {
            self.state.keys.borrow_mut().reset();
            self.state.disarm_held_keys();
            self.state.retry_allowed.set(true);
            self.state.set_read_only(false);
            self.state.clear_programmatic_undo();
        } else {
            self.state.retry_allowed.set(false);
            self.state.set_read_only(true);
        }
        self.state.set_message(warning)?;
        if let Some((start, end)) = restore_selection {
            if follow_tail {
                self.state.scroll_to_tail();
            } else if let Some(first) = first_visible_line {
                self.state.restore_first_visible_line(first)?;
            }
            unsafe {
                SendMessageW(self.state.text.get(), EM_SETSEL, start, end as isize);
            }
        }
        Ok(())
    }

    pub(crate) fn show_error(&mut self, error: &str, retry_allowed: bool) {
        self.state.retry_allowed.set(retry_allowed);
        if let Err(layout_error) = self.state.set_message(Some(error)) {
            tracing::error!(%layout_error, "Could not display preview error");
        }
        self.focus();
    }

    pub(crate) fn focus(&self) {
        let window = self.state.window.get();
        if window.is_null() {
            return;
        }
        unsafe {
            ShowWindow(window, SW_SHOW);
            if SetForegroundWindow(window) != 0 {
                SetFocus(if IsWindowVisible(self.state.text.get()) != 0 {
                    self.state.text.get()
                } else {
                    window
                });
            }
        }
    }
    /// Exclude the preview and its child controls before Enter can hide them.
    pub(crate) fn hit_test(&self, (x, y): (f64, f64)) -> bool {
        let window = self.state.window.get();
        let point = POINT {
            x: x.round() as i32,
            y: y.round() as i32,
        };
        !window.is_null()
            && unsafe { GetAncestor(WindowFromPhysicalPoint(point), GA_ROOT) } == window
    }

    pub(crate) fn hide(&self) {
        if !self.state.window.get().is_null() {
            unsafe {
                ShowWindow(self.state.window.get(), SW_HIDE);
            }
        }
    }
    pub(crate) fn close(&mut self) {
        self.state.displayed.set(None);
        self.state.anchor.set(None);
        self.state.keys.borrow_mut().reset();
        self.state.held_keys.set(0);
        self.hide();
        if !self.state.text.get().is_null() {
            let empty = [0u16];
            unsafe {
                SetWindowTextW(self.state.text.get(), empty.as_ptr());
                SetWindowTextW(self.state.status.get(), empty.as_ptr());
            }
        }
        // Closing an already hidden window need not produce another native repaint.
        if let Some(scrollbar) = &self.scrollbar {
            scrollbar.sync();
        }
    }
}

impl Drop for NativePreview {
    fn drop(&mut self) {
        self.state.displayed.set(None);
        // Subclasses and the composition target borrow the HWNDs and the boxed state.
        drop(self.scrollbar.take());
        if !self.state.window.get().is_null() {
            unsafe {
                DestroyWindow(self.state.window.get());
            }
        }
    }
}
