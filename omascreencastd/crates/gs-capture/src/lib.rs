//! Capture backends behind one trait.
//!
//! The trait is the backend boundary (M3-T1): a backend stamps frames at
//! capture, never queues, and exposes the latest frame's bytes for the encoder
//! to consume. The `wlr-screencopy` shared-memory backend is M3-T3 and is
//! shippable in 0.2.0 (D18); the dmabuf backend (M3-T2) only pays off with the
//! in-process encoder that D4 defers, so it is not required for 0.2.0.
//!
//! The contract encodes the non-negotiable pipeline rule from
//! `plans/towards-0.2.0.md` §2.4: frames are **stamped at capture** and
//! **dropped at capture**, never queued.

#![deny(missing_docs)]

pub mod test_pattern;
pub mod wayland_dmabuf;
pub mod wayland_shm;

pub use test_pattern::{TestPattern, TestPatternError};
pub use wayland_dmabuf::{DmabufFrame, WaylandDmabuf, WaylandDmabufError};
pub use wayland_shm::{WaylandShm, WaylandShmError};

use std::time::Duration;

/// Pixel layout of a captured frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameFormat {
    /// 32-bit BGRA (Wayland `argb8888` on little-endian).
    Bgra,
    /// 32-bit BGRX (Wayland `xrgb8888` on little-endian).
    Bgrx,
    /// A format this build does not know, kept as the compositor's code.
    Other(u32),
}

impl FrameFormat {
    /// Bytes per pixel; every accepted format is 32-bit.
    #[must_use]
    pub fn bytes_per_pixel(self) -> usize {
        4
    }
}

/// A captured frame's metadata; the pixel payload is the backend's latest
/// buffer, read with [`Capture::frame_data`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameMeta {
    /// Monotonic capture timestamp. Never a send timestamp.
    pub captured_at: Duration,
    /// Frame width in pixels.
    pub width: u32,
    /// Frame height in pixels.
    pub height: u32,
    /// Bytes per row, including padding.
    pub stride: usize,
    /// Pixel layout.
    pub format: FrameFormat,
}

/// A capture backend.
///
/// Implementations must not buffer: if the consumer is slow, the frame is
/// dropped and the drop is counted, because a growing queue converts latency
/// into memory.
pub trait Capture: Send {
    /// The backend's error type.
    type Error: std::error::Error + Send + Sync + 'static;

    /// Which path this backend ended up using, for logging (D18: the shm path
    /// must be reported as a first-class choice, not a fallback).
    fn backend_name(&self) -> &'static str;

    /// Begin capturing.
    ///
    /// # Errors
    ///
    /// Returns a backend-specific failure when the compositor refuses the
    /// capture request.
    fn start(&mut self) -> Result<(), Self::Error>;

    /// Wait for the next frame, returning `None` when the capture ended.
    ///
    /// # Errors
    ///
    /// Returns a backend-specific failure when the capture stream breaks.
    fn next_frame(&mut self) -> Result<Option<FrameMeta>, Self::Error>;

    /// The pixel bytes of the most recent frame.
    ///
    /// Valid until the next [`Capture::next_frame`] call.
    fn frame_data(&self) -> &[u8];

    /// Take ownership of the most recent frame's pixels.
    ///
    /// This is the allocation-free form of `frame_data().to_vec()`: a backend
    /// that owns a read buffer hands it over instead of copying it, so the
    /// pipeline can move a frame between threads without a full-frame memcpy.
    /// The buffer is empty until the next [`Capture::next_frame`] call, and the
    /// caller is expected to give it back with
    /// [`Capture::recycle_frame_data`] once it has been consumed.
    ///
    /// The default implementation copies, which is correct for backends that
    /// render into a reusable internal buffer.
    fn take_frame_data(&mut self) -> Vec<u8> {
        self.frame_data().to_vec()
    }

    /// Return a buffer obtained from [`Capture::take_frame_data`] for reuse.
    ///
    /// The next captured frame reads into `buffer` when it is large enough, so
    /// a steady stream allocates once instead of once per frame. Backends that
    /// do not read into a caller-owned buffer may ignore it; the default does.
    fn recycle_frame_data(&mut self, _buffer: Vec<u8>) {}

    /// Stop capturing and release compositor resources.
    ///
    /// # Errors
    ///
    /// Returns a backend-specific failure when releasing resources fails; the
    /// caller still treats the capture as stopped.
    fn stop(&mut self) -> Result<(), Self::Error>;
}
