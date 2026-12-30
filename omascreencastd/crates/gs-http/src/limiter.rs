//! The shared cap on concurrent HTTP connections.
//!
//! Both listeners (the trusted TLS one and the plaintext discovery one)
//! spawn a thread per accepted connection, so an unbounded accept loop lets
//! a client exhaust file descriptors and threads by opening sockets and
//! sitting silent on them (each idle connection is evicted only after its
//! I/O timeout, and N of them pin N threads meanwhile). The RTSP listener
//! already caps its own connections this way; the HTTP side mirrors that
//! pattern with a lower cap, since a real client holds at most a handful of
//! short-lived requests per interaction.
//!
//! When the cap is full the accept loop closes the fresh connection
//! immediately instead of serving it, so the listener stays responsive and
//! fds are released at once.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// How many HTTP(S) connections may be served at once, across both
/// listeners.
///
/// Each connection is one thread. A real client issues a few requests per
/// interaction; 32 leaves generous headroom for a client that retries while
/// pairing, and bounds what a dribbling client can pin.
pub(crate) const MAX_HTTP_CONNECTIONS: usize = 32;

/// Counts live connections and hands out guards for them.
///
/// One limiter is shared by the plaintext and TLS accept loops so the two
/// listeners together cannot exceed the cap.
#[derive(Debug)]
pub(crate) struct ConnectionLimiter {
    live: Arc<AtomicUsize>,
    cap: usize,
}

impl ConnectionLimiter {
    /// A limiter that allows `cap` concurrent connections.
    pub(crate) fn new(cap: usize) -> Self {
        Self {
            live: Arc::new(AtomicUsize::new(0)),
            cap,
        }
    }

    /// Reserve a slot for a new connection, or `None` when the cap is
    /// already full.
    ///
    /// `fetch_add` returns the previous count, so the check-and-reserve is
    /// atomic without a separate load; the reservation is undone before
    /// `None` is returned.
    pub(crate) fn try_acquire(&self) -> Option<ConnectionGuard> {
        if self.live.fetch_add(1, Ordering::SeqCst) >= self.cap {
            self.live.fetch_sub(1, Ordering::SeqCst);
            return None;
        }
        Some(ConnectionGuard {
            live: Arc::clone(&self.live),
        })
    }

    /// How many connections are currently reserved.
    #[cfg(test)]
    pub(crate) fn live(&self) -> usize {
        self.live.load(Ordering::SeqCst)
    }
}

/// Releases one connection slot when the connection ends.
///
/// Every exit path of the per-connection workers drops this, so no path
/// leaks a slot.
#[derive(Debug)]
pub(crate) struct ConnectionGuard {
    live: Arc<AtomicUsize>,
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.live.fetch_sub(1, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_guard_holds_its_slot_until_it_is_dropped() {
        let limiter = ConnectionLimiter::new(4);
        let guard = limiter.try_acquire().unwrap();
        assert_eq!(limiter.live(), 1);
        {
            let _second = limiter.try_acquire().unwrap();
            assert_eq!(limiter.live(), 2);
        }
        // Dropping the guard releases the slot: no exit path may leak one.
        assert_eq!(limiter.live(), 1);
        drop(guard);
        assert_eq!(limiter.live(), 0);
    }

    #[test]
    fn connections_past_the_cap_are_refused_without_leaking_a_slot() {
        let limiter = ConnectionLimiter::new(2);
        let _first = limiter.try_acquire().unwrap();
        let _second = limiter.try_acquire().unwrap();
        assert!(limiter.try_acquire().is_none());
        assert_eq!(
            limiter.live(),
            2,
            "a refused connection must not have consumed a slot"
        );
        // Refusing does not disturb the accounting: a released slot is
        // usable again.
        drop(_first);
        assert!(limiter.try_acquire().is_some());
    }
}
