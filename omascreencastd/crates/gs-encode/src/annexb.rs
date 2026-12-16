//! Annex-B access-unit splitting.
//!
//! `ffmpeg` writes H.264 as a byte stream with `00 00 01` or `00 00 00 01`
//! start codes. The RTP packetiser needs whole NAL units, and a read from a
//! pipe is not a NAL boundary, so the splitter buffers until it sees the next
//! start code.

/// Start-code prefixes, longest first so `00 00 00 01` is not split as a
/// zero byte followed by `00 00 01`.
const START_CODES: [&[u8]; 2] = [&[0, 0, 0, 1], &[0, 0, 1]];

/// Buffers a byte stream and yields complete NAL units.
#[derive(Debug, Default)]
pub struct AnnexBSplitter {
    buf: Vec<u8>,
    /// Offset of the start code that begins the NAL currently being built.
    current_start: Option<usize>,
}

impl AnnexBSplitter {
    /// Create an empty splitter.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of bytes buffered but not yet yielded.
    #[must_use]
    pub fn pending(&self) -> usize {
        self.buf.len()
    }

    /// Append bytes read from the encoder.
    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// Take the next complete NAL unit, without its start code.
    ///
    /// Returns `None` when no complete NAL is buffered yet. The final NAL of a
    /// stream has no following start code; call [`Self::flush`] at end of
    /// stream to release it.
    pub fn next_nal(&mut self) -> Option<Vec<u8>> {
        let (start, code_len) = self.find_start_code(0)?;
        self.current_start = Some(start);
        let payload_start = start + code_len;
        let (next_start, _) = self.find_start_code(payload_start)?;
        let nal = self.buf[payload_start..next_start].to_vec();
        self.buf.drain(..next_start);
        self.current_start = None;
        Some(nal)
    }

    /// Release the buffered tail as the final NAL, if any.
    pub fn flush(&mut self) -> Option<Vec<u8>> {
        let (start, code_len) = self.find_start_code(0)?;
        let payload_start = start + code_len;
        if payload_start >= self.buf.len() {
            self.buf.clear();
            return None;
        }
        let nal = self.buf[payload_start..].to_vec();
        self.buf.clear();
        self.current_start = None;
        Some(nal)
    }

    /// Find the first start code at or after `from`, returning its offset and
    /// length.
    fn find_start_code(&self, from: usize) -> Option<(usize, usize)> {
        let haystack = &self.buf[from..];
        let mut best: Option<(usize, usize)> = None;
        for code in START_CODES {
            if let Some(offset) = haystack.windows(code.len()).position(|w| w == code) {
                let absolute = from + offset;
                // Prefer the earliest match; on a tie the longer code wins.
                match best {
                    Some((best_offset, _)) if best_offset < absolute => {}
                    Some((best_offset, _)) if best_offset == absolute => {
                        best = Some((absolute, code.len()));
                    }
                    _ => best = Some((absolute, code.len())),
                }
            }
        }
        best
    }
}

/// Whether a NAL header byte begins a coded slice (VCL) for `codec`.
///
/// H.264 VCL types are 1-5 in the low five bits; HEVC puts a 6-bit type in the
/// top bits of the first header byte, and every type below 32 is a VCL one.
#[must_use]
pub fn is_vcl(header: Option<&u8>, codec: crate::Codec) -> bool {
    match (header, codec) {
        (Some(byte), crate::Codec::H264) => matches!(byte & 0x1F, 1..=5),
        (Some(byte), crate::Codec::Hevc) => ((byte >> 1) & 0x3F) < 32,
        (None, _) => false,
    }
}

/// Whether a NAL header byte is filler data for `codec` (H.264 type 12,
/// HEVC type 38).
#[must_use]
pub fn is_filler(header: Option<&u8>, codec: crate::Codec) -> bool {
    match (header, codec) {
        (Some(byte), crate::Codec::H264) => byte & 0x1F == 12,
        (Some(byte), crate::Codec::Hevc) => (byte >> 1) & 0x3F == 38,
        (None, _) => false,
    }
}

/// Remove filler-data NAL units from an Annex-B access unit.
///
/// `h264_vaapi` in CBR mode pads an IDR access unit with a filler NAL placed
/// *before* the SPS. Moonlight's depacketizer classifies that NAL as picture
/// data, so the decode unit no longer starts with SPS/PPS and the decoder is
/// asked for a fresh IDR. Sunshine never emits filler data, and neither do we:
/// dropping it costs tens of kilobytes per keyframe and keeps the parameter
/// sets at the head of the frame where the client expects them. `hevc_vaapi`
/// pads the same way with HEVC filler (type 38).
#[must_use]
pub fn strip_filler_nals(access_unit: &[u8], codec: crate::Codec) -> Vec<u8> {
    let mut out = Vec::with_capacity(access_unit.len());
    let mut cursor = 0;
    while cursor < access_unit.len() {
        let Some((start, code_len)) = find_start_code(access_unit, cursor) else {
            out.extend_from_slice(&access_unit[cursor..]);
            break;
        };
        if start > cursor {
            out.extend_from_slice(&access_unit[cursor..start]);
        }
        let payload = start + code_len;
        let end = find_start_code(access_unit, payload)
            .map(|(offset, _)| offset)
            .unwrap_or(access_unit.len());
        if !is_filler(access_unit.get(payload), codec) {
            out.extend_from_slice(&access_unit[start..end]);
        }
        cursor = end;
    }
    out
}

/// Offset and length of the first Annex-B start code at or after `from`.
///
/// A four-byte code wins over the three-byte code that is its suffix.
fn find_start_code(bytes: &[u8], from: usize) -> Option<(usize, usize)> {
    (from..bytes.len().saturating_sub(2)).find_map(|index| {
        if bytes[index..].starts_with(&[0, 0, 0, 1]) {
            Some((index, 4))
        } else if bytes[index..].starts_with(&[0, 0, 1]) {
            Some((index, 3))
        } else {
            None
        }
    })
}

/// Whether an Annex-B access unit contains a keyframe slice.
///
/// H.264 keyframes carry an IDR slice (type 5); HEVC ones carry an IRAP slice
/// (types 16-21, including IDR_W_RADL and CRA), which always accompany the
/// VPS/SPS/PPS the client needs to start decoding.
#[must_use]
pub fn contains_idr(access_unit: &[u8], codec: crate::Codec) -> bool {
    let mut index = 0;
    while index + 3 < access_unit.len() {
        let four = access_unit[index..].starts_with(&[0, 0, 0, 1]);
        let three = access_unit[index..].starts_with(&[0, 0, 1]);
        let header = if four {
            access_unit.get(index + 4)
        } else if three {
            access_unit.get(index + 3)
        } else {
            None
        };
        if let Some(header) = header {
            let keyframe = match codec {
                crate::Codec::H264 => header & 0x1F == 5,
                // HEVC packs the 6-bit type into the top of the first byte.
                crate::Codec::Hevc => (16..=21).contains(&((header >> 1) & 0x3F)),
            };
            if keyframe {
                return true;
            }
        }
        index += 1;
    }
    false
}

/// Groups NAL units into access units.
///
/// A non-VCL NAL (SPS, PPS, SEI) belongs to the access unit that follows it, so
/// it is buffered until the next VCL NAL completes the unit. The encoder emits
/// one slice per frame; a multi-slice encoder would need AU delimiters, which
/// is a trace-driven refinement, not a guess made here. The codec matters: an
/// HEVC IRAP slice must count as a VCL NAL or the following picture is glued to
/// it.
#[derive(Debug)]
pub struct AccessUnitAssembler {
    buffer: Vec<u8>,
    codec: crate::Codec,
}

impl AccessUnitAssembler {
    /// Create an empty assembler for `codec`.
    #[must_use]
    pub fn new(codec: crate::Codec) -> Self {
        Self {
            buffer: Vec::new(),
            codec,
        }
    }

    /// Add one NAL and return a completed access unit, if this NAL finished it.
    pub fn push(&mut self, nal: &[u8]) -> Option<Vec<u8>> {
        self.buffer.extend_from_slice(&[0, 0, 0, 1]);
        self.buffer.extend_from_slice(nal);
        if is_vcl(nal.first(), self.codec) {
            Some(std::mem::take(&mut self.buffer))
        } else {
            None
        }
    }

    /// Return whatever is buffered, for end of stream.
    pub fn flush(&mut self) -> Option<Vec<u8>> {
        (!self.buffer.is_empty()).then(|| std::mem::take(&mut self.buffer))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn yields_nals_across_read_boundaries() {
        let mut splitter = AnnexBSplitter::new();
        splitter.push(&[0, 0, 1, 0x67, 0xAA]);
        assert_eq!(splitter.next_nal(), None);
        splitter.push(&[0, 0, 1, 0x68, 0xBB, 0, 0, 0, 1, 0x65]);
        assert_eq!(splitter.next_nal(), Some(vec![0x67, 0xAA]));
        assert_eq!(splitter.next_nal(), Some(vec![0x68, 0xBB]));
        assert_eq!(splitter.next_nal(), None);
        assert_eq!(splitter.flush(), Some(vec![0x65]));
        assert_eq!(splitter.pending(), 0);
    }

    #[test]
    fn prefers_the_four_byte_start_code() {
        let mut splitter = AnnexBSplitter::new();
        splitter.push(&[0, 0, 0, 1, 0x67, 0, 0, 1, 0x68]);
        assert_eq!(splitter.next_nal(), Some(vec![0x67]));
        assert_eq!(splitter.flush(), Some(vec![0x68]));
    }

    #[test]
    fn parameter_sets_join_the_following_slice() {
        let mut assembler = AccessUnitAssembler::new(crate::Codec::H264);
        assert_eq!(assembler.push(&[0x67, 0x01]), None); // SPS
        assert_eq!(assembler.push(&[0x68, 0x02]), None); // PPS
        let au = assembler.push(&[0x65, 0x03]).unwrap(); // IDR slice
        assert_eq!(
            au,
            vec![
                0, 0, 0, 1, 0x67, 0x01, 0, 0, 0, 1, 0x68, 0x02, 0, 0, 0, 1, 0x65, 0x03
            ]
        );
        assert!(contains_idr(&au, crate::Codec::H264));
    }

    #[test]
    fn a_non_vcl_tail_flushes_at_end_of_stream() {
        let mut assembler = AccessUnitAssembler::new(crate::Codec::H264);
        assert_eq!(assembler.push(&[0x06, 0x01]), None); // SEI
        assert_eq!(assembler.flush().unwrap(), vec![0, 0, 0, 1, 0x06, 0x01]);
        assert_eq!(assembler.flush(), None);
    }

    #[test]
    fn a_p_slice_is_not_a_keyframe() {
        assert!(!contains_idr(&[0, 0, 0, 1, 0x41, 0x9A], crate::Codec::H264));
        assert!(!is_vcl(Some(&0x06), crate::Codec::H264));
        assert!(is_vcl(Some(&0x41), crate::Codec::H264));
    }

    #[test]
    fn an_hevc_irap_slice_is_a_keyframe() {
        // VPS (32), SPS (33), PPS (34) and an IDR_W_RADL (19) slice.
        let au = [
            0,
            0,
            0,
            1,
            32 << 1,
            0x01, // VPS
            0,
            0,
            0,
            1,
            33 << 1,
            0x01, // SPS
            0,
            0,
            0,
            1,
            34 << 1,
            0x01, // PPS
            0,
            0,
            0,
            1,
            19 << 1,
            0xAF, // IDR_W_RADL
        ];
        assert!(contains_idr(&au, crate::Codec::Hevc));
        // The same bytes contain no H.264 IDR slice.
        assert!(!contains_idr(&au, crate::Codec::H264));
        // A trailing picture (type 1) is not a keyframe.
        assert!(!contains_idr(
            &[0, 0, 0, 1, 1 << 1, 0xAF],
            crate::Codec::Hevc
        ));
    }

    #[test]
    fn garbage_before_the_first_start_code_is_discarded() {
        let mut splitter = AnnexBSplitter::new();
        splitter.push(&[0xFF, 0xEE, 0, 0, 1, 0x67]);
        assert_eq!(splitter.flush(), Some(vec![0x67]));
    }

    #[test]
    fn filler_nals_are_stripped_before_the_parameter_sets() {
        // The shape h264_vaapi emits for an IDR: filler, SPS, PPS, SEI, IDR.
        let au = [
            0, 0, 0, 1, 0x0C, 0xFF, 0xFF, // filler
            0, 0, 0, 1, 0x67, 0x64, // SPS
            0, 0, 0, 1, 0x68, 0xEE, // PPS
            0, 0, 0, 1, 0x06, 0x00, // SEI
            0, 0, 0, 1, 0x65, 0x88, // IDR slice
        ];
        let stripped = strip_filler_nals(&au, crate::Codec::H264);
        assert_eq!(
            stripped,
            vec![
                0, 0, 0, 1, 0x67, 0x64, 0, 0, 0, 1, 0x68, 0xEE, 0, 0, 0, 1, 0x06, 0x00, 0, 0, 0, 1,
                0x65, 0x88
            ]
        );
        assert!(contains_idr(&stripped, crate::Codec::H264));
        assert!(!contains_idr(&au[..6], crate::Codec::H264));
    }

    #[test]
    fn hevc_filler_is_stripped_but_hevc_sei_is_kept() {
        // hevc_vaapi pads with filler (type 38); an SEI (type 6) is real data.
        let au = [
            0,
            0,
            0,
            1,
            38 << 1,
            0xFF, // filler
            0,
            0,
            0,
            1,
            6 << 1,
            0x01, // SEI
            0,
            0,
            0,
            1,
            19 << 1,
            0xAF, // IDR_W_RADL
        ];
        assert_eq!(
            strip_filler_nals(&au, crate::Codec::Hevc),
            vec![0, 0, 0, 1, 6 << 1, 0x01, 0, 0, 0, 1, 19 << 1, 0xAF]
        );
        // H.264 rules would misread both the HEVC filler (0x4C) and SEI (0x0C)
        // first bytes as H.264 filler and drop them.
        assert_eq!(
            strip_filler_nals(&au, crate::Codec::H264),
            vec![0, 0, 0, 1, 19 << 1, 0xAF]
        );
    }

    #[test]
    fn an_hevc_irap_slice_completes_its_access_unit() {
        let mut assembler = AccessUnitAssembler::new(crate::Codec::Hevc);
        assert_eq!(assembler.push(&[32 << 1, 0x01]), None); // VPS
        assert_eq!(assembler.push(&[33 << 1, 0x01]), None); // SPS
        assert_eq!(assembler.push(&[34 << 1, 0x01]), None); // PPS
        let au = assembler.push(&[19 << 1, 0xAF]).unwrap(); // IDR_W_RADL
        assert!(contains_idr(&au, crate::Codec::Hevc));
        // The following picture starts a new unit instead of joining the IRAP.
        assert_eq!(
            assembler.push(&[1 << 1, 0xAF]),
            Some(vec![0, 0, 0, 1, 1 << 1, 0xAF])
        );
    }

    #[test]
    fn an_access_unit_without_filler_is_copied_verbatim() {
        let au = [0, 0, 1, 0x41, 0x9A, 0, 0, 0, 1, 0x41, 0x9B];
        assert_eq!(strip_filler_nals(&au, crate::Codec::H264), au.to_vec());
    }
}
