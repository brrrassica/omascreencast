//! Token-bucket pacing for the RTP output (M3-T7).
//!
//! The pacer shapes a bursty encoder into a stream that fits the negotiated
//! bitrate. It is a plain token bucket: tokens accrue at the target rate, the
//! bucket holds at most a small burst, and a packet that cannot be paid for yet
//! is delayed by exactly the time its tokens need.
//!
//! Time is passed in rather than read from the clock so the behaviour is
//! deterministic in tests. The caller drives it with a monotonic timestamp.

use std::time::Duration;

/// Bytes per second for a bitrate expressed in kilobits per second.
///
/// `1 kbit/s` is `1000 / 8` bytes per second, not `1024 / 8`: the bitrate in
/// the SDP and in the encoder is decimal.
#[must_use]
pub fn bytes_per_second(bitrate_kbps: u32) -> f64 {
    f64::from(bitrate_kbps) * 1000.0 / 8.0
}

/// A token bucket that paces RTP output.
#[derive(Debug, Clone)]
pub struct Pacer {
    rate_bytes_per_sec: f64,
    burst_bytes: f64,
    tokens: f64,
    last_refill: Duration,
}

impl Pacer {
    /// Create a pacer for `bitrate_kbps` with a burst allowance of `burst_ms`.
    ///
    /// The bucket starts full, so the first packet of a session is never
    /// delayed by an empty bucket.
    #[must_use]
    pub fn new(bitrate_kbps: u32, burst_ms: u32, now: Duration) -> Self {
        let rate = bytes_per_second(bitrate_kbps);
        let burst = rate * f64::from(burst_ms) / 1000.0;
        Self {
            rate_bytes_per_sec: rate,
            burst_bytes: burst.max(1.0),
            tokens: burst.max(1.0),
            last_refill: now,
        }
    }

    /// The configured rate in bytes per second.
    #[must_use]
    pub fn rate_bytes_per_sec(&self) -> f64 {
        self.rate_bytes_per_sec
    }

    /// The maximum number of bytes the bucket can hold.
    #[must_use]
    pub fn burst_bytes(&self) -> f64 {
        self.burst_bytes
    }

    /// Tokens currently available, after refilling to `now`.
    pub fn tokens_at(&mut self, now: Duration) -> f64 {
        self.refill(now);
        self.tokens
    }

    /// How long the caller must wait before sending `bytes`, and debit them.
    ///
    /// A return of [`Duration::ZERO`] means send now. A longer duration means
    /// the caller should sleep (or drop, for a video frame) and then send; the
    /// tokens are reserved now so two packets cannot both spend the same
    /// tokens.
    pub fn delay_for(&mut self, bytes: usize, now: Duration) -> Duration {
        self.refill(now);
        let needed = bytes as f64;
        if self.tokens >= needed {
            self.tokens -= needed;
            return Duration::ZERO;
        }
        let missing = needed - self.tokens;
        // The bucket is now fully spent; the wait is exactly the time the
        // missing tokens take to accrue at the configured rate.
        self.tokens = 0.0;
        if self.rate_bytes_per_sec <= 0.0 {
            return Duration::MAX;
        }
        let seconds = missing / self.rate_bytes_per_sec;
        Duration::try_from_secs_f64(seconds).unwrap_or(Duration::MAX)
    }

    fn refill(&mut self, now: Duration) {
        // A clock that goes backwards must not mint tokens: clamp elapsed to 0.
        let elapsed = now.saturating_sub(self.last_refill);
        self.last_refill = now;
        self.tokens = (self.tokens + elapsed.as_secs_f64() * self.rate_bytes_per_sec)
            .min(self.burst_bytes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decimal_kilobits_convert_to_bytes() {
        // 8 kbit/s is exactly 1000 bytes per second.
        assert!((bytes_per_second(8) - 1000.0).abs() < f64::EPSILON);
    }

    #[test]
    fn first_packet_is_never_delayed() {
        let mut pacer = Pacer::new(25_000, 10, Duration::ZERO);
        assert_eq!(pacer.delay_for(1200, Duration::ZERO), Duration::ZERO);
    }

    #[test]
    fn draining_the_bucket_delays_by_the_missing_tokens() {
        // 8 kbit/s == 1000 B/s, burst 100 ms == 100 bytes.
        let mut pacer = Pacer::new(8, 100, Duration::ZERO);
        assert_eq!(pacer.delay_for(100, Duration::ZERO), Duration::ZERO);
        // Bucket empty: 100 more bytes need 100 / 1000 s = 100 ms.
        assert_eq!(
            pacer.delay_for(100, Duration::ZERO),
            Duration::from_millis(100)
        );
    }

    #[test]
    fn tokens_refill_at_the_target_rate_and_stop_at_the_burst() {
        let mut pacer = Pacer::new(8, 100, Duration::ZERO);
        let _ = pacer.delay_for(100, Duration::ZERO);
        assert!((pacer.tokens_at(Duration::from_millis(50)) - 50.0).abs() < 0.001);
        // Ten seconds later the bucket is still capped at the 100-byte burst.
        assert!((pacer.tokens_at(Duration::from_secs(10)) - 100.0).abs() < 0.001);
    }

    #[test]
    fn a_backwards_clock_does_not_mint_tokens() {
        let mut pacer = Pacer::new(8, 100, Duration::from_secs(10));
        let _ = pacer.delay_for(100, Duration::from_secs(10));
        assert!((pacer.tokens_at(Duration::from_secs(5))).abs() < 0.001);
    }
}
