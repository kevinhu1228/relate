//! Cooperative query cancellation (ADR-0111).
//!
//! A [`CancelToken`] is a shared flag. A caller (for example a transport
//! enforcing a query timeout or handling a disconnect) holds one handle and
//! cancels it; the thread executing the query holds a cloned handle and stops
//! at its next cancellation check with a typed error whose message contains
//! `"query cancelled"`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// A cooperative cancellation flag shared between a query's caller and the
/// worker executing it (ADR-0111).
///
/// Cloning shares the same underlying flag, so a transport can cancel a query
/// it did not start. A `CancelToken` that is never cancelled lets a query run
/// to completion, which is how [`crate::Error`]'s callers that do not care
/// about cancellation use it.
///
/// ```
/// use relate_core::CancelToken;
///
/// let token = CancelToken::new();
/// assert!(!token.is_cancelled());
/// let transport = token.clone();
/// transport.cancel();
/// assert!(token.is_cancelled());
/// ```
#[derive(Debug, Clone, Default)]
pub struct CancelToken {
    cancelled: Arc<AtomicBool>,
    /// Set (before `cancelled`) only by the statement deadline
    /// ([`crate::deadline`]): the cause that lets the engine answer
    /// [`crate::Error::TimedOut`] rather than a plain cancellation.
    timed_out: Arc<AtomicBool>,
}

impl CancelToken {
    /// A fresh token that is not cancelled.
    pub fn new() -> Self {
        Self::default()
    }

    /// Cancel the query sharing this token. Idempotent.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    /// Whether [`Self::cancel`] has been called on this token or any clone.
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    /// Cancel because the statement deadline passed. The cause is stored
    /// first, so an observer that sees the cancellation also sees why.
    pub(crate) fn cancel_timed_out(&self) {
        self.timed_out.store(true, Ordering::Release);
        self.cancel();
    }

    /// Whether the cancellation (if any) came from the statement deadline.
    pub fn timed_out(&self) -> bool {
        self.timed_out.load(Ordering::Acquire)
    }

    /// The one canonical cancellation poll (ADR-0111): `Ok(())` while the
    /// statement runs, the typed cancellation error once a caller (or the
    /// statement deadline) cancelled. Every evaluation site that can run
    /// slow work reads this — the view's `check_cancelled`, the
    /// comparison-only regex entries that hold no view but carry the
    /// bare handle — so the read has one spelling and one home.
    pub fn check(&self) -> crate::Result<()> {
        if self.is_cancelled() {
            Err(crate::Error::cancelled())
        } else {
            Ok(())
        }
    }
}

/// The one cancellation poll for an optional handle: `Ok(())` while the
/// statement runs, the typed cancellation error once a caller (or the
/// statement deadline) cancelled. `None` is a statement that does not
/// participate in cancellation (tests, diagnostics, the internal write
/// views) and is never cancelled. Every site that holds the optional form
/// reads this — the executor view's `check_cancelled` and the vector
/// companion's build loop — so the policy has one spelling beside
/// [`CancelToken::check`].
pub fn check_cancelled(token: Option<&CancelToken>) -> crate::Result<()> {
    match token {
        Some(token) => token.check(),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clones_share_the_flag() {
        let token = CancelToken::new();
        let clone = token.clone();
        assert!(!clone.is_cancelled());
        token.cancel();
        assert!(clone.is_cancelled());
        clone.cancel();
        assert!(token.is_cancelled());
    }

    /// The optional-handle poll: no token never cancels, and a cancelled
    /// token yields the typed error.
    #[test]
    fn the_optional_poll_reads_its_token() {
        assert!(check_cancelled(None).is_ok());
        let token = CancelToken::new();
        assert!(check_cancelled(Some(&token)).is_ok());
        token.cancel();
        assert_eq!(
            check_cancelled(Some(&token)).unwrap_err(),
            crate::Error::cancelled()
        );
    }
}
