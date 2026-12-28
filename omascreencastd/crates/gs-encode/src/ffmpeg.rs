//! The `ffmpeg` child encoder (M3-T4, tuned in M3-T5).
//!
//! 0.2.0 ships an `ffmpeg` child rather than in-process FFmpeg (D4). Frames go
//! in on stdin as raw BGRA, VAAPI encodes H.264, and Annex-B comes back on
//! stdout. The child is deliberately a boundary type: the session manager owns
//! its lifetime and turns a dead child into a session error rather than a
//! silent stall.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::AsFd;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::annexb::{AccessUnitAssembler, AnnexBSplitter};
use crate::{EncodeError, Encoder, EncoderConfig};

/// How long [`Encoder::stop`] waits for the child to exit on its own before
/// killing it.
///
/// `stop` runs while the caller's locks are held — the RTSP connection mutex
/// on the daemon path, which every request of the stream plane waits on — so a
/// child that ignores a closed stdin must not be able to freeze the whole
/// plane. Two seconds is far longer than a healthy `ffmpeg` needs to flush and
/// exit, and far shorter than a client's patience.
const ENCODER_EXIT_GRACE: Duration = Duration::from_secs(2);

/// How often [`Encoder::stop`] checks whether the child exited during the
/// grace window.
const ENCODER_EXIT_POLL: Duration = Duration::from_millis(10);

/// The `ffmpeg` child encoder.
///
/// Output is drained by a reader thread. Reading `stdout` in the same thread
/// that writes `stdin` deadlocks once an access unit is larger than the pipe
/// buffer: `ffmpeg` blocks writing its output while the writer blocks feeding
/// the next frame, and neither side can progress.
#[derive(Debug, Default)]
pub struct FfmpegChild {
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    access_units: Option<Receiver<Result<Vec<u8>, std::io::Error>>>,
    reader: Option<JoinHandle<()>>,
    config: Option<EncoderConfig>,
}

/// Read Annex-B access units from `stdout` until EOF, forwarding them.
fn read_access_units(
    stdout: ChildStdout,
    sender: &Sender<Result<Vec<u8>, std::io::Error>>,
    codec: crate::Codec,
) {
    let mut stdout = BufReader::new(stdout);
    let mut splitter = AnnexBSplitter::new();
    let mut assembler = AccessUnitAssembler::new(codec);
    loop {
        while let Some(nal) = splitter.next_nal() {
            if let Some(access_unit) = assembler.push(&nal)
                && sender.send(Ok(access_unit)).is_err()
            {
                return;
            }
        }
        let mut chunk = [0u8; 64 * 1024];
        match stdout.read(&mut chunk) {
            Ok(0) => {
                if let Some(tail) = splitter.flush()
                    && let Some(access_unit) = assembler.push(&tail)
                {
                    let _ = sender.send(Ok(access_unit));
                }
                if let Some(access_unit) = assembler.flush() {
                    let _ = sender.send(Ok(access_unit));
                }
                return;
            }
            Ok(read) => splitter.push(&chunk[..read]),
            Err(error) => {
                let _ = sender.send(Err(error));
                return;
            }
        }
    }
}

impl FfmpegChild {
    /// Create an encoder that spawns `ffmpeg` on [`Encoder::start`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Close the input pipe, asking `ffmpeg` to flush and exit.
    ///
    /// Reads after this return the remaining access units and then `None`, so a
    /// consumer can drain without blocking forever on a child that buffers
    /// until end of input.
    pub fn close_input(&mut self) {
        drop(self.stdin.take());
    }

    /// The running child's process id, used by the session to lower the video
    /// encoder's scheduling priority relative to audio.
    #[must_use]
    pub fn pid(&self) -> Option<u32> {
        self.child.as_ref().map(std::process::Child::id)
    }

    /// The argument vector used to spawn `ffmpeg`, exposed for tests and for
    /// the doctor that reports what will run.
    #[must_use]
    pub fn command_args(config: &EncoderConfig) -> Vec<String> {
        let bitrate = config.bitrate_kbps;
        let buffer = bitrate.saturating_mul(config.preset.buffer_multiplier());
        let gop = config
            .gop_frames
            .saturating_mul(config.preset.gop_multiplier());
        let mut args = vec![
            "-hide_banner".into(),
            "-loglevel".into(),
            "error".into(),
            "-nostdin".into(),
            // Input: raw frames from the capture backend on stdin.
            "-f".into(),
            "rawvideo".into(),
            "-pixel_format".into(),
            config.pixel_format.ffmpeg_name().into(),
            "-video_size".into(),
            format!("{}x{}", config.width, config.height),
            "-framerate".into(),
            config.fps.to_string(),
            "-i".into(),
            "pipe:0".into(),
            // Upload to the GPU and encode with VAAPI.
            "-vaapi_device".into(),
            config.vaapi_device.display().to_string(),
            "-vf".into(),
            // Convert BGRA to NV12 in the GPU's video processor (VPP) rather
            // than in swscale. The CPU conversion costs ~5x the user time at
            // 4K and saturates the machine while streaming; VPP does the same
            // colour conversion on the GPU. Explicit bt709/limited matches
            // what swscale produced for HD content, so the SPS VUI is right.
            "hwupload,scale_vaapi=format=nv12:out_color_matrix=bt709:out_range=tv".into(),
            "-c:v".into(),
            config.codec.encoder().into(),
            "-profile:v".into(),
            config.codec.profile().into(),
            "-rc_mode".into(),
            config.preset.rc_mode().into(),
            "-b:v".into(),
            format!("{bitrate}k"),
            "-maxrate".into(),
            format!("{bitrate}k"),
            "-bufsize".into(),
            format!("{buffer}k"),
            "-g".into(),
            gop.to_string(),
            // One slice per frame: the access-unit assembler groups NALs by
            // assuming every VCL NAL starts a new picture, so multiple slices
            // would each hit the wire as a separate frame with a shared RTP
            // timestamp, and the client would drop them all (black screen).
            // Revisit together with slice-aware AU grouping.
            "-bf".into(),
            "0".into(),
            // VAAPI queues `async_depth` frames inside the encoder before it
            // emits them. The default of 2 adds a whole frame of latency at
            // 30 fps; one is the flattest pipeline that still works.
            "-async_depth".into(),
            "1".into(),
            // Keep CBR from spending a full VBV on a static keyframe; see
            // QualityPreset::min_qp.
            "-qmin".into(),
            config.preset.min_qp().to_string(),
        ];
        // Cheap HEVC decoders hang when the encoder emits a deep reference
        // picture queue (the Amlogic S905Z errata). One reference is all a
        // low-latency stream needs; H.264 VAAPI does not take this option.
        if config.codec == crate::Codec::Hevc {
            args.push("-refs".into());
            args.push("1".into());
        }
        args.extend([
            "-flags".into(),
            "+low_delay".into(),
            "-f".into(),
            config.codec.muxer().into(),
            "pipe:1".into(),
        ]);
        args
    }
}

impl Encoder for FfmpegChild {
    fn start(&mut self, config: &EncoderConfig) -> Result<(), EncodeError> {
        if self.child.is_some() {
            return Err(EncodeError::AlreadyStarted);
        }
        let mut child = Command::new("ffmpeg")
            .args(Self::command_args(config))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(EncodeError::Io)?;
        self.stdin = child.stdin.take();
        let stdout = child.stdout.take();
        self.child = Some(child);
        self.config = Some(config.clone());
        // A frame is 3.1 MiB of NV12 at 1080p, so the default 64 KiB pipe turns
        // one `write_all` into 48 write() syscalls and just as many reader
        // wakeups. Growing it to the unprivileged maximum (1 MiB) cuts that to
        // three writes per frame and shortens the blocking stall on the encode
        // thread. Failure is harmless: the kernel default still works.
        if let Some(stdin) = self.stdin.as_ref() {
            const PIPE_BYTES: i32 = 1024 * 1024;
            let _ = nix::fcntl::fcntl(
                stdin.as_fd(),
                nix::fcntl::FcntlArg::F_SETPIPE_SZ(PIPE_BYTES),
            );
        }
        if let Some(stdout) = stdout {
            let (sender, receiver) = channel();
            let codec = config.codec;
            self.reader = Some(
                thread::Builder::new()
                    .name(String::from("osc-encode-read"))
                    .spawn(move || read_access_units(stdout, &sender, codec))
                    .map_err(EncodeError::Io)?,
            );
            self.access_units = Some(receiver);
        }
        Ok(())
    }

    fn write_frame(&mut self, frame: &[u8]) -> Result<(), EncodeError> {
        let config = self.config.as_ref().ok_or(EncodeError::NotStarted)?;
        let expected = config.frame_bytes();
        if frame.len() != expected {
            return Err(EncodeError::FrameSize {
                expected,
                actual: frame.len(),
            });
        }
        let stdin = self.stdin.as_mut().ok_or(EncodeError::NotStarted)?;
        stdin.write_all(frame).map_err(EncodeError::Io)
    }

    fn next_access_unit(&mut self) -> Result<Option<Vec<u8>>, EncodeError> {
        let receiver = self.access_units.as_ref().ok_or(EncodeError::NotStarted)?;
        match receiver.recv() {
            Ok(Ok(access_unit)) => Ok(Some(access_unit)),
            Ok(Err(error)) => Err(EncodeError::Io(error)),
            // The reader thread ended: end of stream.
            Err(_) => Ok(None),
        }
    }

    fn request_keyframe(&mut self) -> Result<(), EncodeError> {
        Err(EncodeError::Unsupported(
            "forcing an IDR on the ffmpeg child; M3-T9 needs the in-process encoder",
        ))
    }

    fn stop(&mut self) -> Result<(), EncodeError> {
        // Closing the input asks `ffmpeg` to flush and exit on its own. The
        // wait is bounded: if the grace expires the child is killed and
        // waited for, exactly as `Drop` does, so a wedged encoder cannot
        // deadlock the thread that calls this.
        drop(self.stdin.take());
        let status = match self.child.take() {
            Some(mut child) => {
                let deadline = Instant::now() + ENCODER_EXIT_GRACE;
                let mut exited = None;
                while exited.is_none() && Instant::now() < deadline {
                    match child.try_wait() {
                        Ok(Some(status)) => exited = Some(status),
                        Ok(None) => thread::sleep(ENCODER_EXIT_POLL),
                        Err(error) => {
                            // The wait itself failed; make sure the child
                            // cannot outlive the encoder before reporting it.
                            let _ = child.kill();
                            let _ = child.wait();
                            self.join_reader();
                            self.config = None;
                            return Err(EncodeError::Io(error));
                        }
                    }
                }
                match exited {
                    Some(status) => Some(status),
                    None => {
                        let _ = child.kill();
                        Some(child.wait().map_err(EncodeError::Io)?)
                    }
                }
            }
            None => None,
        };
        self.join_reader();
        self.config = None;
        match status {
            Some(status) if !status.success() => Err(EncodeError::ChildFailed(status)),
            _ => Ok(()),
        }
    }
}

impl FfmpegChild {
    /// Take one completed access unit if the encoder has produced one.
    ///
    /// Returns `None` when the encoder is still working on the frames already
    /// written. The output reader drains `ffmpeg` continuously, so the caller
    /// can keep writing frames and check back instead of blocking on the
    /// first access unit (the encoder holds a frame or two before emitting).
    ///
    /// # Errors
    ///
    /// [`EncodeError::NotStarted`] before [`Encoder::start`], and
    /// [`EncodeError::Io`] when reading `ffmpeg`'s output failed.
    pub fn try_next_access_unit(&mut self) -> Result<Option<Vec<u8>>, EncodeError> {
        let receiver = self.access_units.as_ref().ok_or(EncodeError::NotStarted)?;
        match receiver.try_recv() {
            Ok(Ok(access_unit)) => Ok(Some(access_unit)),
            Ok(Err(error)) => Err(EncodeError::Io(error)),
            Err(std::sync::mpsc::TryRecvError::Empty) => Ok(None),
            // The reader is gone: the stream is over.
            Err(std::sync::mpsc::TryRecvError::Disconnected) => Ok(None),
        }
    }

    /// Take one completed access unit, waiting at most `timeout`.
    ///
    /// The end-of-input drain uses this instead of the blocking
    /// [`Encoder::next_access_unit`]: a wedged-but-alive child (a VAAPI
    /// driver stall) never reaches stdout EOF, and an unbounded wait there
    /// would deadlock every teardown path that joins the encode thread. End
    /// of stream is not a timeout: the reader signals it by dropping its
    /// sender, which surfaces here as `Ok(None)` once the queue is drained.
    ///
    /// # Errors
    ///
    /// [`EncodeError::NotStarted`] before [`Encoder::start`], and
    /// [`EncodeError::Io`] when reading `ffmpeg`'s output failed or no
    /// access unit arrived within `timeout`.
    pub fn next_access_unit_timeout(
        &mut self,
        timeout: Duration,
    ) -> Result<Option<Vec<u8>>, EncodeError> {
        let receiver = self.access_units.as_ref().ok_or(EncodeError::NotStarted)?;
        match receiver.recv_timeout(timeout) {
            Ok(Ok(access_unit)) => Ok(Some(access_unit)),
            Ok(Err(error)) => Err(EncodeError::Io(error)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                Err(EncodeError::Io(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "no access unit arrived within the drain timeout",
                )))
            }
            // The reader is gone: the stream is over.
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Ok(None),
        }
    }

    /// Join the output reader, if the encoder started one.
    fn join_reader(&mut self) {
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
        self.access_units = None;
    }
}

impl Drop for FfmpegChild {
    fn drop(&mut self) {
        drop(self.stdin.take());
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.join_reader();
    }
}

/// A minimal blocking reader helper for tests and future audio paths.
///
/// Kept explicit rather than hidden in `BufRead::read_until`, which would need
/// a delimiter that Annex-B does not have.
pub fn read_exact_or_eof(reader: &mut impl BufRead, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        let read = reader.read(&mut buf[filled..])?;
        if read == 0 {
            break;
        }
        filled += read;
    }
    Ok(filled)
}

/// The VAAPI render node the encoder defaults to.
#[must_use]
pub fn default_vaapi_device() -> PathBuf {
    PathBuf::from("/dev/dri/renderD128")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PixelFormat;

    fn config() -> EncoderConfig {
        EncoderConfig {
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate_kbps: 25_000,
            gop_frames: 60,
            vaapi_device: default_vaapi_device(),
            pixel_format: PixelFormat::Bgra,
            codec: crate::Codec::H264,
            preset: crate::QualityPreset::LowLatency,
        }
    }

    #[test]
    fn args_pin_the_low_latency_vaapi_profile() {
        let args = FfmpegChild::command_args(&config());
        let joined = args.join(" ");
        for expected in [
            "-c:v h264_vaapi",
            "-rc_mode CBR",
            "-b:v 25000k",
            "-g 60",
            "-bf 0",
            "-async_depth 1",
            "-qmin 24",
            "-flags +low_delay",
            "-pixel_format bgra",
            "-video_size 1920x1080",
            "-framerate 60",
        ] {
            assert!(
                joined.contains(expected),
                "missing {expected:?} in {joined}"
            );
        }
        assert!(
            !joined.contains("-slices"),
            "multi-slice output breaks the access-unit assembler: {joined}"
        );
    }

    #[test]
    fn hevc_selects_the_hevc_encoder_and_muxer() {
        let mut hevc = config();
        hevc.codec = crate::Codec::Hevc;
        let joined = FfmpegChild::command_args(&hevc).join(" ");
        for expected in ["-c:v hevc_vaapi", "-profile:v main", "-refs 1", "-f hevc"] {
            assert!(
                joined.contains(expected),
                "missing {expected:?} in {joined}"
            );
        }
        assert!(!joined.contains("h264"));
    }

    #[test]
    fn h264_does_not_get_the_hevc_reference_limit() {
        let joined = FfmpegChild::command_args(&config()).join(" ");
        assert!(!joined.contains("-refs"));
    }

    #[test]
    fn presets_change_rate_control_gop_and_buffer() {
        let low = FfmpegChild::command_args(&config()).join(" ");
        assert!(low.contains("-rc_mode CBR"));
        assert!(low.contains("-g 60"));
        assert!(low.contains("-bufsize 25000k"));

        let mut quality = config();
        quality.preset = crate::QualityPreset::Quality;
        let quality = FfmpegChild::command_args(&quality).join(" ");
        assert!(quality.contains("-rc_mode VBR"));
        assert!(quality.contains("-g 240"));
        assert!(quality.contains("-bufsize 100000k"));
    }

    #[test]
    fn frame_size_is_mode_and_pixel_format_dependent() {
        assert_eq!(config().frame_bytes(), 1920 * 1080 * 4);
        let mut hd = config();
        hd.width = 1280;
        hd.height = 720;
        assert_eq!(hd.frame_bytes(), 1280 * 720 * 4);
    }

    #[test]
    fn idr_request_is_explicitly_unsupported_on_the_child() {
        let mut encoder = FfmpegChild::new();
        assert!(matches!(
            encoder.request_keyframe(),
            Err(EncodeError::Unsupported(_))
        ));
    }

    #[test]
    fn writing_before_start_is_an_error() {
        let mut encoder = FfmpegChild::new();
        assert!(matches!(
            encoder.write_frame(&[0; 4]),
            Err(EncodeError::NotStarted)
        ));
    }

    #[test]
    fn the_timeout_drain_returns_what_is_available_then_times_out() {
        let mut encoder = FfmpegChild::new();
        let (sender, receiver) = channel();
        encoder.access_units = Some(receiver);
        sender.send(Ok(vec![0xAB])).unwrap();
        assert_eq!(
            encoder
                .next_access_unit_timeout(Duration::from_secs(1))
                .unwrap(),
            Some(vec![0xAB])
        );
        // Nothing more is coming: the bounded wait must end in an error, not
        // a hang. A wedged-but-alive child never reaches stdout EOF, so this
        // is the shape the drain sees.
        let started = Instant::now();
        let result = encoder.next_access_unit_timeout(Duration::from_millis(50));
        assert!(matches!(
            result,
            Err(EncodeError::Io(error)) if error.kind() == std::io::ErrorKind::TimedOut
        ));
        assert!(started.elapsed() >= Duration::from_millis(50));
    }

    #[test]
    fn a_closed_reader_ends_the_timeout_drain_with_none() {
        let mut encoder = FfmpegChild::new();
        let (sender, receiver) = channel();
        encoder.access_units = Some(receiver);
        drop(sender);
        assert_eq!(
            encoder
                .next_access_unit_timeout(Duration::from_secs(1))
                .unwrap(),
            None
        );
    }

    #[test]
    fn the_timeout_drain_before_start_is_an_error() {
        let mut encoder = FfmpegChild::new();
        assert!(matches!(
            encoder.next_access_unit_timeout(Duration::from_secs(1)),
            Err(EncodeError::NotStarted)
        ));
    }

    #[test]
    fn a_wrong_sized_frame_is_rejected() {
        let mut encoder = FfmpegChild::new();
        // Pretend the child started without spawning one.
        encoder.config = Some(config());
        assert!(matches!(
            encoder.write_frame(&[0; 4]),
            Err(EncodeError::FrameSize { .. })
        ));
    }

    #[test]
    fn stop_returns_a_child_that_exits_on_a_closed_input() {
        use std::process::Stdio;
        let mut encoder = FfmpegChild::new();
        // `cat` exits as soon as its input ends, which is the healthy shape:
        // stop must reap it through the bounded wait, not the kill path.
        encoder.child = Some(
            Command::new("cat")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let started = Instant::now();
        assert!(encoder.stop().is_ok());
        assert!(started.elapsed() < ENCODER_EXIT_GRACE);
    }

    #[test]
    fn stop_kills_a_child_that_ignores_the_closed_input() {
        use std::process::Stdio;
        let mut encoder = FfmpegChild::new();
        // `sleep` never reads its input and ignores the closed stdin: the
        // wedged-encoder shape. The unbounded wait this test replaces would
        // block for the full 30 seconds inside the connection mutex.
        encoder.child = Some(
            Command::new("sleep")
                .arg("30")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let started = Instant::now();
        let result = encoder.stop();
        // The kill is reported as a failed child, not a hang.
        assert!(matches!(result, Err(EncodeError::ChildFailed(_))));
        assert!(started.elapsed() >= ENCODER_EXIT_GRACE);
        assert!(
            started.elapsed() < ENCODER_EXIT_GRACE + Duration::from_secs(5),
            "the grace must end in a kill, not an unbounded wait"
        );
    }
}
