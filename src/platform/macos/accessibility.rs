use std::ptr::NonNull;

use objc2_app_kit::NSWorkspace;
use objc2_application_services::{AXError, AXIsProcessTrusted, AXUIElement};
use objc2_core_foundation::{CFRetained, CFString, CFType};

use super::{AccessibilityError, AccessibilityInsert, AccessibilityWriter};

const FOCUSED_UI_ELEMENT_ATTRIBUTE: &str = "AXFocusedUIElement";
const SELECTED_TEXT_ATTRIBUTE: &str = "AXSelectedText";
const SUBROLE_ATTRIBUTE: &str = "AXSubrole";
const SECURE_TEXT_FIELD_SUBROLE: &str = "AXSecureTextField";

pub(super) struct NativeAccessibility<'a> {
    pub(super) expected: Option<&'a AXUIElement>,
}

pub(super) fn native_error(operation: &'static str, error: AXError) -> AccessibilityError {
    if error == AXError::APIDisabled {
        AccessibilityError::PermissionDenied
    } else {
        AccessibilityError::Native {
            operation,
            code: error.0,
        }
    }
}

fn is_unsupported(error: AXError) -> bool {
    matches!(
        error,
        AXError::AttributeUnsupported | AXError::NoValue | AXError::NotImplemented
    )
}

/// Copies one AX attribute while preserving the Core Foundation create-rule ownership returned by
/// `AXUIElementCopyAttributeValue`.
pub(super) fn copy_attribute(
    element: &AXUIElement,
    attribute: &CFString,
    operation: &'static str,
) -> Result<CFRetained<CFType>, AccessibilityError> {
    let mut value: *const CFType = std::ptr::null();
    // SAFETY: `value` is a valid out-pointer for the duration of the call. A successful Copy call
    // returns a retained Core Foundation object, which is transferred into `CFRetained` below.
    let error = unsafe { element.copy_attribute_value(attribute, NonNull::from(&mut value)) };
    if error != AXError::Success {
        return Err(native_error(operation, error));
    }

    let value = NonNull::new(value.cast_mut()).ok_or(AccessibilityError::Native {
        operation,
        code: AXError::Failure.0,
    })?;
    // SAFETY: The successful AX Copy call returned a non-null object with +1 retain ownership.
    Ok(unsafe { CFRetained::from_raw(value) })
}

fn focused_element() -> Result<CFRetained<AXUIElement>, AccessibilityError> {
    // SAFETY: This function has no pointer parameters or caller-side preconditions.
    if !unsafe { AXIsProcessTrusted() } {
        return Err(AccessibilityError::PermissionDenied);
    }

    // SAFETY: Creating the system-wide AX object has no caller-side preconditions.
    let system = unsafe { AXUIElement::new_system_wide() };
    let focused_attribute = CFString::from_static_str(FOCUSED_UI_ELEMENT_ATTRIBUTE);
    // Some AppKit editors answer the application query while the system-wide
    // focus broker returns CannotComplete. Never retry against a different app.
    let frontmost = || {
        NSWorkspace::sharedWorkspace()
            .frontmostApplication()
            .map(|app| app.processIdentifier())
    };
    let before = frontmost();
    let mut result = copy_attribute(&system, &focused_attribute, "focused element lookup");
    if let Err(AccessibilityError::Native { code, .. }) = &result
        && *code == AXError::CannotComplete.0
        && let Some(pid) = before
    {
        // SAFETY: NSWorkspace supplied the PID for this lookup.
        let application = unsafe { AXUIElement::new_application(pid) };
        // A failed retry must not turn the original messaging failure into
        // NoFocusedElement, which would permit blind Chromium paste.
        result = Ok(copy_attribute(
            &application,
            &focused_attribute,
            "application focus lookup",
        )?);
    }
    if frontmost() != before {
        return Err(native_error(
            "application changed during focus lookup",
            AXError::CannotComplete,
        ));
    }
    match result {
        Ok(value) => {
            value
                .downcast::<AXUIElement>()
                .map_err(|_| AccessibilityError::UnexpectedType {
                    operation: "focused element lookup",
                })
        }
        Err(AccessibilityError::Native { code, .. })
            if code == AXError::NoValue.0
                || code == AXError::AttributeUnsupported.0
                || code == AXError::NotImplemented.0 =>
        {
            Err(AccessibilityError::NoFocusedElement)
        }
        Err(error) => Err(error),
    }
}

fn reject_secure_control(element: &AXUIElement) -> Result<(), AccessibilityError> {
    let subrole_attribute = CFString::from_static_str(SUBROLE_ATTRIBUTE);
    let subrole = match copy_attribute(element, &subrole_attribute, "subrole lookup") {
        Ok(value) => {
            value
                .downcast::<CFString>()
                .map_err(|_| AccessibilityError::UnexpectedType {
                    operation: "subrole lookup",
                })?
        }
        Err(AccessibilityError::Native { code, .. })
            if code == AXError::NoValue.0
                || code == AXError::AttributeUnsupported.0
                || code == AXError::NotImplemented.0 =>
        {
            return Ok(());
        }
        Err(error) => return Err(error),
    };

    if subrole.to_string() == SECURE_TEXT_FIELD_SUBROLE {
        Err(AccessibilityError::SecureControl)
    } else {
        Ok(())
    }
}

pub(super) fn validated_focused_element() -> Result<CFRetained<AXUIElement>, AccessibilityError> {
    let focused = focused_element()?;
    reject_secure_control(&focused)?;
    Ok(focused)
}

impl NativeAccessibility<'_> {
    fn checked_focus(
        &self,
        focused: Result<CFRetained<AXUIElement>, AccessibilityError>,
    ) -> Result<CFRetained<AXUIElement>, AccessibilityError> {
        if let Some(expected) = self.expected {
            match &focused {
                Ok(actual) if **actual != *expected => {
                    return Err(AccessibilityError::FocusChanged);
                }
                // Chromium may only paste without AX focus if we never had an editor.
                Err(AccessibilityError::NoFocusedElement) => {
                    return Err(AccessibilityError::FocusChanged);
                }
                _ => {}
            }
        }
        focused
    }
}

impl AccessibilityWriter for NativeAccessibility<'_> {
    fn validate_paste_destination(&self) -> Result<(), AccessibilityError> {
        self.checked_focus(validated_focused_element()).map(drop)
    }

    fn insert_selected_text(&self, text: &str) -> Result<AccessibilityInsert, AccessibilityError> {
        let focused = self.checked_focus(validated_focused_element())?;

        let selected_text_attribute = CFString::from_static_str(SELECTED_TEXT_ATTRIBUTE);
        let mut settable = 0;
        // SAFETY: `settable` is a valid out-pointer for the duration of this call.
        let error = unsafe {
            focused.is_attribute_settable(&selected_text_attribute, NonNull::from(&mut settable))
        };
        if is_unsupported(error) {
            return Ok(AccessibilityInsert::Unsupported(
                "selected text is unsupported",
            ));
        }
        if error != AXError::Success {
            return Err(native_error("selected-text settable check", error));
        }
        if settable == 0 {
            return Ok(AccessibilityInsert::Unsupported(
                "selected text is not settable",
            ));
        }

        let text = CFString::from_str(text);
        // SAFETY: `CFString` is a supported AX attribute value type and both references remain
        // valid for the duration of the synchronous call.
        let error = unsafe { focused.set_attribute_value(&selected_text_attribute, &text) };
        assignment_result(error)
    }
}

fn assignment_result(error: AXError) -> Result<AccessibilityInsert, AccessibilityError> {
    match error {
        AXError::Success => Ok(AccessibilityInsert::Inserted),
        error if is_unsupported(error) => Ok(AccessibilityInsert::Unsupported(
            "selected-text assignment is unsupported",
        )),
        AXError::APIDisabled | AXError::InvalidUIElement | AXError::IllegalArgument => {
            Err(native_error("selected-text assignment", error))
        }
        // A provider may time out after applying the edit. A retry could duplicate it.
        _ => Err(AccessibilityError::UncertainAssignment(error.0)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writer_rejects_changed_or_missing_saved_focus() {
        // SAFETY: Creating AX handles does not query the application or change focus.
        let expected = unsafe { AXUIElement::new_application(std::process::id() as i32) };
        let other = unsafe { AXUIElement::new_system_wide() };
        let writer = NativeAccessibility {
            expected: Some(&expected),
        };
        assert!(writer.checked_focus(Ok(expected.clone())).is_ok());
        for current in [Ok(other), Err(AccessibilityError::NoFocusedElement)] {
            assert!(matches!(
                writer.checked_focus(current),
                Err(AccessibilityError::FocusChanged)
            ));
        }
    }

    #[test]
    fn rejected_assignment_allows_retry_but_timeout_is_uncertain() {
        for error in [AXError::InvalidUIElement, AXError::IllegalArgument] {
            assert!(
                matches!(assignment_result(error), Err(AccessibilityError::Native { code, .. }) if code == error.0)
            );
        }
        assert!(matches!(
            assignment_result(AXError::CannotComplete),
            Err(AccessibilityError::UncertainAssignment(_))
        ));
    }
}
