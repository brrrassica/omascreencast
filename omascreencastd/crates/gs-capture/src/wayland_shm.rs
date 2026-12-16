//! `wlr-screencopy` shared-memory capture (M3-T3).
//!
//! This is the shippable 0.2.0 backend (D18): it binds `zwlr_screencopy_manager_v1`,
//! captures one named `wl_output`, and copies each frame into a `wl_shm` buffer.
//! The buffer is a `memfd`, read back into an owned `Vec<u8>` on the `ready`
//! event, so the pixel data never outlives the frame metadata. The consumer
//! hands the buffer back after encoding, so a steady stream reuses one
//! allocation instead of allocating a fresh frame every 16 ms.
//!
//! The backend is deliberately synchronous: [`Capture::next_frame`] round-trips
//! the Wayland queue until the compositor has copied the frame or failed it.
//! There is no queue and no worker thread, which is the §2.4 rule in its
//! simplest form.
//!
//! Nothing here is unsafe: `memfd_create` comes from `nix` and the Wayland
//! objects from `wayland-client`, so the workspace's `unsafe_code` forbid
//! lint holds.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::os::fd::AsFd;
use std::time::Duration;

use nix::sys::memfd::{MFdFlags, memfd_create};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_buffer, wl_output, wl_registry, wl_shm, wl_shm_pool};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle};
use wayland_protocols_wlr::screencopy::v1::client::zwlr_screencopy_frame_v1::{
    self, ZwlrScreencopyFrameV1,
};
use wayland_protocols_wlr::screencopy::v1::client::zwlr_screencopy_manager_v1::{
    self as manager, ZwlrScreencopyManagerV1,
};

use crate::{Capture, FrameFormat, FrameMeta};

/// Errors from the shared-memory capture backend.
#[derive(Debug, thiserror::Error)]
pub enum WaylandShmError {
    /// The Wayland connection could not be opened.
    #[error("Wayland connection: {0}")]
    Connect(#[from] wayland_client::ConnectError),
    /// A required global could not be bound.
    #[error("Wayland global: {0}")]
    Bind(#[from] wayland_client::globals::BindError),
    /// The registry could not be read.
    #[error("Wayland registry: {0}")]
    Global(#[from] wayland_client::globals::GlobalError),
    /// Dispatching events failed.
    #[error("Wayland dispatch: {0}")]
    Dispatch(#[from] wayland_client::DispatchError),
    /// Creating or reading the shared-memory buffer failed.
    #[error("shared-memory buffer: {0}")]
    Io(#[from] std::io::Error),
    /// The compositor does not offer a required interface.
    #[error("compositor does not offer {0}")]
    MissingGlobal(&'static str),
    /// No `wl_output` matched the requested name.
    #[error("no output named {0:?}")]
    NoOutput(String),
    /// The compositor refused the copy.
    #[error("capture failed: {0}")]
    Failed(String),
    /// Frames were requested before [`Capture::start`].
    #[error("capture has not been started")]
    NotStarted,
    /// The compositor produced no frame in time.
    #[error("capture produced no frame")]
    NoFrame,
    /// Reading the Wayland socket failed.
    #[error("Wayland read: {0}")]
    Read(String),
}

struct OutputEntry {
    name: Option<String>,
    proxy: wl_output::WlOutput,
}

struct CaptureBuffer {
    frame: Option<ZwlrScreencopyFrameV1>,
    pool: Option<wl_shm_pool::WlShmPool>,
    buffer: Option<wl_buffer::WlBuffer>,
    file: Option<File>,
    width: u32,
    height: u32,
    stride: u32,
    format: FrameFormat,
    data: Vec<u8>,
    captured_at: Duration,
    ready: bool,
    copied: bool,
    failed: Option<String>,
}

impl CaptureBuffer {
    fn new(frame: ZwlrScreencopyFrameV1) -> Self {
        Self {
            frame: Some(frame),
            pool: None,
            buffer: None,
            file: None,
            width: 0,
            height: 0,
            stride: 0,
            format: FrameFormat::Bgra,
            data: Vec::new(),
            captured_at: Duration::ZERO,
            ready: false,
            copied: false,
            failed: None,
        }
    }
}

struct State {
    shm: Option<wl_shm::WlShm>,
    manager: Option<ZwlrScreencopyManagerV1>,
    outputs: Vec<OutputEntry>,
    target_output: String,
    selected: Option<usize>,
    buffer: Option<CaptureBuffer>,
    /// A frame buffer returned by the consumer, reused for the next read so a
    /// steady stream does not allocate 8 MiB per frame.
    spare: Vec<u8>,
}

/// Shared-memory `wlr-screencopy` capture of one output.
pub struct WaylandShm {
    event_queue: EventQueue<State>,
    state: State,
    started: bool,
}

impl std::fmt::Debug for WaylandShm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WaylandShm")
            .field("target_output", &self.state.target_output)
            .field("selected", &self.state.selected)
            .field("started", &self.started)
            .finish()
    }
}

impl WaylandShm {
    /// Connect to the compositor and select the output named `output`.
    ///
    /// An empty name selects the first output, which is the right default for
    /// a single-monitor install.
    ///
    /// # Errors
    ///
    /// Returns [`WaylandShmError`] when the connection, a required global, or
    /// the named output is unavailable.
    pub fn connect(output: impl Into<String>) -> Result<Self, WaylandShmError> {
        let connection = Connection::connect_to_env()?;
        let (globals, mut event_queue) = registry_queue_init::<State>(&connection)?;
        let queue_handle = event_queue.handle();
        let mut state = State {
            shm: None,
            manager: None,
            outputs: Vec::new(),
            target_output: output.into(),
            selected: None,
            buffer: None,
            spare: Vec::new(),
        };
        state.shm = Some(globals.bind::<wl_shm::WlShm, _, _>(&queue_handle, 1..=1, ())?);
        state.manager =
            Some(globals.bind::<ZwlrScreencopyManagerV1, _, _>(&queue_handle, 1..=3, ())?);

        let output_globals: Vec<_> = globals
            .contents()
            .clone_list()
            .into_iter()
            .filter(|global| global.interface == "wl_output")
            .collect();
        let registry = globals.registry();
        for (index, global) in output_globals.iter().enumerate() {
            let proxy = registry.bind::<wl_output::WlOutput, _, _>(
                global.name,
                4.min(global.version),
                &queue_handle,
                index,
            );
            state.outputs.push(OutputEntry { name: None, proxy });
        }
        // The name event arrives asynchronously; one round-trip collects it.
        event_queue.roundtrip(&mut state)?;

        state.selected = if state.target_output.is_empty() {
            (!state.outputs.is_empty()).then_some(0)
        } else {
            state
                .outputs
                .iter()
                .position(|entry| entry.name.as_deref() == Some(state.target_output.as_str()))
        };
        if state.selected.is_none() {
            return Err(if state.outputs.is_empty() {
                WaylandShmError::MissingGlobal("wl_output")
            } else {
                WaylandShmError::NoOutput(state.target_output.clone())
            });
        }

        Ok(Self {
            event_queue,
            state,
            started: false,
        })
    }

    /// The name of the selected output, when the compositor reported one.
    #[must_use]
    pub fn selected_output(&self) -> Option<&str> {
        self.state
            .selected
            .and_then(|index| self.state.outputs.get(index))
            .and_then(|entry| entry.name.as_deref())
    }

    /// Dispatch events until `done` is true for the current frame, or 2 s pass.
    fn pump_until(&mut self, done: impl Fn(&CaptureBuffer) -> bool) -> Result<(), WaylandShmError> {
        use nix::poll::{PollFd, PollFlags, poll};
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            if self.state.buffer.as_ref().is_some_and(&done) {
                return Ok(());
            }
            if std::time::Instant::now() > deadline {
                return Err(WaylandShmError::NoFrame);
            }
            // Requests queued by a dispatch handler (the copy, the pool) are
            // still in the outgoing buffer until a flush; a read would then
            // wait for a reply the compositor was never sent.
            self.event_queue
                .flush()
                .map_err(|error| WaylandShmError::Read(error.to_string()))?;
            if let Some(guard) = self.event_queue.prepare_read() {
                let mut descriptors = [PollFd::new(guard.connection_fd(), PollFlags::POLLIN)];
                match poll(&mut descriptors, 50u16) {
                    Ok(0) => continue, // dropping the guard cancels the read
                    Ok(_) => {
                        guard
                            .read()
                            .map_err(|error| WaylandShmError::Read(error.to_string()))?;
                    }
                    Err(error) => {
                        return Err(WaylandShmError::Io(std::io::Error::from_raw_os_error(
                            error as i32,
                        )));
                    }
                }
            }
            self.event_queue.dispatch_pending(&mut self.state)?;
        }
    }

    fn destroy_current(&mut self) {
        if let Some(mut current) = self.state.buffer.take() {
            if let Some(buffer) = current.buffer.take() {
                buffer.destroy();
            }
            if let Some(pool) = current.pool.take() {
                pool.destroy();
            }
            if let Some(frame) = current.frame.take() {
                frame.destroy();
            }
        }
    }
}

impl Capture for WaylandShm {
    type Error = WaylandShmError;

    fn backend_name(&self) -> &'static str {
        "wlr-screencopy-shm"
    }

    fn start(&mut self) -> Result<(), Self::Error> {
        self.started = true;
        Ok(())
    }

    fn next_frame(&mut self) -> Result<Option<FrameMeta>, Self::Error> {
        if !self.started {
            return Err(WaylandShmError::NotStarted);
        }
        self.destroy_current();
        let output = self
            .state
            .selected
            .and_then(|index| self.state.outputs.get(index))
            .map(|entry| entry.proxy.clone())
            .ok_or_else(|| WaylandShmError::NoOutput(self.state.target_output.clone()))?;
        let manager = self
            .state
            .manager
            .as_ref()
            .ok_or(WaylandShmError::MissingGlobal("zwlr_screencopy_manager_v1"))?
            .clone();
        let queue_handle = self.event_queue.handle();
        let frame = manager.capture_output(0, &output, &queue_handle, ());
        self.state.buffer = Some(CaptureBuffer::new(frame));
        // Wait for the buffer description before asking for the copy: the
        // compositor sends `buffer`/`buffer_done` asynchronously, and the copy
        // request must be flushed after the buffer exists.
        self.pump_until(|current| current.buffer.is_some() || current.failed.is_some())?;
        if let Some(current) = self.state.buffer.as_mut()
            && let (Some(frame), Some(buffer)) = (current.frame.as_ref(), current.buffer.as_ref())
        {
            frame.copy(buffer);
            current.copied = true;
        }
        // The copy completes asynchronously, so wait on the socket rather than
        // spinning round-trips: a busy loop can outrun the compositor and
        // declare a healthy frame missing.
        self.pump_until(|current| current.ready || current.failed.is_some())?;

        let current = self.state.buffer.as_ref().ok_or(WaylandShmError::NoFrame)?;
        if let Some(failed) = &current.failed {
            return Err(WaylandShmError::Failed(failed.clone()));
        }
        if !current.ready {
            return Err(WaylandShmError::NoFrame);
        }
        Ok(Some(FrameMeta {
            captured_at: current.captured_at,
            width: current.width,
            height: current.height,
            stride: current.stride as usize,
            format: current.format,
        }))
    }

    fn frame_data(&self) -> &[u8] {
        self.state
            .buffer
            .as_ref()
            .map_or(&[], |buffer| buffer.data.as_slice())
    }

    fn take_frame_data(&mut self) -> Vec<u8> {
        self.state
            .buffer
            .as_mut()
            .map_or_else(Vec::new, |buffer| std::mem::take(&mut buffer.data))
    }

    fn recycle_frame_data(&mut self, buffer: Vec<u8>) {
        // Keep the largest returned buffer: it is sized for this output, and a
        // smaller stray (e.g. from a resized output) must not shrink it.
        if buffer.capacity() > self.state.spare.capacity() {
            self.state.spare = buffer;
        }
    }

    fn stop(&mut self) -> Result<(), Self::Error> {
        self.destroy_current();
        self.started = false;
        Ok(())
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        _state: &mut Self,
        _proxy: &wl_registry::WlRegistry,
        _event: wl_registry::Event,
        _data: &GlobalListContents,
        _connection: &Connection,
        _queue_handle: &QueueHandle<Self>,
    ) {
        // Globals are bound from the GlobalList after the initial round-trip.
    }
}

impl Dispatch<wl_shm::WlShm, ()> for State {
    fn event(
        _state: &mut Self,
        _proxy: &wl_shm::WlShm,
        _event: wl_shm::Event,
        _data: &(),
        _connection: &Connection,
        _queue_handle: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_shm_pool::WlShmPool, ()> for State {
    fn event(
        _state: &mut Self,
        _proxy: &wl_shm_pool::WlShmPool,
        _event: wl_shm_pool::Event,
        _data: &(),
        _connection: &Connection,
        _queue_handle: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_buffer::WlBuffer, ()> for State {
    fn event(
        _state: &mut Self,
        _proxy: &wl_buffer::WlBuffer,
        _event: wl_buffer::Event,
        _data: &(),
        _connection: &Connection,
        _queue_handle: &QueueHandle<Self>,
    ) {
        // Release is advisory: the buffer is one-shot and destroyed with the
        // next frame or on stop.
    }
}

impl Dispatch<wl_output::WlOutput, usize> for State {
    fn event(
        state: &mut Self,
        _proxy: &wl_output::WlOutput,
        event: wl_output::Event,
        index: &usize,
        _connection: &Connection,
        _queue_handle: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Name { name } = event {
            if let Some(entry) = state.outputs.get_mut(*index) {
                entry.name = Some(name);
            }
        }
    }
}

impl Dispatch<ZwlrScreencopyManagerV1, ()> for State {
    fn event(
        _state: &mut Self,
        _proxy: &ZwlrScreencopyManagerV1,
        _event: manager::Event,
        _data: &(),
        _connection: &Connection,
        _queue_handle: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwlrScreencopyFrameV1, ()> for State {
    fn event(
        state: &mut Self,
        _proxy: &ZwlrScreencopyFrameV1,
        event: zwlr_screencopy_frame_v1::Event,
        _data: &(),
        _connection: &Connection,
        queue_handle: &QueueHandle<Self>,
    ) {
        use zwlr_screencopy_frame_v1::Event;
        let State {
            shm,
            buffer: current,
            spare,
            ..
        } = state;
        let Some(current) = current.as_mut() else {
            return;
        };
        match event {
            Event::Buffer {
                format,
                width,
                height,
                stride,
            } => {
                let Some(shm) = shm.as_ref() else {
                    current.failed = Some(String::from("wl_shm is not bound"));
                    return;
                };
                let (client_format, frame_format) = match format {
                    wayland_client::WEnum::Value(wl_shm::Format::Argb8888) => {
                        (wl_shm::Format::Argb8888, FrameFormat::Bgra)
                    }
                    wayland_client::WEnum::Value(wl_shm::Format::Xrgb8888) => {
                        (wl_shm::Format::Xrgb8888, FrameFormat::Bgrx)
                    }
                    other => {
                        current.failed =
                            Some(format!("unsupported shared-memory format {other:?}"));
                        return;
                    }
                };
                let len = stride as usize * height as usize;
                let fd = match memfd_create(c"omascreencast-frame", MFdFlags::MFD_CLOEXEC) {
                    Ok(fd) => fd,
                    Err(error) => {
                        current.failed = Some(format!("memfd_create: {error}"));
                        return;
                    }
                };
                let file = File::from(fd);
                if let Err(error) = file.set_len(len as u64) {
                    current.failed = Some(format!("sizing the shared buffer: {error}"));
                    return;
                }
                let pool = shm.create_pool(file.as_fd(), len as i32, queue_handle, ());
                let buffer = pool.create_buffer(
                    0,
                    width as i32,
                    height as i32,
                    stride as i32,
                    client_format,
                    queue_handle,
                    (),
                );
                current.file = Some(file);
                current.pool = Some(pool);
                current.buffer = Some(buffer);
                current.width = width;
                current.height = height;
                current.stride = stride;
                current.format = frame_format;
            }
            Event::Ready {
                tv_sec_hi,
                tv_sec_lo,
                tv_nsec,
            } => {
                let seconds = (u64::from(tv_sec_hi) << 32) | u64::from(tv_sec_lo);
                current.captured_at = Duration::new(seconds, tv_nsec);
                if let Some(mut file) = current.file.take() {
                    let len = current.stride as usize * current.height as usize;
                    // Reuse the buffer the consumer handed back. `resize` only
                    // does work when the size changed, and `read_exact`
                    // overwrites every byte anyway.
                    let mut data = std::mem::take(spare);
                    data.resize(len, 0);
                    let read = file
                        .seek(SeekFrom::Start(0))
                        .and_then(|_| file.read_exact(&mut data));
                    if let Err(error) = read {
                        *spare = data;
                        current.failed = Some(format!("reading the shared buffer: {error}"));
                        return;
                    }
                    current.data = data;
                }
                current.ready = true;
            }
            Event::Failed => {
                current.failed = Some(String::from("the compositor failed the copy"));
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_format_maps_wayland_formats() {
        assert_eq!(FrameFormat::Bgra.bytes_per_pixel(), 4);
        assert_eq!(FrameFormat::Bgrx.bytes_per_pixel(), 4);
        assert_eq!(FrameFormat::Other(7).bytes_per_pixel(), 4);
    }

    #[test]
    fn connecting_to_a_missing_output_is_an_error() {
        if std::env::var_os("WAYLAND_DISPLAY").is_none() {
            return; // headless CI: nothing to connect to
        }
        match WaylandShm::connect("definitely-not-an-output") {
            Err(WaylandShmError::NoOutput(name)) => {
                assert_eq!(name, "definitely-not-an-output");
            }
            Err(WaylandShmError::MissingGlobal(_)) | Err(WaylandShmError::Connect(_)) => {}
            other => panic!("unexpected result: {other:?}"),
        }
    }

    #[test]
    fn capturing_a_frame_from_the_live_compositor() {
        // Live capture is opt-in: it needs an awake output, and a sleeping
        // laptop (DPMS off) legitimately produces no frames.
        if std::env::var_os("OMASCREENCAST_LIVE_TEST").is_none() {
            return;
        }
        let Ok(mut capture) = WaylandShm::connect("") else {
            return; // no compositor in this environment
        };
        capture.start().unwrap();
        let frame = capture.next_frame().unwrap().expect("a frame");
        assert!(frame.width > 0 && frame.height > 0);
        assert_eq!(
            capture.frame_data().len(),
            frame.stride * frame.height as usize
        );
        let second = capture.next_frame().unwrap().expect("a second frame");
        assert_eq!(second.width, frame.width);
        capture.stop().unwrap();
    }
}
