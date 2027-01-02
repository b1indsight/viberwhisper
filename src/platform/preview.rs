//! Native confirmation windows live on the UI thread. Destinations are captured and
//! retained by the finalization worker; only commands and display data cross threads.

use std::time::{Duration, Instant};

use anyhow::Result;

use crate::session::SessionId;

#[path = "preview/placement.rs"]
mod placement;
pub(crate) use placement::PreviewRect;
pub(super) use placement::preview_origin;

#[path = "preview/text.rs"]
mod text;
pub(crate) use text::TextPatch;

#[cfg(target_os = "macos")]
pub(crate) use super::macos::preview::{NativePreview, NativeTarget};
#[cfg(target_os = "windows")]
pub(crate) use super::windows::preview::{NativePreview, NativeTarget};

/// Only the destination worker advances this session-local counter.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DestinationRevision(pub u64);

/// Stored by the native window and copied at key release, before events are queued.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DisplayedDestination {
    pub session_id: SessionId,
    pub revision: DestinationRevision,
}

impl From<SessionId> for DisplayedDestination {
    fn from(session_id: SessionId) -> Self {
        Self {
            session_id,
            revision: DestinationRevision::default(),
        }
    }
}

impl DisplayedDestination {
    pub(crate) fn event(self, action: PreviewAction) -> PreviewEvent {
        PreviewEvent {
            session_id: self.session_id,
            revision: self.revision,
            action,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) enum PreviewAction {
    Confirm { released_at: Instant, text: String },
    Cancel,
}

#[derive(Debug, Clone)]
pub(crate) struct PreviewEvent {
    pub revision: DestinationRevision,
    pub session_id: SessionId,
    pub action: PreviewAction,
}

pub(crate) type PreviewNotify = Box<dyn Fn(PreviewEvent)>;

/// Opaque for this process only. Never send window titles to recognition or disk.
#[cfg(any(target_os = "macos", target_os = "windows"))]
pub(crate) fn scene_key(identity: impl std::hash::Hash) -> u64 {
    use std::{
        hash::{BuildHasher, RandomState},
        sync::LazyLock,
    };
    static KEYS: LazyLock<RandomState> = LazyLock::new(RandomState::new);
    KEYS.hash_one(identity)
}

/// Passed synchronously to the writer on the destination worker. Only macOS
/// resolves focus again between validation and choosing an insertion route.
#[derive(Default)]
pub(crate) struct ValidatedFocus {
    #[cfg(target_os = "macos")]
    pub(super) element:
        Option<objc2_core_foundation::CFRetained<objc2_application_services::AXUIElement>>,
}

/// A native destination stays on the worker that captured it. Validation must also
/// run immediately before injection, after any platform focus-settling delay.
pub(crate) trait DeliveryTarget {
    /// Only a positive native identity match permits reuse of an earlier anchor.
    fn same_input(&self, _other: &Self) -> bool
    where
        Self: Sized,
    {
        false
    }
    fn name(&self) -> String;
    fn scene_key(&self) -> Option<u64> {
        None
    }
    fn preview_anchor(&self) -> Option<PreviewRect> {
        None
    }
    fn restore(&self) -> Result<()>;
    fn validate(&self) -> Result<()>;
    fn validate_for_write(&self) -> Result<ValidatedFocus> {
        self.validate()?;
        Ok(ValidatedFocus::default())
    }
}

/// Both native windows consume confirmation key-down and repeat events, but only
/// emit an action after its matching release. Losing focus disarms the key.
#[derive(Default)]
pub(super) struct ConfirmationKey(Option<PreviewKey>);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PreviewKey {
    Confirm,
    Cancel,
}

impl ConfirmationKey {
    pub(super) fn press(&mut self, action: PreviewKey, is_repeat: bool) {
        if !is_repeat {
            self.0 = Some(action);
        }
    }
    pub(super) fn release(&mut self, action: PreviewKey) -> Option<PreviewKey> {
        if self.0 == Some(action) {
            self.0.take()
        } else {
            None
        }
    }
    pub(super) fn reset(&mut self) {
        self.0 = None;
    }
}

const ACTIVATION_LIMIT: Duration = Duration::from_millis(500);

/// Start the retry budget at the actual mouse release. A burst of rejected
/// clicks must not add a fresh half-second delay per queued point.
pub(super) fn wait_for_click(
    occurred_at: Instant,
    validate: impl FnMut() -> Result<()>,
) -> Result<()> {
    retry_click(validate, || occurred_at.elapsed(), std::thread::sleep)
}

fn retry_click(
    validate: impl FnMut() -> Result<()>,
    mut elapsed: impl FnMut() -> Duration,
    pause: impl FnMut(Duration),
) -> Result<()> {
    retry_activation(validate, &mut elapsed, pause)?;
    // A slow provider can resolve a stale point against a newly focused editor.
    // Restoration has a saved identity and can accept a late successful check.
    anyhow::ensure!(elapsed() < ACTIVATION_LIMIT, "Input event expired");
    Ok(())
}

/// Native activation may finish on another input queue. Retry validation on the
/// worker for up to 500 ms, retaining the final error when the target never settles.
pub(super) fn wait_for_activation(validate: impl FnMut() -> Result<()>) -> Result<()> {
    let started = Instant::now();
    retry_activation(validate, || started.elapsed(), std::thread::sleep)
}

fn retry_activation(
    mut validate: impl FnMut() -> Result<()>,
    mut elapsed: impl FnMut() -> Duration,
    mut pause: impl FnMut(Duration),
) -> Result<()> {
    let mut last_error = None;
    // Check again after every sleep, including an overshoot of the last interval.
    while elapsed() < ACTIVATION_LIMIT {
        match validate() {
            Ok(()) => return Ok(()),
            Err(error) => last_error = Some(error),
        }
        let remaining = ACTIVATION_LIMIT.saturating_sub(elapsed());
        if !remaining.is_zero() {
            pause(Duration::from_millis(10).min(remaining));
        }
    }
    Err(last_error.unwrap_or_else(|| anyhow::anyhow!("Input event expired")))
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
mod fallback {
    use super::*;
    pub(crate) struct NativeTarget;
    impl NativeTarget {
        pub(crate) fn capture() -> Result<Self> {
            anyhow::bail!("Desktop preview is unsupported on this platform")
        }
        pub(crate) fn capture_at_stop() -> Result<Self> {
            Self::capture()
        }
        pub(crate) fn capture_after_click(_: (f64, f64), _: Instant) -> Result<Self> {
            Self::capture()
        }
    }
    impl DeliveryTarget for NativeTarget {
        fn name(&self) -> String {
            "Unsupported platform".into()
        }
        fn restore(&self) -> Result<()> {
            anyhow::bail!("Desktop preview is unsupported on this platform")
        }
        fn validate(&self) -> Result<()> {
            self.restore()
        }
    }
    pub(crate) struct NativePreview;
    impl NativePreview {
        pub(crate) fn new(_: PreviewNotify) -> Self {
            Self
        }
        pub(crate) fn show(
            &mut self,
            _: DisplayedDestination,
            _: &str,
            _: &str,
            _: Option<PreviewRect>,
            _: Option<&str>,
        ) -> Result<()> {
            anyhow::bail!("Desktop preview is unsupported on this platform")
        }
        pub(crate) fn show_error(&mut self, _: &str, _: bool) {}
        pub(crate) fn show_streaming(
            &mut self,
            _: DisplayedDestination,
            _: &str,
            _: &str,
            _: Option<PreviewRect>,
            _: bool,
        ) -> Result<()> {
            anyhow::bail!("Desktop preview is unsupported on this platform")
        }
        pub(crate) fn update_text(&mut self, _: &str, _: bool, _: Option<&str>) -> Result<()> {
            anyhow::bail!("Desktop preview is unsupported on this platform")
        }
        pub(crate) fn relocate(
            &mut self,
            _: DisplayedDestination,
            _: &str,
            _: Option<PreviewRect>,
            _: Option<&str>,
        ) -> Result<()> {
            anyhow::bail!("Desktop preview is unsupported on this platform")
        }
        pub(crate) fn hit_test(&self, _: (f64, f64)) -> bool {
            false
        }
        pub(crate) fn focus(&self) {}
        pub(crate) fn hide(&self) {}
        pub(crate) fn close(&mut self) {}
        #[cfg(feature = "integration")]
        pub(crate) fn smoke_streaming(&mut self) -> Result<()> {
            anyhow::bail!("Unsupported platform")
        }
        #[cfg(feature = "integration")]
        pub(crate) fn smoke_confirmation(
            &self,
            _: &str,
            _: &dyn Fn() -> Result<()>,
        ) -> Result<bool> {
            anyhow::bail!("Unsupported platform")
        }
    }
}
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub(crate) use fallback::{NativePreview, NativeTarget};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activation_waits_for_focus_and_times_out_without_hanging() {
        use std::cell::Cell;
        use std::time::Duration;
        // The other app's input queue has not processed activation yet. The wait
        // must allow it to settle, while an unresponsive app must return an error.
        let elapsed = Cell::new(Duration::ZERO);
        let active = Cell::new(false);
        assert!(
            retry_activation(
                || {
                    anyhow::ensure!(active.get(), "activation pending");
                    Ok(())
                },
                || elapsed.get(),
                |delay| {
                    elapsed.set(elapsed.get() + delay);
                    active.set(true);
                },
            )
            .is_ok()
        );
        elapsed.set(Duration::ZERO);
        let result = retry_activation(
            || anyhow::bail!("activation pending"),
            || elapsed.get(),
            |delay| elapsed.set(elapsed.get() + delay),
        );
        assert_eq!(result.unwrap_err().to_string(), "activation pending");
        assert_eq!(elapsed.get(), Duration::from_millis(500));
    }

    #[test]
    fn queued_clicks_share_the_elapsed_activation_budget() {
        // The first missed hit consumed the deadline of several queued releases.
        // Expired points must never be hit-tested against a newly focused window.
        let elapsed = std::cell::Cell::new(Duration::from_millis(497));
        for _ in 0..8 {
            assert!(
                retry_click(
                    || {
                        assert!(elapsed.get() < ACTIVATION_LIMIT);
                        anyhow::bail!("no editor")
                    },
                    || elapsed.get(),
                    |delay| elapsed.set(elapsed.get() + delay),
                )
                .is_err()
            );
        }
        assert_eq!(elapsed.get(), ACTIVATION_LIMIT);
        assert!(
            retry_click(
                || panic!("expired click was retried"),
                || elapsed.get(),
                |_| unreachable!()
            )
            .is_err()
        );
    }

    #[test]
    fn click_probe_cannot_succeed_after_deadline() {
        // Both an oversleep and a slow native lookup can expose an editor
        // that gained focus long after the original mouse release.
        for slow_lookup in [true, false] {
            let elapsed = std::cell::Cell::new(Duration::from_millis(499));
            let result = retry_click(
                || {
                    assert!(elapsed.get() < ACTIVATION_LIMIT);
                    anyhow::ensure!(slow_lookup, "missed click");
                    elapsed.set(Duration::from_millis(505));
                    Ok(())
                },
                || elapsed.get(),
                |_| elapsed.set(Duration::from_millis(505)),
            );
            assert!(result.is_err());
        }
    }

    #[test]
    fn confirmation_waits_for_release_and_drops_focus_lost_keys() {
        // Held Enter must never hide the preview while its repeats can still reach
        // a chat application; an Enter pressed in another window is not confirmation.
        let mut key = ConfirmationKey::default();
        assert_eq!(key.release(PreviewKey::Confirm), None);
        // A repeat inherited from another window cannot confirm this bubble.
        key.press(PreviewKey::Confirm, true);
        assert_eq!(key.release(PreviewKey::Confirm), None);
        key.press(PreviewKey::Confirm, false);
        for _ in 0..5 {
            key.press(PreviewKey::Confirm, true);
        }
        assert_eq!(key.release(PreviewKey::Confirm), Some(PreviewKey::Confirm));
        assert_eq!(key.release(PreviewKey::Confirm), None);
        key.press(PreviewKey::Confirm, false);
        key.reset();
        key.press(PreviewKey::Confirm, true);
        assert_eq!(key.release(PreviewKey::Confirm), None);
    }
}
