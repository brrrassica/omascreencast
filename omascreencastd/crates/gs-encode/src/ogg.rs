//! Ogg demuxing for the Opus audio child (M5-T1/T2).
//!
//! The audio path reuses the same philosophy as the video path: an `ffmpeg`
//! child captures a sink monitor (the stream's own sink), encodes Opus, and muxes it into
//! Ogg. This module turns the Ogg byte stream back into Opus packets so the RTP
//! packetiser owns sequence numbers and timestamps instead of the muxer.
//!
//! Only what the 0.2.0 audio path emits is parsed: one logical stream, no
//! chained streams, no seeking. A malformed page is skipped by resyncing on the
//! next `OggS` capture pattern rather than terminating the stream.

/// The Ogg capture pattern.
const CAPTURE: &[u8; 4] = b"OggS";

/// Fixed part of an Ogg page header, before the segment table.
const PAGE_HEADER_LEN: usize = 27;

/// Extracts Opus packets from an Ogg byte stream.
#[derive(Debug, Default)]
pub struct OggOpusDemuxer {
    buffer: Vec<u8>,
    /// A packet continued from a previous page (a 255-byte segment ended it).
    partial: Vec<u8>,
    /// Header packets (OpusHead/OpusTags) are identified by their magic and
    /// skipped; after that every packet is audio.
    saw_head: bool,
    saw_tags: bool,
}

impl OggOpusDemuxer {
    /// Create an empty demuxer.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed bytes read from the child's stdout.
    pub fn push(&mut self, bytes: &[u8]) {
        self.buffer.extend_from_slice(bytes);
    }

    /// Take the next complete Opus audio packet, if one is buffered.
    pub fn next_packet(&mut self) -> Option<Vec<u8>> {
        loop {
            let page = self.parse_page()?;
            for packet in page {
                if !self.saw_head && packet.starts_with(b"OpusHead") {
                    self.saw_head = true;
                    continue;
                }
                if !self.saw_tags && packet.starts_with(b"OpusTags") {
                    self.saw_tags = true;
                    continue;
                }
                self.saw_tags = true;
                return Some(packet);
            }
        }
    }

    /// Parse one complete page, if buffered, returning its finished packets.
    fn parse_page(&mut self) -> Option<Vec<Vec<u8>>> {
        let start = self
            .buffer
            .windows(CAPTURE.len())
            .position(|window| window == CAPTURE)?;
        if start > 0 {
            // Resynchronise past junk instead of stalling forever.
            self.buffer.drain(..start);
        }
        if self.buffer.len() < PAGE_HEADER_LEN {
            return None;
        }
        let segments = usize::from(self.buffer[26]);
        if self.buffer.len() < PAGE_HEADER_LEN + segments {
            return None;
        }
        let table = self.buffer[PAGE_HEADER_LEN..PAGE_HEADER_LEN + segments].to_vec();
        let payload_len: usize = table.iter().map(|value| usize::from(*value)).sum();
        let total = PAGE_HEADER_LEN + segments + payload_len;
        if self.buffer.len() < total {
            return None;
        }
        let payload = self.buffer[PAGE_HEADER_LEN + segments..total].to_vec();
        self.buffer.drain(..total);

        let mut packets = Vec::new();
        let mut offset = 0;
        for length in table {
            let length = usize::from(length);
            self.partial
                .extend_from_slice(&payload[offset..offset + length]);
            offset += length;
            if length < 255 {
                packets.push(std::mem::take(&mut self.partial));
            }
        }
        Some(packets)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build one Ogg page with the given segment lengths and payload.
    fn page(segments: &[u8], payload: &[u8]) -> Vec<u8> {
        let mut page = Vec::new();
        page.extend_from_slice(CAPTURE);
        page.push(0); // version
        page.push(0); // header type
        page.extend_from_slice(&0u64.to_le_bytes()); // granule
        page.extend_from_slice(&1u32.to_le_bytes()); // serial
        page.extend_from_slice(&0u32.to_le_bytes()); // sequence
        page.extend_from_slice(&0u32.to_le_bytes()); // checksum
        page.push(segments.len() as u8);
        page.extend_from_slice(segments);
        page.extend_from_slice(payload);
        page
    }

    #[test]
    fn skips_the_head_and_tags_then_yields_audio() {
        let mut demuxer = OggOpusDemuxer::new();
        demuxer.push(&page(&[8], b"OpusHead"));
        demuxer.push(&page(&[8], b"OpusTags"));
        demuxer.push(&page(&[4], &[1, 2, 3, 4]));
        assert_eq!(demuxer.next_packet(), Some(vec![1, 2, 3, 4]));
    }

    #[test]
    fn a_packet_split_across_pages_is_reassembled() {
        let mut demuxer = OggOpusDemuxer::new();
        demuxer.push(&page(&[8], b"OpusHead"));
        demuxer.push(&page(&[8], b"OpusTags"));
        // 255 bytes in page one, the remaining 10 in page two.
        let first = vec![7u8; 255];
        let second = vec![9u8; 10];
        demuxer.push(&page(&[255], &first));
        demuxer.push(&page(&[10], &second));
        let packet = demuxer.next_packet().unwrap();
        assert_eq!(packet.len(), 265);
        assert_eq!(&packet[..255], &first[..]);
        assert_eq!(&packet[255..], &second[..]);
    }

    #[test]
    #[ignore = "needs PipeWire and an audio sink"]
    fn demuxes_a_real_ffmpeg_opus_stream() {
        use std::io::Read;
        let sink = std::process::Command::new("pactl")
            .arg("get-default-sink")
            .output()
            .unwrap();
        let monitor = format!("{}.monitor", String::from_utf8_lossy(&sink.stdout).trim());
        let mut child = std::process::Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-nostdin",
                "-f",
                "pulse",
                "-i",
                &monitor,
                "-ac",
                "2",
                "-ar",
                "48000",
                "-c:a",
                "libopus",
                "-b:a",
                "128k",
                "-frame_duration",
                "20",
                "-page_duration",
                "20000",
                "-t",
                "1",
                "-f",
                "ogg",
                "-",
            ])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let mut demuxer = OggOpusDemuxer::new();
        let mut packets = 0;
        let mut chunk = [0u8; 4096];
        loop {
            let read = stdout.read(&mut chunk).unwrap();
            if read == 0 {
                break;
            }
            demuxer.push(&chunk[..read]);
            while let Some(packet) = demuxer.next_packet() {
                assert!(!packet.is_empty() && packet.len() < 4000);
                packets += 1;
            }
        }
        let _ = child.wait();
        assert!(
            packets > 10,
            "expected about 50 20 ms packets, got {packets}"
        );
    }

    #[test]
    fn an_incomplete_page_yields_nothing_until_more_bytes_arrive() {
        let mut demuxer = OggOpusDemuxer::new();
        let mut bytes = page(&[4], &[1, 2, 3, 4]);
        let tail = bytes.split_off(3);
        demuxer.push(&bytes);
        assert_eq!(demuxer.next_packet(), None);
        demuxer.push(&tail);
        assert_eq!(demuxer.next_packet(), Some(vec![1, 2, 3, 4]));
    }
}
