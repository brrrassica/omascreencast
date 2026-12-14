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

/// Whether a NAL header byte is a coded slice (VCL: types 1 through 5).
#[must_use]
pub fn is_vcl(header: Option<&u8>) -> bool {
    matches!(header.map(|byte| byte & 0x1F), Some(1..=5))
}

/// Whether an Annex-B access unit contains an IDR slice (type 5).
#[must_use]
pub fn contains_idr(access_unit: &[u8]) -> bool {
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
        if let Some(header) = header
            && header & 0x1F == 5
        {
            return true;
        }
        index += 1;
    }
    false
}

/// Groups NAL units into access units.
///
/// A non-VCL NAL (SPS, PPS, SEI) belongs to the access unit that follows it, so
/// it is buffered until the next VCL NAL completes the unit. `h264_vaapi`
/// emits one slice per frame; a multi-slice encoder would need AU delimiters,
/// which is a trace-driven refinement, not a guess made here.
#[derive(Debug, Default)]
pub struct AccessUnitAssembler {
    buffer: Vec<u8>,
}

impl AccessUnitAssembler {
    /// Create an empty assembler.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Add one NAL and return a completed access unit, if this NAL finished it.
    pub fn push(&mut self, nal: &[u8]) -> Option<Vec<u8>> {
        self.buffer.extend_from_slice(&[0, 0, 0, 1]);
        self.buffer.extend_from_slice(nal);
        if is_vcl(nal.first()) {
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
        let mut assembler = AccessUnitAssembler::new();
        assert_eq!(assembler.push(&[0x67, 0x01]), None); // SPS
        assert_eq!(assembler.push(&[0x68, 0x02]), None); // PPS
        let au = assembler.push(&[0x65, 0x03]).unwrap(); // IDR slice
        assert_eq!(
            au,
            vec![
                0, 0, 0, 1, 0x67, 0x01, 0, 0, 0, 1, 0x68, 0x02, 0, 0, 0, 1, 0x65, 0x03
            ]
        );
        assert!(contains_idr(&au));
    }

    #[test]
    fn a_non_vcl_tail_flushes_at_end_of_stream() {
        let mut assembler = AccessUnitAssembler::new();
        assert_eq!(assembler.push(&[0x06, 0x01]), None); // SEI
        assert_eq!(assembler.flush().unwrap(), vec![0, 0, 0, 1, 0x06, 0x01]);
        assert_eq!(assembler.flush(), None);
    }

    #[test]
    fn a_p_slice_is_not_a_keyframe() {
        assert!(!contains_idr(&[0, 0, 0, 1, 0x41, 0x9A]));
        assert!(!is_vcl(Some(&0x06)));
        assert!(is_vcl(Some(&0x41)));
    }

    #[test]
    fn garbage_before_the_first_start_code_is_discarded() {
        let mut splitter = AnnexBSplitter::new();
        splitter.push(&[0xFF, 0xEE, 0, 0, 1, 0x67]);
        assert_eq!(splitter.flush(), Some(vec![0x67]));
    }
}
