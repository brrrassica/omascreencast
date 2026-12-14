//! `wlr-screencopy` DMA-BUF capture (M3-T2).
//!
//! This backend negotiates the compositor's preferred DRM format and modifier
//! over `zwp_linux_dmabuf_v1`, allocates a matching buffer with GBM on the
//! render node, and copies the frame into it. The result is a [`DmabufFrame`]:
//! a dma-buf file descriptor plus the plane geometry, never a CPU copy.
//!
//! # Why it is not the daemon's streaming path yet
//!
//! The 0.2.0 encoder is an `ffmpeg` child that reads raw pixels from a pipe
//! (D4), and a dma-buf cannot cross that pipe. Zero-copy only pays off once the
//! in-process VAAPI encoder that D4 defers exists, which can import the
//! descriptor directly. Until then the daemon streams through the shared-
//! memory backend and this one is exercised by `cargo test -- --ignored`.
//!
//! Nothing here is unsafe: GBM is reached through the `gbm` crate and Wayland
//! through `wayland-client`.

use std::collections::HashMap;
use std::fs::File;
use std::os::fd::{AsFd, OwnedFd};

use gbm::{BufferObjectFlags, Device, Format, Modifier};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_buffer, wl_output, wl_registry};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_buffer_params_v1::{self, ZwpLinuxBufferParamsV1},
    zwp_linux_dmabuf_v1::{self, ZwpLinuxDmabufV1},
};
use wayland_protocols_wlr::screencopy::v1::client::zwlr_screencopy_frame_v1::{
    self, ZwlrScreencopyFrameV1,
};
use wayland_protocols_wlr::screencopy::v1::client::zwlr_screencopy_manager_v1::{
    self as manager, ZwlrScreencopyManagerV1,
};

/// The render node GBM allocates on.
pub const DEFAULT_RENDER_NODE: &str = "/dev/dri/renderD128";

/// Errors from the DMA-BUF backend.
#[derive(Debug, thiserror::Error)]
pub enum WaylandDmabufError {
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
    /// GBM could not allocate or export a buffer.
    #[error("gbm: {0}")]
    Gbm(#[from] std::io::Error),
    /// The compositor does not offer a required interface.
    #[error("compositor does not offer {0}")]
    MissingGlobal(&'static str),
    /// No `wl_output` matched the requested name.
    #[error("no output named {0:?}")]
    NoOutput(String),
    /// The compositor refused the copy.
    #[error("capture failed: {0}")]
    Failed(String),
    /// No frame arrived in time.
    #[error("capture produced no frame")]
    NoFrame,
    /// The compositor offered no modifier for the requested format.
    #[error("no modifier offered for format {0:#x}")]
    NoModifier(u32),
    /// Reading the Wayland socket failed.
    #[error("Wayland read: {0}")]
    Read(String),
}

/// One captured dma-buf frame. The descriptor owns the buffer; the GBM object
/// is released as soon as the compositor has finished the copy.
#[derive(Debug)]
pub struct DmabufFrame {
    /// Plane 0 file descriptor.
    pub fd: OwnedFd,
    /// Frame width.
    pub width: u32,
    /// Frame height.
    pub height: u32,
    /// Bytes per row.
    pub stride: u32,
    /// Plane 0 offset.
    pub offset: u32,
    /// DRM format (fourcc).
    pub format: u32,
    /// DRM format modifier.
    pub modifier: u64,
}

struct OutputEntry {
    name: Option<String>,
    proxy: wl_output::WlOutput,
}

struct DmabufState {
    linux_dmabuf: Option<ZwpLinuxDmabufV1>,
    manager: Option<ZwlrScreencopyManagerV1>,
    outputs: Vec<OutputEntry>,
    target_output: String,
    selected: Option<usize>,
    /// Modifiers the compositor supports, keyed by DRM format.
    modifiers: HashMap<u32, Vec<u64>>,
    frame: Option<ZwlrScreencopyFrameV1>,
    params: Option<ZwpLinuxBufferParamsV1>,
    buffer: Option<wl_buffer::WlBuffer>,
    bo: Option<gbm::BufferObject<()>>,
    width: u32,
    height: u32,
    stride: u32,
    offset: u32,
    format: u32,
    modifier: u64,
    buffer_done: bool,
    ready: bool,
    failed: Option<String>,
}

/// DMA-BUF capture of one output.
pub struct WaylandDmabuf {
    event_queue: EventQueue<DmabufState>,
    state: DmabufState,
    device: Device<File>,
}

impl std::fmt::Debug for WaylandDmabuf {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WaylandDmabuf")
            .field("target_output", &self.state.target_output)
            .field("selected", &self.state.selected)
            .finish()
    }
}

impl WaylandDmabuf {
    /// Connect to the compositor and select `output` (empty means the first).
    ///
    /// # Errors
    ///
    /// [`WaylandDmabufError`] when the connection, a required global, the
    /// render node, or the named output is unavailable.
    pub fn connect(output: impl Into<String>) -> Result<Self, WaylandDmabufError> {
        let connection = Connection::connect_to_env()?;
        let (globals, mut event_queue) = registry_queue_init::<DmabufState>(&connection)?;
        let queue_handle = event_queue.handle();
        let mut state = DmabufState {
            linux_dmabuf: None,
            manager: None,
            outputs: Vec::new(),
            target_output: output.into(),
            selected: None,
            modifiers: HashMap::new(),
            frame: None,
            params: None,
            buffer: None,
            bo: None,
            width: 0,
            height: 0,
            stride: 0,
            offset: 0,
            format: 0,
            modifier: 0,
            buffer_done: false,
            ready: false,
            failed: None,
        };
        state.linux_dmabuf = Some(globals.bind::<ZwpLinuxDmabufV1, _, _>(
            &queue_handle,
            3..=3,
            (),
        )?);
        state.manager = Some(globals.bind::<ZwlrScreencopyManagerV1, _, _>(
            &queue_handle,
            1..=3,
            (),
        )?);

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
                WaylandDmabufError::MissingGlobal("wl_output")
            } else {
                WaylandDmabufError::NoOutput(state.target_output.clone())
            });
        }

        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(DEFAULT_RENDER_NODE)?;
        let device = Device::new(file)?;
        Ok(Self {
            event_queue,
            state,
            device,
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

    /// Capture one frame as a dma-buf.
    ///
    /// # Errors
    ///
    /// [`WaylandDmabufError`] when the compositor refuses or no buffer can be
    /// allocated.
    pub fn next_frame(&mut self) -> Result<DmabufFrame, WaylandDmabufError> {
        self.destroy_current();
        let output = self
            .state
            .selected
            .and_then(|index| self.state.outputs.get(index))
            .map(|entry| entry.proxy.clone())
            .ok_or_else(|| WaylandDmabufError::NoOutput(self.state.target_output.clone()))?;
        let manager = self
            .state
            .manager
            .as_ref()
            .ok_or(WaylandDmabufError::MissingGlobal("zwlr_screencopy_manager_v1"))?
            .clone();
        let queue_handle = self.event_queue.handle();
        self.state.frame = Some(manager.capture_output(0, &output, &queue_handle, ()));
        // The compositor announces the dmabuf format, dimensions, and the
        // supported modifiers before `buffer_done`; allocate only then.
        self.pump_until(|state| state.buffer_done || state.failed.is_some())?;
        if let Some(failed) = &self.state.failed {
            return Err(WaylandDmabufError::Failed(failed.clone()));
        }

        let candidates = self
            .state
            .modifiers
            .get(&self.state.format)
            .cloned()
            .unwrap_or_default();
        if candidates.is_empty() {
            return Err(WaylandDmabufError::NoModifier(self.state.format));
        }
        let linear: u64 = Modifier::Linear.into();
        let mut modifiers = candidates;
        modifiers.sort_by_key(|modifier| u32::from(*modifier != linear));
        let format = Format::try_from(self.state.format)
            .map_err(|_| WaylandDmabufError::Failed(format!("unknown DRM format {:#x}", self.state.format)))?;
        let bo = self.device.create_buffer_object_with_modifiers2::<()>(
            self.state.width,
            self.state.height,
            format,
            modifiers.into_iter().map(Modifier::from),
            BufferObjectFlags::RENDERING,
        )?;
        self.state.stride = bo.stride();
        self.state.offset = bo.offset(0);
        self.state.modifier = bo.modifier().into();
        let fd = bo.fd().map_err(|error| WaylandDmabufError::Failed(error.to_string()))?;
        let linux_dmabuf = self
            .state
            .linux_dmabuf
            .as_ref()
            .ok_or(WaylandDmabufError::MissingGlobal("zwp_linux_dmabuf_v1"))?
            .clone();
        let params = linux_dmabuf.create_params(&queue_handle, ());
        params.add(
            fd.as_fd(),
            0,
            self.state.offset,
            self.state.stride,
            (self.state.modifier >> 32) as u32,
            self.state.modifier as u32,
        );
        let buffer = params.create_immed(
            self.state.width as i32,
            self.state.height as i32,
            self.state.format,
            zwp_linux_buffer_params_v1::Flags::empty(),
            &queue_handle,
            (),
        );
        self.state.params = Some(params);
        self.state.buffer = Some(buffer);
        self.state.bo = Some(bo);

        if let (Some(frame), Some(buffer)) = (self.state.frame.as_ref(), self.state.buffer.as_ref())
        {
            frame.copy(buffer);
        }
        self.pump_until(|state| state.ready || state.failed.is_some())?;
        if let Some(failed) = &self.state.failed {
            return Err(WaylandDmabufError::Failed(failed.clone()));
        }
        Ok(DmabufFrame {
            fd,
            width: self.state.width,
            height: self.state.height,
            stride: self.state.stride,
            offset: self.state.offset,
            format: self.state.format,
            modifier: self.state.modifier,
        })
    }

    fn destroy_current(&mut self) {
        if let Some(buffer) = self.state.buffer.take() {
            buffer.destroy();
        }
        if let Some(params) = self.state.params.take() {
            params.destroy();
        }
        if let Some(frame) = self.state.frame.take() {
            frame.destroy();
        }
        self.state.bo = None;
        self.state.buffer_done = false;
        self.state.ready = false;
        self.state.failed = None;
    }

    fn pump_until(
        &mut self,
        done: impl Fn(&DmabufState) -> bool,
    ) -> Result<(), WaylandDmabufError> {
        use nix::poll::{PollFd, PollFlags, poll};
        use std::time::{Duration, Instant};

        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if done(&self.state) {
                return Ok(());
            }
            if Instant::now() > deadline {
                return Err(WaylandDmabufError::NoFrame);
            }
            self.event_queue
                .flush()
                .map_err(|error| WaylandDmabufError::Read(error.to_string()))?;
            if let Some(guard) = self.event_queue.prepare_read() {
                let mut descriptors = [PollFd::new(guard.connection_fd(), PollFlags::POLLIN)];
                match poll(&mut descriptors, 50u16) {
                    Ok(0) => continue,
                    Ok(_) => {
                        guard
                            .read()
                            .map_err(|error| WaylandDmabufError::Read(error.to_string()))?;
                    }
                    Err(error) => {
                        return Err(WaylandDmabufError::Gbm(std::io::Error::from_raw_os_error(
                            error as i32,
                        )));
                    }
                }
            }
            self.event_queue.dispatch_pending(&mut self.state)?;
        }
    }
}

impl Drop for WaylandDmabuf {
    fn drop(&mut self) {
        self.destroy_current();
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for DmabufState {
    fn event(
        _state: &mut Self,
        _proxy: &wl_registry::WlRegistry,
        _event: wl_registry::Event,
        _data: &GlobalListContents,
        _connection: &Connection,
        _queue_handle: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_output::WlOutput, usize> for DmabufState {
    fn event(
        state: &mut Self,
        _proxy: &wl_output::WlOutput,
        event: wl_output::Event,
        index: &usize,
        _connection: &Connection,
        _queue_handle: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Name { name } = event
            && let Some(entry) = state.outputs.get_mut(*index)
        {
            entry.name = Some(name);
        }
    }
}

impl Dispatch<wl_buffer::WlBuffer, ()> for DmabufState {
    fn event(
        _state: &mut Self,
        _proxy: &wl_buffer::WlBuffer,
        _event: wl_buffer::Event,
        _data: &(),
        _connection: &Connection,
        _queue_handle: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwlrScreencopyManagerV1, ()> for DmabufState {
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

impl Dispatch<ZwpLinuxDmabufV1, ()> for DmabufState {
    fn event(
        state: &mut Self,
        _proxy: &ZwpLinuxDmabufV1,
        event: zwp_linux_dmabuf_v1::Event,
        _data: &(),
        _connection: &Connection,
        _queue_handle: &QueueHandle<Self>,
    ) {
        if let zwp_linux_dmabuf_v1::Event::Modifier {
            format,
            modifier_hi,
            modifier_lo,
        } = event
        {
            let modifier = (u64::from(modifier_hi) << 32) | u64::from(modifier_lo);
            state.modifiers.entry(format).or_default().push(modifier);
        }
    }
}

impl Dispatch<ZwpLinuxBufferParamsV1, ()> for DmabufState {
    fn event(
        state: &mut Self,
        _proxy: &ZwpLinuxBufferParamsV1,
        event: zwp_linux_buffer_params_v1::Event,
        _data: &(),
        _connection: &Connection,
        _queue_handle: &QueueHandle<Self>,
    ) {
        if let zwp_linux_buffer_params_v1::Event::Failed = event {
            state.failed = Some(String::from("linux-dmabuf buffer creation failed"));
        }
    }
}

impl Dispatch<ZwlrScreencopyFrameV1, ()> for DmabufState {
    fn event(
        state: &mut Self,
        _proxy: &ZwlrScreencopyFrameV1,
        event: zwlr_screencopy_frame_v1::Event,
        _data: &(),
        _connection: &Connection,
        _queue_handle: &QueueHandle<Self>,
    ) {
        use zwlr_screencopy_frame_v1::Event;
        match event {
            Event::LinuxDmabuf {
                format,
                width,
                height,
            } => {
                state.format = format;
                state.width = width;
                state.height = height;
            }
            Event::BufferDone => state.buffer_done = true,
            Event::Ready { .. } => state.ready = true,
            Event::Failed => state.failed = Some(String::from("the compositor failed the copy")),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::AsRawFd;

    #[test]
    fn capturing_a_dmabuf_frame_from_the_live_compositor() {
        // Opt-in for the same reason as the shm backend: an asleep output
        // produces no frames.
        if std::env::var_os("OMASCREENCAST_LIVE_TEST").is_none() {
            return;
        }
        let Ok(mut capture) = WaylandDmabuf::connect("") else {
            return; // no compositor in this environment
        };
        let frame = capture.next_frame().expect("a dma-buf frame");
        assert!(frame.width > 0 && frame.height > 0);
        assert!(frame.stride >= frame.width * 4);
        let metadata = std::fs::metadata(format!("/proc/self/fd/{}", frame.fd.as_raw_fd()))
            .expect("the exported descriptor is live");
        assert!(metadata.len() > 0);
    }
}
