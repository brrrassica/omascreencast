//! Best-effort scheduling and packet marking for a low-latency stream.
//!
//! Audio is far less forgiving than video: a single missing Opus frame is an
//! audible click, while a dropped video frame is usually invisible. Under
//! load the host must therefore run the audio path first and put its packets
//! ahead of video on the wire.
//!
//! Everything here is best-effort. A desktop user normally may not raise a
//! thread above nice 0, so the audio thread keeps normal priority and the
//! video threads are *demoted* instead: the relative order is what matters,
//! and lowering a priority never needs a capability.

use std::net::UdpSocket;

use rustix::process::{Pid, setpriority_process};
use socket2::SockRef;

/// Nice level for video work that competes with audio.
///
/// Nice values are per-thread on Linux, so this affects only the video
/// pipeline rather than the whole daemon.
const VIDEO_NICE: i32 = 10;

/// Nice level requested for the audio thread.
///
/// Raising priority is usually refused for an unprivileged user; the audio
/// thread then stays at 0, still above the demoted video threads.
const AUDIO_NICE: i32 = -5;

/// Which media stream a socket carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrafficClass {
    /// Delay-sensitive Opus, marked EF (Expedited Forwarding).
    Audio,
    /// Bulk H.264/HEVC, marked AF41 (Assured Forwarding, class 4).
    Video,
}

impl TrafficClass {
    /// The IPv4 `IP_TOS` value: DSCP in the top six bits.
    ///
    /// Many access points honour these bits through Wi-Fi WMM, which puts EF
    /// in the voice access category and AF41 in video. On a wired gigabit link
    /// they are simply ignored.
    const fn tos(self) -> u32 {
        match self {
            // DSCP 46 (EF) << 2.
            Self::Audio => 46 << 2,
            // DSCP 34 (AF41) << 2.
            Self::Video => 34 << 2,
        }
    }

    /// The Linux `SO_PRIORITY`, which selects the band in `pfifo_fast`.
    const fn socket_priority(self) -> u32 {
        match self {
            Self::Audio => 6,
            Self::Video => 0,
        }
    }

    /// Kernel send buffer, in bytes.
    ///
    /// Audio gets a deliberately small one so a congested link cannot build
    /// seconds of queueing delay; video gets a little more headroom for a
    /// keyframe burst.
    const fn send_buffer(self) -> usize {
        match self {
            Self::Audio => 64 * 1024,
            Self::Video => 256 * 1024,
        }
    }
}

/// Mark a media socket's packets for priority and bound its send queue.
pub fn mark_media_socket(socket: &UdpSocket, class: TrafficClass) {
    let socket = SockRef::from(socket);
    if let Err(error) = socket.set_tos_v4(class.tos()) {
        tracing::debug!(%error, "IP_TOS not applied");
    }
    if let Err(error) = socket.set_priority(class.socket_priority()) {
        tracing::debug!(%error, "SO_PRIORITY not applied");
    }
    if let Err(error) = socket.set_send_buffer_size(class.send_buffer()) {
        tracing::debug!(%error, "SO_SNDBUF not applied");
    }
}

/// Lower the calling thread's priority so audio wins when the CPU is busy.
pub fn demote_current_thread(component: &str) {
    set_nice(None, VIDEO_NICE, component);
}

/// Lower another process's priority (the video `ffmpeg` child).
pub fn demote_process(pid: u32, component: &str) {
    set_nice(Pid::from_raw(pid as i32), VIDEO_NICE, component);
}

/// Ask for elevated priority for the calling audio thread.
pub fn request_audio_priority(component: &str) {
    set_nice(None, AUDIO_NICE, component);
}

/// Set the nice level of `who`, or of the calling thread for `None`.
fn set_nice(who: Option<Pid>, nice: i32, component: &str) {
    match setpriority_process(who, nice) {
        Ok(()) => tracing::debug!(component, nice, "nice level set"),
        Err(error) => {
            // Raising priority is routinely refused for unprivileged users;
            // that is not an error worth warning about.
            tracing::debug!(component, nice, %error, "could not change nice level");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_is_marked_ahead_of_video() {
        assert_eq!(TrafficClass::Audio.tos(), 0xB8);
        assert_eq!(TrafficClass::Video.tos(), 0x88);
        assert!(TrafficClass::Audio.socket_priority() > TrafficClass::Video.socket_priority());
        assert!(TrafficClass::Audio.send_buffer() < TrafficClass::Video.send_buffer());
    }

    #[test]
    fn socket_marking_is_best_effort() {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        // Must not panic even if the kernel refuses an option.
        mark_media_socket(&socket, TrafficClass::Audio);
    }

    #[test]
    fn demoting_the_calling_thread_does_not_fail() {
        demote_current_thread("test");
    }
}
