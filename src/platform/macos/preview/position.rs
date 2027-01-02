//! Captures AX insertion geometry before focus changes and maps display coordinates for AppKit.

use std::ptr::{NonNull, null};

use anyhow::{Result, anyhow, ensure};
use objc2::MainThreadMarker;
use objc2_app_kit::NSScreen;
use objc2_application_services::{AXError, AXTextMarkerRange, AXUIElement, AXValue, AXValueType};
use objc2_core_foundation::{CFBoolean, CFRange, CFRetained, CFString, CFType};
use objc2_foundation::{NSPoint, NSRect, NSSize};

use super::super::accessibility::{copy_attribute, native_error};
use super::AccessibilityError;
use crate::platform::preview::{PreviewRect, preview_origin};

fn attribute(element: &AXUIElement, name: &'static str) -> Result<CFRetained<AXValue>> {
    copy_attribute(
        element,
        &CFString::from_static_str(name),
        "preview position",
    )?
    .downcast::<AXValue>()
    .map_err(|_| anyhow!("输入位置的辅助功能类型无效"))
}

fn marker_at_end(selection: &AXTextMarkerRange) -> CFRetained<AXTextMarkerRange> {
    // SAFETY: Both endpoints come from the same live AX range. Keep marker data opaque.
    unsafe {
        let end = selection.end_marker();
        AXTextMarkerRange::new(None, &end, &end)
    }
}

fn marker_bounds(element: &AXUIElement) -> Result<PreviewRect> {
    let selection = copy_attribute(
        element,
        &CFString::from_static_str("AXSelectedTextMarkerRange"),
        "preview text marker",
    )?
    .downcast::<AXTextMarkerRange>()
    .map_err(|_| anyhow!("输入位置的文本标记类型无效"))?;
    range_bounds(
        element,
        "AXBoundsForTextMarkerRange",
        &marker_at_end(&selection),
    )
}

fn caret_bounds(element: &AXUIElement) -> Result<PreviewRect> {
    let selected = attribute(element, "AXSelectedTextRange")?;
    let mut range = CFRange {
        location: 0,
        length: 0,
    };
    // SAFETY: Each out-pointer has the exact layout declared by its AXValueType.
    ensure!(
        unsafe { selected.value(AXValueType::CFRange, NonNull::from(&mut range).cast()) },
        "无法读取选择范围"
    );
    ensure!(range.location >= 0 && range.length >= 0, "输入位置范围无效");
    range.location = range
        .location
        .checked_add(range.length)
        .ok_or_else(|| anyhow!("输入位置范围溢出"))?;
    range.length = 0;
    let parameter = unsafe { AXValue::new(AXValueType::CFRange, NonNull::from(&mut range).cast()) }
        .ok_or_else(|| anyhow!("无法构造输入位置范围"))?;
    range_bounds(element, "AXBoundsForRange", &parameter)
}

fn range_bounds(
    element: &AXUIElement,
    name: &'static str,
    parameter: &CFType,
) -> Result<PreviewRect> {
    let mut result: *const CFType = null();
    let status = unsafe {
        element.copy_parameterized_attribute_value(
            &CFString::from_static_str(name),
            parameter,
            NonNull::from(&mut result),
        )
    };
    if status != AXError::Success {
        return Err(native_error("preview caret bounds", status).into());
    }
    let pointer = NonNull::new(result.cast_mut()).ok_or_else(|| anyhow!("输入位置为空"))?;
    // SAFETY: A successful AX Copy returns a +1 owned CFType.
    let value = unsafe { CFRetained::from_raw(pointer) }
        .downcast::<AXValue>()
        .map_err(|_| anyhow!("输入位置的辅助功能类型无效"))?;
    let mut rect = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(0.0, 0.0));
    ensure!(
        unsafe { value.value(AXValueType::CGRect, NonNull::from(&mut rect).cast()) },
        "无法读取光标坐标"
    );
    PreviewRect::new(
        rect.origin.x,
        rect.origin.y,
        rect.size.width,
        rect.size.height,
    )
    .ok_or_else(|| anyhow!("光标坐标无效"))
}

fn require_input_role(element: &AXUIElement) -> Result<()> {
    let role = copy_attribute(
        element,
        &CFString::from_static_str("AXRole"),
        "preview input role",
    )?
    .downcast::<CFString>()
    .map_err(|_| anyhow!("输入框类型无效"))?;
    ensure!(
        matches!(
            role.to_string().as_str(),
            "AXTextField" | "AXTextArea" | "AXComboBox"
        ),
        "控件没有提供输入位置"
    );
    Ok(())
}

fn input_bounds(element: &AXUIElement) -> Result<PreviewRect> {
    require_input_role(element)?;
    let position = attribute(element, "AXPosition")?;
    let size = attribute(element, "AXSize")?;
    let mut point = NSPoint::new(0.0, 0.0);
    let mut dimensions = NSSize::new(0.0, 0.0);
    // SAFETY: These are the exact CGPoint / CGSize out-pointer types.
    ensure!(
        unsafe { position.value(AXValueType::CGPoint, NonNull::from(&mut point).cast()) }
            && unsafe { size.value(AXValueType::CGSize, NonNull::from(&mut dimensions).cast()) },
        "无法读取输入框坐标"
    );
    PreviewRect::new(point.x, point.y, dimensions.width, dimensions.height)
        .ok_or_else(|| anyhow!("输入框坐标无效"))
}

/// Geometry is advisory: unsupported controls keep the existing centered preview.
pub(super) fn capture_anchor(element: Option<&AXUIElement>) -> Option<PreviewRect> {
    let element = element?;
    // Web editors can expose valid markers even when numeric ranges have zero height.
    if let Ok(rect) = marker_bounds(element) {
        return Some(rect);
    }
    match caret_bounds(element) {
        Ok(rect) => return Some(rect),
        Err(error) => tracing::debug!(%error, "Caret bounds unavailable; trying input bounds"),
    }
    match input_bounds(element) {
        Ok(rect) => Some(rect),
        Err(error) => {
            tracing::debug!(%error, "Input bounds unavailable; keeping centered preview");
            None
        }
    }
}

/// A late click is eligible only on the retained focused editor, not on a stale focus
/// behind a button, the Dock or our window. Writability is queried without setting any
/// AX attribute; selection support alone would also accept read-only text controls.
pub(super) fn capture_after_click(
    element: &AXUIElement,
    point: (f64, f64),
) -> Result<Option<PreviewRect>> {
    ensure!(
        [point.0, point.1]
            .into_iter()
            .all(|value| value.is_finite() && (value as f32).is_finite()),
        "点击坐标无效"
    );
    qualify_click(element, point)?;
    let anchor = capture_anchor(Some(element));
    // AX providers can process a focus or editability change while answering geometry.
    qualify_click(element, point)?;
    Ok(anchor)
}

fn settable(element: &AXUIElement, name: &'static str) -> Result<bool> {
    let mut writable = 0;
    // SAFETY: This is a query with a live Boolean out-pointer; no value is assigned.
    let status = unsafe {
        element.is_attribute_settable(
            &CFString::from_static_str(name),
            NonNull::from(&mut writable),
        )
    };
    match status {
        AXError::Success => Ok(writable != 0),
        AXError::AttributeUnsupported | AXError::NoValue | AXError::NotImplemented => Ok(false),
        _ => Err(native_error("clicked input writability", status).into()),
    }
}

/// Require positive evidence before switching to an editor or reusing a verified one.
pub(super) fn require_editable(element: &AXUIElement) -> Result<()> {
    require_input_role(element)?;
    let enabled = match copy_attribute(
        element,
        &CFString::from_static_str("AXEnabled"),
        "input enabled state",
    ) {
        Ok(value) => {
            let enabled = value
                .downcast::<CFBoolean>()
                .map_err(|_| anyhow!("输入框可用状态无效"))?;
            ensure!(enabled.value(), "输入框已停用");
            true
        }
        // NSTextView can omit AXEnabled. Require writable selected text in
        // that case, since a writable value alone need not be an active editor.
        Err(AccessibilityError::Native { code, .. }) if code == AXError::AttributeUnsupported.0 => {
            false
        }
        Err(error) => return Err(error.into()),
    };
    ensure!(
        settable(element, "AXSelectedText")? || (enabled && settable(element, "AXValue")?),
        "输入框不可编辑"
    );
    Ok(())
}

fn qualify_click(element: &AXUIElement, point: (f64, f64)) -> Result<()> {
    require_editable(element)?;
    let system = unsafe { AXUIElement::new_system_wide() };
    let mut hit = null();
    // SAFETY: The recorded point uses AX/CoreGraphics top-left coordinates, and the
    // successful Copy transfers one retained AX proxy into the owner worker below.
    let status = unsafe {
        system.copy_element_at_position(point.0 as f32, point.1 as f32, NonNull::from(&mut hit))
    };
    if status != AXError::Success {
        return Err(native_error("clicked input hit test", status).into());
    }
    let pointer = NonNull::new(hit.cast_mut()).ok_or_else(|| anyhow!("点击位置没有输入框"))?;
    let mut hit = unsafe { CFRetained::from_raw(pointer) };
    for _ in 0..64 {
        if *hit == *element {
            return Ok(());
        }
        let role = copy_attribute(
            &hit,
            &CFString::from_static_str("AXRole"),
            "clicked element role",
        )?
        .downcast::<CFString>()
        .map_err(|_| anyhow!("点击控件类型无效"))?;
        // Accept text descendants, never a button or a separate nested input whose
        // click left the outer editor focused. The reverse ancestry is not evidence.
        ensure!(
            matches!(role.to_string().as_str(), "AXStaticText" | "AXGroup"),
            "点击位置不是当前输入框"
        );
        hit = copy_attribute(
            &hit,
            &CFString::from_static_str("AXParent"),
            "clicked input ancestry",
        )?
        .downcast::<AXUIElement>()
        .map_err(|_| anyhow!("点击控件归属无效"))?;
    }
    anyhow::bail!("点击位置不是当前输入框")
}

/// AppKit's global Y axis is opposite to AX's; its first screen defines the shared origin.
pub(super) fn screen_geometry(
    anchor: PreviewRect,
    mtm: MainThreadMarker,
) -> Option<(PreviewRect, f64)> {
    let screens = NSScreen::screens(mtm);
    let primary = screens.firstObject()?.frame();
    let top = primary.origin.y + primary.size.height;
    let point = (
        anchor.x + anchor.width / 2.0,
        anchor.y + anchor.height / 2.0,
    );
    screens
        .iter()
        .filter_map(|screen| {
            let frame = screen.visibleFrame();
            let work = PreviewRect::new(
                frame.origin.x,
                top - frame.origin.y - frame.size.height,
                frame.size.width,
                frame.size.height,
            )?;
            let dx = (work.x - point.0)
                .max(0.0)
                .max(point.0 - work.x - work.width);
            let dy = (work.y - point.1)
                .max(0.0)
                .max(point.1 - work.y - work.height);
            Some((work, dx * dx + dy * dy))
        })
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(work, _)| (work, top))
}

pub(super) fn origin(
    anchor: PreviewRect,
    size: NSSize,
    work: PreviewRect,
    screen_top: f64,
) -> NSPoint {
    let (x, y) = preview_origin(anchor, (size.width, size.height), work);
    NSPoint::new(x, screen_top - y - size.height)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marker_caret_collapses_a_selection_to_its_end() {
        let mut start = 1u8;
        let mut end = 2u8;
        // SAFETY: Each pointer addresses one initialized byte copied by AX.
        let selection = unsafe {
            AXTextMarkerRange::with_bytes(
                None,
                NonNull::from(&mut start),
                1,
                NonNull::from(&mut end),
                1,
            )
        };
        let caret = marker_at_end(&selection);
        // SAFETY: The range owns the copied markers. Check lengths before reading.
        unsafe {
            for marker in [caret.start_marker(), caret.end_marker()] {
                assert_eq!(marker.length(), 1);
                assert_eq!(marker.byte_ptr().read(), end);
            }
        }
    }
}
