//! Services only the embedder can provide: a user who answers dialogs, and
//! somewhere to put new windows. A page without a host keeps the headless
//! defaults (`confirm()` is false, `window.open()` returns null).

use crate::ops::PendingNavigation;

pub struct DialogRequest<'a> {
    /// "alert", "confirm" or "prompt", as CDP spells them.
    pub kind: &'a str,
    pub message: &'a str,
    pub default_prompt: &'a str,
    pub url: &'a str,
}

pub trait PageHost: Send + Sync {
    /// Show a dialog and block until it is answered. `None` means nobody is
    /// there to answer; `Some(None)` is a dismissal and `Some(Some(text))`
    /// an acceptance carrying the prompt text.
    fn dialog(&self, request: DialogRequest<'_>) -> Option<Option<String>>;

    /// Whether a page opened by script would be noticed by anyone.
    fn accepts_windows(&self) -> bool;

    /// Whether files a page asks to save have a destination.
    fn accepts_downloads(&self) -> bool;
}

/// Work a page asked its host for. Queued by ops and drained between turns,
/// because it creates, closes or navigates other pages.
pub enum PageRequest {
    Open { window: u32, navigation: Option<PendingNavigation> },
    Steer { window: u32, url: String },
    Close { window: u32 },
    CloseSelf,
    /// `<a download>`: `bytes` is set when the page already holds the data.
    Download { url: String, name: String, bytes: Option<Vec<u8>> },
}

/// A script can open windows in a loop while the host only drains between
/// turns; past this many the newest requests are dropped.
pub(crate) const MAX_PAGE_REQUESTS: usize = 64;

pub(crate) fn next_window_id() -> u32 {
    use std::sync::atomic::{AtomicU32, Ordering};
    static NEXT: AtomicU32 = AtomicU32::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed).max(1)
}
