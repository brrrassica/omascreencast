//! End-to-end smoke test of the 0.2.0 media path.
//!
//! It captures a real Wayland output, encodes with the VAAPI `ffmpeg` child,
//! packetises RTP, and proves a packet reaches a UDP socket. It is `#[ignore]`d
//! because it needs a live compositor, a VAAPI render node, and the screen:
//! CI runs the unit and golden-trace tests, a human runs this.
//!
//! ```text
//! OMASCREENCAST_SMOKE_OUTPUT=eDP-1 cargo test -p osc-daemon --test pipeline_smoke -- --ignored --nocapture
//! ```

use std::net::UdpSocket;
use std::time::Duration;

use gs_capture::{Capture, WaylandShm};
use gs_encode::{Encoder, EncoderConfig, FfmpegChild, PixelFormat, default_vaapi_device};
use gs_stream::{EncodedFrame, RtpHeader, VideoPacketizer, timestamp_90k};

#[test]
#[ignore = "needs a live Wayland compositor, VAAPI, and the screen"]
fn capture_encode_packetize_reaches_udp() {
    let output =
        std::env::var("OMASCREENCAST_SMOKE_OUTPUT").unwrap_or_else(|_| String::from("eDP-1"));
    let mut capture = WaylandShm::connect(&output).expect("connect to the output");
    capture.start().expect("start capture");
    let first = capture.next_frame().expect("capture").expect("a frame");
    println!(
        "captured {}x{} stride {}",
        first.width, first.height, first.stride
    );

    let config = EncoderConfig {
        width: first.width,
        height: first.height,
        fps: 30,
        bitrate_kbps: 8_000,
        gop_frames: 30,
        vaapi_device: default_vaapi_device(),
        pixel_format: PixelFormat::Bgra,
        codec: gs_encode::Codec::H264,
        preset: gs_encode::QualityPreset::LowLatency,
    };
    let mut encoder = FfmpegChild::new();
    encoder.start(&config).expect("start ffmpeg");

    let receiver = UdpSocket::bind("127.0.0.1:0").expect("bind receiver");
    receiver
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let destination = receiver.local_addr().unwrap();
    let sender = UdpSocket::bind("127.0.0.1:0").expect("bind sender");
    let mut packetizer = VideoPacketizer::new(0x4F4D_4153, 1400);

    let mut sent = 0usize;
    let mut frame_index = 0u32;
    let mut last_timestamp = 0u32;
    for _ in 0..5 {
        let frame = capture.next_frame().expect("capture").expect("a frame");
        encoder
            .write_frame(capture.frame_data())
            .expect("write frame");
        last_timestamp = timestamp_90k(frame.captured_at);
    }
    // ffmpeg buffers until end of input, so close stdin and drain: reading
    // before this would block forever on a low-latency but buffered encoder.
    encoder.close_input();
    while let Some(access_unit) = encoder.next_access_unit().expect("read access unit") {
        println!("frame {frame_index}: {} encoded bytes", access_unit.len());
        for packet in packetizer.packetize(
            EncodedFrame {
                frame_index,
                data: &access_unit,
                is_keyframe: frame_index == 0,
            },
            last_timestamp,
        ) {
            sender.send_to(&packet, destination).expect("send RTP");
            sent += 1;
        }
        frame_index += 1;
    }
    encoder.stop().expect("stop ffmpeg");
    capture.stop().expect("stop capture");
    assert!(sent > 0, "the encoder produced no packets");

    let mut buffer = [0u8; 2048];
    let (read, _) = receiver.recv_from(&mut buffer).expect("an RTP packet");
    let (header, payload_offset) = RtpHeader::parse(&buffer[..read]).expect("parse RTP");
    assert_eq!(header.payload_type, 96);
    assert!(read > payload_offset);
    println!(
        "received {} bytes of RTP, payload type {}",
        read, header.payload_type
    );
}
