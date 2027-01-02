use std::cell::{Cell, RefCell};
use std::ptr::NonNull;

use anyhow::{Result, anyhow, ensure};
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::runtime::ProtocolObject;
use objc2::{DeclaredClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationOptions, NSAutoresizingMaskOptions, NSBackingStoreType,
    NSBezierPath, NSColor, NSEvent, NSEventModifierFlags, NSEventType, NSFont, NSFontAttributeName,
    NSMenu, NSMenuItem, NSRunningApplication, NSScreen, NSScrollView, NSStringDrawing,
    NSTextDelegate, NSTextField, NSTextInputClient, NSTextView, NSTextViewDelegate, NSView,
    NSWindow, NSWindowDelegate, NSWindowStyleMask, NSWorkspace,
};
use objc2_application_services::{AXError, AXUIElement};
use objc2_core_foundation::{CFRetained, CFString, kCFBooleanTrue};
use objc2_foundation::{
    NSDictionary, NSNotification, NSObjectProtocol, NSPoint, NSRange, NSRect, NSSize, NSString,
};

use super::AccessibilityError;
use super::accessibility::{copy_attribute, native_error, validated_focused_element};
use crate::platform::preview::{
    ConfirmationKey, DeliveryTarget, DisplayedDestination, PreviewAction, PreviewKey,
    PreviewNotify, PreviewRect, TextPatch, wait_for_activation, wait_for_click,
};

mod position;

#[cfg(feature = "integration")]
mod smoke;

/// AX proxies remain on their capture worker; the UI receives only plain destination metadata.
pub(crate) struct NativeTarget {
    application: Retained<NSRunningApplication>,
    window: CFRetained<AXUIElement>,
    element: Option<CFRetained<AXUIElement>>,
    verified_editor: bool,
    anchor: Option<PreviewRect>,
}

fn focused_window(pid: i32) -> Result<CFRetained<AXUIElement>> {
    // SAFETY: A live process ID creates an owned AX proxy; there are no pointer arguments.
    let app = unsafe { AXUIElement::new_application(pid) };
    copy_attribute(
        &app,
        &CFString::from_static_str("AXFocusedWindow"),
        "focused window lookup",
    )?
    .downcast()
    .map_err(|_| anyhow!("无法获取原输入窗口"))
}

impl NativeTarget {
    #[cfg(test)]
    pub(crate) fn permission_denied_error_for_test() -> anyhow::Error {
        native_error("preview target", AXError::APIDisabled).into()
    }

    pub(crate) fn capture() -> Result<Self> {
        objc2::rc::autoreleasepool(|_| {
            let mut target = Self::capture_focused()?;
            target.anchor = position::capture_anchor(target.element.as_deref());
            // Initial capture still supports applications exposing only a paste destination.
            target.verified_editor = target
                .element
                .as_deref()
                .is_some_and(|element| position::require_editable(element).is_ok());
            Ok(target)
        })
    }

    /// Re-sample keyboard focus before the preview activates, including Tab switches.
    pub(crate) fn capture_at_stop() -> Result<Self> {
        let target = Self::capture()?;
        ensure!(target.verified_editor, "未找到可编辑的输入框");
        target.validate()?;
        Ok(target)
    }

    /// Hit-test the release point without activating or assigning any AX attributes.
    /// Retry only this event's focused-input correspondence, since the mouse callback
    /// may run before the clicked application's input queue processes it.
    pub(crate) fn capture_after_click(
        point: (f64, f64),
        occurred_at: std::time::Instant,
    ) -> Result<Self> {
        objc2::rc::autoreleasepool(|_| {
            let mut captured = None;
            wait_for_click(occurred_at, || {
                let mut target = Self::capture_focused()?;
                let element = target
                    .element
                    .as_deref()
                    .ok_or_else(|| anyhow!("点击位置没有输入焦点"))?;
                target.anchor = position::capture_after_click(element, point)?;
                target.verified_editor = true;
                target.validate()?;
                captured = Some(target);
                Ok(())
            })?;
            captured.ok_or_else(|| anyhow!("未找到点击的输入位置"))
        })
    }

    fn capture_focused() -> Result<Self> {
        let application = NSWorkspace::sharedWorkspace()
            .frontmostApplication()
            .ok_or_else(|| anyhow!("未找到输入目标应用"))?;
        ensure!(
            application.processIdentifier() as u32 != std::process::id(),
            "请先在目标应用中选择输入框"
        );
        let element = match validated_focused_element() {
            Ok(element) => Some(element),
            Err(AccessibilityError::NoFocusedElement) => None,
            Err(error) => return Err(error.into()),
        };
        let window = focused_window(application.processIdentifier())?;
        Ok(Self {
            application,
            window,
            element,
            verified_editor: false,
            anchor: None,
        })
    }
}

impl DeliveryTarget for NativeTarget {
    fn same_input(&self, other: &Self) -> bool {
        self.verified_editor
            && other.verified_editor
            && self.application.processIdentifier() == other.application.processIdentifier()
            && *self.window == *other.window
            && self.element.as_deref() == other.element.as_deref()
    }

    fn scene_key(&self) -> Option<u64> {
        let title = copy_attribute(
            &self.window,
            &CFString::from_static_str("AXTitle"),
            "scene lookup",
        )
        .ok()?
        .downcast::<CFString>()
        .ok()?
        .to_string();
        if title.trim().is_empty() {
            return None;
        }
        Some(crate::platform::preview::scene_key((
            self.application.processIdentifier(),
            &*self.window,
            title,
        )))
    }

    fn preview_anchor(&self) -> Option<PreviewRect> {
        self.anchor
    }
    fn name(&self) -> String {
        self.application
            .localizedName()
            .map_or_else(|| "原应用".into(), |name| name.to_string())
    }

    fn restore(&self) -> Result<()> {
        objc2::rc::autoreleasepool(|_| {
            ensure!(
                !self.application.isTerminated(),
                "原输入应用已关闭，请复制文字后手动输入"
            );
            ensure!(
                self.application
                    .activateWithOptions(NSApplicationActivationOptions::empty()),
                "无法恢复原应用，请复制文字后手动输入"
            );
            // SAFETY: The retained AX window and action string remain live throughout the call.
            let raised = unsafe {
                self.window
                    .perform_action(&CFString::from_static_str("AXRaise"))
            };
            if raised != AXError::Success {
                return Err(
                    anyhow::Error::new(native_error("focused window activation", raised))
                        .context("原输入窗口无法恢复，请复制文字后手动输入"),
                );
            }
            if let Some(element) = &self.element {
                let attribute = CFString::from_static_str("AXFocused");
                let mut settable = 0;
                // SAFETY: `settable` is a live out-pointer. An AX boolean is the documented value type.
                if unsafe {
                    element.is_attribute_settable(&attribute, NonNull::from(&mut settable))
                } == AXError::Success
                    && settable != 0
                {
                    let value =
                        unsafe { kCFBooleanTrue }.ok_or_else(|| anyhow!("无法恢复输入框焦点"))?;
                    let error = unsafe { element.set_attribute_value(&attribute, value) };
                    if error != AXError::Success {
                        return Err(anyhow::Error::new(native_error(
                            "focused element restoration",
                            error,
                        ))
                        .context("无法恢复原输入框，请复制文字后手动输入"));
                    }
                }
            }
            // Activation is asynchronous. Wait on the worker, never on the AppKit thread.
            wait_for_activation(|| self.validate())
        })
    }

    fn validate_for_write(&self) -> Result<super::ValidatedFocus> {
        self.validate()?;
        Ok(super::ValidatedFocus {
            element: self.element.clone(),
        })
    }

    fn validate(&self) -> Result<()> {
        objc2::rc::autoreleasepool(|_| {
            let active = NSWorkspace::sharedWorkspace()
                .frontmostApplication()
                .ok_or_else(|| anyhow!("输入目标失去焦点"))?;
            ensure!(
                active.processIdentifier() == self.application.processIdentifier(),
                "输入目标已切换，请重试或复制文字"
            );
            let window = focused_window(active.processIdentifier())?;
            ensure!(
                *window == *self.window,
                "原输入窗口已变化，请复制文字后手动输入"
            );
            if let Some(expected) = &self.element {
                let focused = validated_focused_element()?;
                ensure!(
                    *focused == **expected,
                    "原输入框已变化，请复制文字后手动输入"
                );
                if self.verified_editor {
                    position::require_editable(&focused)?;
                }
            }
            Ok(())
        })
    }
}

struct WindowState {
    notify: PreviewNotify,
    displayed: Cell<Option<DisplayedDestination>>,
    keys: RefCell<ConfirmationKey>,
    text: Retained<NSTextView>,
    status: Retained<NSTextField>,
    scroll: Retained<NSScrollView>,
    max_width: f64,
    anchor: Cell<Option<PreviewRect>>,
    last_origin: Cell<Option<NSPoint>>,
    retry_allowed: Cell<bool>,
}

define_class!(
    #[unsafe(super = NSView)]
    #[thread_kind = MainThreadOnly]
    struct BubbleView;

    unsafe impl NSObjectProtocol for BubbleView {}

    impl BubbleView {
        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _: NSRect) {
            let mut bounds = self.bounds();
            bounds.origin.x += 0.5;
            bounds.origin.y += 0.5;
            bounds.size.width -= 1.0;
            bounds.size.height -= 1.0;
            let path = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(bounds, 14.0, 14.0);
            NSColor::textBackgroundColor().setFill();
            path.fill();
            NSColor::separatorColor().setStroke();
            path.setLineWidth(1.0);
            path.stroke();
        }
    }
);

define_class!(
    // SAFETY: NSWindow callbacks run on the AppKit thread; the superclass has no additional invariants.
    #[unsafe(super = NSWindow)]
    #[thread_kind = MainThreadOnly]
    #[ivars = WindowState]
    struct PreviewWindow;

    unsafe impl NSObjectProtocol for PreviewWindow {}

    unsafe impl NSTextDelegate for PreviewWindow {
        #[unsafe(method(textDidChange:))]
        fn text_did_change(&self, _: &NSNotification) {
            self.resize_to_text();
        }
    }

    unsafe impl NSTextViewDelegate for PreviewWindow {}

    unsafe impl NSWindowDelegate for PreviewWindow {
        #[unsafe(method(windowShouldClose:))]
        fn window_should_close(&self, _: &NSWindow) -> bool {
            self.notify(PreviewAction::Cancel);
            false
        }
    }

    impl PreviewWindow {
        // Borderless windows need an explicit key-window policy for text editing.
        #[unsafe(method(canBecomeKeyWindow))]
        fn can_become_key_window(&self) -> bool {
            true
        }

        #[unsafe(method(sendEvent:))]
        fn send_event(&self, event: &NSEvent) {
            let kind = event.r#type();
            let active = self.isKeyWindow() && NSApplication::sharedApplication(self.mtm()).isActive();
            if !active {
                self.ivars().keys.borrow_mut().reset();
            }
            if active && matches!(kind, NSEventType::KeyDown | NSEventType::KeyUp) {
                let action = match event.keyCode() {
                    36 | 76 => Some(PreviewKey::Confirm),
                    53 => Some(PreviewKey::Cancel),
                    _ => None,
                };
                if let Some(action) = action {
                    if kind == NSEventType::KeyUp {
                        let released = self.ivars().keys.borrow_mut().release(action);
                        if let Some(action) = released {
                            self.notify_key(action);
                            return;
                        }
                    }
                    let modifiers = NSEventModifierFlags::Shift
                        | NSEventModifierFlags::Control
                        | NSEventModifierFlags::Option
                        | NSEventModifierFlags::Command;
                    if kind == NSEventType::KeyDown
                        && !event.modifierFlags().intersects(modifiers)
                        && !self.ivars().text.hasMarkedText()
                    {
                        self.ivars().keys.borrow_mut().press(action, event.isARepeat());
                        return;
                    }
                    // Enter/Esc while composing belongs to the user's input method.
                    if kind == NSEventType::KeyDown {
                        self.ivars().keys.borrow_mut().reset();
                    }
                }
            }
            // SAFETY: This is the superclass implementation with the original event.
            unsafe {
                let _: () = msg_send![super(self), sendEvent: event];
            }
        }

        #[unsafe(method(resignKeyWindow))]
        fn resign_key_window(&self) {
            self.ivars().keys.borrow_mut().reset();
            unsafe {
                let _: () = msg_send![super(self), resignKeyWindow];
            }
        }

        #[unsafe(method(becomeKeyWindow))]
        fn become_key_window(&self) {
            self.ivars().keys.borrow_mut().reset();
            unsafe {
                let _: () = msg_send![super(self), becomeKeyWindow];
            }
        }

    }
);

impl PreviewWindow {
    fn set_message(&self, message: Option<&str>) {
        let status = &self.ivars().status;
        status.setStringValue(&NSString::from_str(message.unwrap_or("")));
        status.setHidden(message.is_none());
        self.resize_to_text();
    }

    /// Fit short candidates near the captured caret or a manually chosen position.
    fn resize_to_text(&self) {
        let state = self.ivars();
        let current = self.frame().origin;
        if state.last_origin.get().is_some_and(|last| {
            (last.x - current.x).abs() > 0.5 || (last.y - current.y).abs() > 0.5
        }) {
            // A manual/system move takes precedence over the captured caret anchor.
            state.anchor.set(None);
        }
        let geometry = state
            .anchor
            .get()
            .and_then(|anchor| position::screen_geometry(anchor, self.mtm()));
        let max_width = geometry.map_or(state.max_width, |(work, _)| {
            420.0_f64.min((work.width - 16.0).max(96.0))
        });
        state
            .text
            .setMaxSize(NSSize::new(max_width - 20.0, f64::MAX));
        let font = state.text.font().expect("preview font is configured");
        let attributes: Retained<NSDictionary<NSString, AnyObject>> =
            NSDictionary::from_slices(&[unsafe { NSFontAttributeName }], &[&font]);
        // Measure unwrapped lines with the editor's font so narrow Latin letters,
        // wide glyphs, Chinese and emoji determine the actual compact width.
        let text = state.text.string().to_string();
        // An editable candidate keeps its body even after the user deletes all text.
        let message_only =
            !state.status.isHidden() && !state.text.isEditable() && text.trim().is_empty();
        let natural_width = text
            .lines()
            .map(|line| unsafe {
                NSString::from_str(line)
                    .sizeWithAttributes(Some(&attributes))
                    .width
            })
            .fold(0.0_f64, f64::max);
        let cell = state.status.cell().expect("preview label is cell-backed");
        cell.setWraps(message_only);
        let width = if message_only {
            // Native cell sizing includes text padding as well as the actual warning font.
            (cell.cellSize().width + 28.0).ceil().clamp(96.0, max_width)
        } else if state.status.isHidden() {
            (natural_width + 22.0).ceil().clamp(96.0, max_width)
        } else {
            max_width
        };
        state
            .scroll
            .setFrameSize(NSSize::new(width - 20.0, state.scroll.frame().size.height));
        let used_height = unsafe {
            state
                .text
                .layoutManager()
                .zip(state.text.textContainer())
                .map(|(layout, container)| {
                    layout.ensureLayoutForTextContainer(&container);
                    let used = layout.usedRectForTextContainer(&container);
                    used.origin.y + used.size.height
                })
                .unwrap_or(28.0)
        };
        let editor_height = if message_only {
            0.0
        } else {
            used_height.clamp(28.0, 196.0)
        };
        let message_height = if message_only {
            cell.cellSizeForBounds(NSRect::new(
                NSPoint::new(0.0, 0.0),
                NSSize::new(width - 28.0, f64::MAX),
            ))
            .height
            .ceil()
            .max(32.0)
        } else {
            32.0
        };
        let footer = if state.status.isHidden() {
            0.0
        } else {
            message_height + if message_only { 0.0 } else { 3.0 }
        };
        let height = editor_height + 6.0 + footer;
        let mut frame = self.frame();
        frame.origin.x += (frame.size.width - width) / 2.0;
        frame.origin.y += frame.size.height - height;
        frame.size.width = width;
        frame.size.height = height;
        if let Some((anchor, (work, top))) = state.anchor.get().zip(geometry) {
            frame.origin = position::origin(anchor, frame.size, work, top);
        }
        self.setFrame_display(frame, true);
        state.last_origin.set(Some(self.frame().origin));
        state.scroll.setFrame(NSRect::new(
            NSPoint::new(10.0, 3.0 + footer),
            NSSize::new(width - 20.0, editor_height),
        ));
        state.scroll.setHidden(message_only);
        state.text.setMinSize(NSSize::new(0.0, editor_height));
        state.text.setTextContainerInset(NSSize::new(
            0.0,
            ((editor_height - used_height) / 2.0).max(0.0),
        ));
        state.status.setFrame(NSRect::new(
            NSPoint::new(14.0, 3.0),
            NSSize::new(width - 28.0, message_height),
        ));
    }

    fn notify_key(&self, key: PreviewKey) {
        let action = match key {
            PreviewKey::Confirm if self.ivars().retry_allowed.get() => PreviewAction::Confirm {
                released_at: std::time::Instant::now(),
                text: self.ivars().text.string().to_string(),
            },
            PreviewKey::Confirm => return,
            PreviewKey::Cancel => PreviewAction::Cancel,
        };
        self.notify(action);
    }
    fn notify(&self, action: PreviewAction) {
        if let Some(displayed) = self.ivars().displayed.get() {
            (self.ivars().notify)(displayed.event(action));
        }
    }

    /// Replace only the model-revisable tail, leaving a user's prefix selection and
    /// scroll position alone. A tail-following viewer stays at the newest text.
    fn replace_streaming_text(&self, new: &str) {
        let state = self.ivars();
        let old = state.text.string().to_string();
        let Some(patch) = TextPatch::between(&old, new) else {
            return;
        };
        let location = old[..patch.start].encode_utf16().count();
        let length = old[patch.start..].encode_utf16().count();
        let selection = state.text.selectedRange();
        let selection_is_preserved = selection.location + selection.length <= location;
        let visible = state.scroll.documentVisibleRect();
        let follows_tail =
            visible.origin.y + visible.size.height >= state.text.frame().size.height - 1.0;
        if let Some(undo) = state.text.undoManager() {
            undo.disableUndoRegistration();
            state.text.replaceCharactersInRange_withString(
                NSRange::new(location, length),
                &NSString::from_str(patch.replacement),
            );
            undo.enableUndoRegistration();
        } else {
            state.text.replaceCharactersInRange_withString(
                NSRange::new(location, length),
                &NSString::from_str(patch.replacement),
            );
        }
        self.resize_to_text();
        if selection_is_preserved {
            state.text.setSelectedRange(selection);
        }
        if follows_tail {
            let end = new.encode_utf16().count();
            state.text.scrollRangeToVisible(NSRange::new(end, 0));
        } else {
            state.text.scrollPoint(visible.origin);
        }
    }
}

pub(crate) struct NativePreview {
    notify: Option<PreviewNotify>,
    window: Option<Retained<PreviewWindow>>,
}

/// AppKit routes Cmd editing through menu key equivalents to the first responder.
/// Register standard actions once when the lazily created preview first needs them.
fn install_edit_menu(mtm: MainThreadMarker) {
    let app = NSApplication::sharedApplication(mtm);
    let main = app.mainMenu().unwrap_or_else(|| NSMenu::new(mtm));
    let edit = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str("编辑"));
    for (title, action, key) in [
        ("剪切", sel!(cut:), "x"),
        ("复制", sel!(copy:), "c"),
        ("粘贴", sel!(paste:), "v"),
        ("全选", sel!(selectAll:), "a"),
    ] {
        // SAFETY: These are standard NSText responder actions; nil targets use the
        // active responder chain, so editing stays in the focused native text view.
        let item = unsafe {
            edit.addItemWithTitle_action_keyEquivalent(
                &NSString::from_str(title),
                Some(action),
                &NSString::from_str(key),
            )
        };
        item.setKeyEquivalentModifierMask(NSEventModifierFlags::Command);
    }
    let item = NSMenuItem::new(mtm);
    item.setTitle(&NSString::from_str("编辑"));
    item.setSubmenu(Some(&edit));
    main.addItem(&item);
    app.setMainMenu(Some(&main));
}

impl NativePreview {
    pub(crate) fn new(notify: PreviewNotify) -> Self {
        Self {
            notify: Some(notify),
            window: None,
        }
    }

    fn create(&mut self) -> Result<()> {
        let mtm = MainThreadMarker::new().ok_or_else(|| anyhow!("预览窗口需要在主线程创建"))?;
        install_edit_menu(mtm);
        let available = NSScreen::mainScreen(mtm)
            .map(|s| s.visibleFrame().size)
            .unwrap_or(NSSize::new(800.0, 600.0));
        let width = 420.0_f64.min((available.width - 40.0).max(240.0));
        let height = 84.0;
        let frame = |x, y, w, h| NSRect::new(NSPoint::new(x, y), NSSize::new(w, h));
        let text = NSTextView::initWithFrame(
            NSTextView::alloc(mtm),
            frame(0.0, 0.0, width - 20.0, height - 6.0),
        );
        text.setEditable(true);
        text.setSelectable(true);
        text.setRichText(false);
        text.setDrawsBackground(false);
        text.setFont(Some(&NSFont::systemFontOfSize(15.0)));
        text.setTextColor(Some(&NSColor::textColor()));
        text.setMinSize(NSSize::new(0.0, height - 6.0));
        text.setMaxSize(NSSize::new(width - 20.0, f64::MAX));
        text.setVerticallyResizable(true);
        text.setHorizontallyResizable(false);
        text.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable);
        text.setTextContainerInset(NSSize::new(0.0, 0.0));
        if let Some(container) = unsafe { text.textContainer() } {
            container.setContainerSize(NSSize::new(width - 20.0, f64::MAX));
            container.setWidthTracksTextView(true);
            container.setLineFragmentPadding(0.0);
        }
        let content: Retained<BubbleView> = unsafe {
            msg_send![super(BubbleView::alloc(mtm).set_ivars(())), initWithFrame: frame(0.0, 0.0, width, height)]
        };
        let status = NSTextField::labelWithString(&NSString::from_str(""), mtm);
        status.setFont(Some(&NSFont::systemFontOfSize(12.0)));
        status.setTextColor(Some(&NSColor::secondaryLabelColor()));
        status.setHidden(true);
        content.addSubview(&status);
        let scroll = NSScrollView::initWithFrame(
            NSScrollView::alloc(mtm),
            frame(10.0, 3.0, width - 20.0, height - 6.0),
        );
        scroll.setHasVerticalScroller(true);
        scroll.setAutohidesScrollers(true);
        scroll.setDrawsBackground(false);
        scroll.setDocumentView(Some(&text));
        content.addSubview(&scroll);
        let this = PreviewWindow::alloc(mtm).set_ivars(WindowState {
            notify: self.notify.take().expect("preview is created once"),
            displayed: Cell::new(None),
            keys: RefCell::new(ConfirmationKey::default()),
            text: text.clone(),
            status,
            scroll,
            max_width: width,
            anchor: Cell::new(None),
            last_origin: Cell::new(None),
            retry_allowed: Cell::new(true),
        });
        // SAFETY: Correct NSWindow initializer. Rust retains the window; closing must not release it.
        let window: Retained<PreviewWindow> = unsafe {
            msg_send![super(this),
                initWithContentRect: frame(0.0, 0.0, width, height),
                styleMask: NSWindowStyleMask::Borderless,
                backing: NSBackingStoreType::Buffered,
                defer: false
            ]
        };
        unsafe {
            window.setReleasedWhenClosed(false);
        }
        window.setTitle(&NSString::from_str("ViberWhisper · 待确认"));
        window.setOpaque(false);
        window.setBackgroundColor(Some(&NSColor::clearColor()));
        window.setHasShadow(true);
        window.setMovableByWindowBackground(true);
        window.setLevel(3);
        window.setHidesOnDeactivate(false);
        window.setDelegate(Some(ProtocolObject::from_ref(&*window)));
        text.setDelegate(Some(ProtocolObject::from_ref(&*window)));
        window.setContentView(Some(&content));
        window.center();
        self.window = Some(window);
        Ok(())
    }

    pub(crate) fn show(
        &mut self,
        displayed: DisplayedDestination,
        text: &str,
        destination: &str,
        anchor: Option<PreviewRect>,
        warning: Option<&str>,
    ) -> Result<()> {
        if self.window.is_none() {
            self.create()?;
        }
        let window = self.window.as_ref().expect("created window");
        window.ivars().displayed.set(Some(displayed));
        window.ivars().anchor.set(anchor);
        window.ivars().last_origin.set(None);
        window.ivars().keys.borrow_mut().reset();
        window.ivars().text.setString(&NSString::from_str(text));
        window.ivars().text.setEditable(true);
        window.setTitle(&NSString::from_str(&format!(
            "ViberWhisper · {destination}"
        )));
        window.ivars().retry_allowed.set(true);
        window.set_message(warning);
        if anchor.is_none() {
            window.center();
            window.ivars().last_origin.set(Some(window.frame().origin));
        }
        window
            .ivars()
            .text
            .setSelectedRange(NSRange::new(text.encode_utf16().count(), 0));
        self.focus();
        Ok(())
    }

    pub(crate) fn show_streaming(
        &mut self,
        displayed: DisplayedDestination,
        text: &str,
        destination: &str,
        anchor: Option<PreviewRect>,
        activate: bool,
    ) -> Result<()> {
        if self.window.is_none() {
            self.create()?;
        }
        let window = self.window.as_ref().expect("created window");
        let state = window.ivars();
        state.displayed.set(Some(displayed));
        state.anchor.set(anchor);
        state.last_origin.set(None);
        state.keys.borrow_mut().reset();
        state.retry_allowed.set(false);
        state.text.setEditable(false);
        state.text.setSelectable(true);
        state.text.setString(&NSString::from_str(text));
        if let Some(undo) = state.text.undoManager() {
            undo.removeAllActions();
        }
        window.setTitle(&NSString::from_str(&format!(
            "ViberWhisper · {destination}"
        )));
        window.set_message(None);
        if anchor.is_none() {
            window.center();
            state.last_origin.set(Some(window.frame().origin));
        }
        state
            .text
            .setSelectedRange(NSRange::new(text.encode_utf16().count(), 0));
        if activate {
            self.focus();
        } else {
            window.orderFront(None);
        }
        Ok(())
    }

    /// Update only destination metadata and placement. In particular, do not use
    /// show/show_streaming here: both replace the native editor's current contents.
    pub(crate) fn relocate(
        &mut self,
        displayed: DisplayedDestination,
        destination: &str,
        anchor: Option<PreviewRect>,
        warning: Option<&str>,
    ) -> Result<()> {
        let window = self
            .window
            .as_ref()
            .ok_or_else(|| anyhow!("预览窗口尚未创建"))?;
        let state = window.ivars();
        ensure!(state.displayed.get().is_some(), "预览会话已结束");
        let selection = state.text.selectedRange();
        let visible = state.scroll.documentVisibleRect().origin;
        if state.displayed.get() == Some(displayed) {
            return Ok(());
        }
        state.anchor.set(anchor);
        // A user may have moved the previously centered bubble. That old origin is not
        // evidence against the newly qualified anchor supplied by this click.
        state.last_origin.set(None);
        window.setTitle(&NSString::from_str(&format!(
            "ViberWhisper · {destination}"
        )));
        window.set_message(warning);
        if anchor.is_none() {
            window.center();
            state.last_origin.set(Some(window.frame().origin));
        }
        if state.text.selectedRange() != selection {
            state.text.setSelectedRange(selection);
        }
        state.text.scrollPoint(visible);
        state.displayed.set(Some(displayed));
        Ok(())
    }

    pub(crate) fn update_text(
        &mut self,
        text: &str,
        ready: bool,
        warning: Option<&str>,
    ) -> Result<()> {
        let window = self
            .window
            .as_ref()
            .ok_or_else(|| anyhow!("预览窗口尚未创建"))?;
        window.replace_streaming_text(text);
        let state = window.ivars();
        if ready {
            state.keys.borrow_mut().reset();
            state.retry_allowed.set(true);
            state.text.setEditable(true);
            if let Some(undo) = state.text.undoManager() {
                undo.removeAllActions();
            }
        } else {
            state.retry_allowed.set(false);
            state.text.setEditable(false);
        }
        window.set_message(warning);
        Ok(())
    }

    pub(crate) fn show_error(&mut self, error: &str, retry_allowed: bool) {
        if let Some(window) = &self.window {
            window.ivars().retry_allowed.set(retry_allowed);
            window.set_message(Some(error));
        }
        self.focus();
    }

    #[allow(deprecated)]
    pub(crate) fn focus(&self) {
        if let Some(window) = &self.window {
            NSApplication::sharedApplication(window.mtm()).activateIgnoringOtherApps(true);
            window.makeKeyAndOrderFront(None);
            if window.ivars().scroll.isHidden() {
                window.makeFirstResponder(None);
            } else {
                window.makeFirstResponder(Some(&window.ivars().text));
            }
        }
    }
    /// Filter the bubble before a queued confirmation can hide it and expose another editor.
    pub(crate) fn hit_test(&self, (x, y): (f64, f64)) -> bool {
        let Some(window) = self.window.as_ref().filter(|w| w.isVisible()) else {
            return false;
        };
        let Some(primary) = NSScreen::screens(window.mtm()).firstObject() else {
            return false;
        };
        let frame = primary.frame();
        let point = NSPoint::new(x, frame.origin.y + frame.size.height - y);
        NSWindow::windowNumberAtPoint_belowWindowWithWindowNumber(point, 0, window.mtm())
            == window.windowNumber()
    }

    pub(crate) fn hide(&self) {
        if let Some(window) = &self.window {
            window.orderOut(None);
        }
    }
    pub(crate) fn close(&mut self) {
        if let Some(window) = &self.window {
            window.ivars().displayed.set(None);
            window.ivars().anchor.set(None);
            window.ivars().last_origin.set(None);
            window.ivars().keys.borrow_mut().reset();
            window.orderOut(None);
            window.ivars().text.setString(&NSString::from_str(""));
            window.set_message(None);
        }
    }
}
