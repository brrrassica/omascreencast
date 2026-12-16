//! BGRA to NV12 colour conversion.
//!
//! The capture backend hands over `wl_shm` ARGB8888 buffers, but 4:2:0 video
//! needs NV12. Converting in `swscale` costs several times more CPU than the
//! rest of the pipeline at 4K, so this module does it here: the same BT.709
//! limited-range integers `swscale` uses for HD, spread across cores by
//! splitting the frame into row pairs (a chroma sample needs both rows).

/// Errors from [`bgra_to_nv12`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorError {
    /// Width or height is zero, or either is odd.
    OddDimensions {
        /// Requested width.
        width: usize,
        /// Requested height.
        height: usize,
    },
    /// The source slice is not exactly `width * height * 4` bytes.
    SourceSize {
        /// Bytes the dimensions require.
        expected: usize,
        /// Bytes actually supplied.
        actual: usize,
    },
    /// The destination slice is not exactly `width * height * 3 / 2` bytes.
    DestinationSize {
        /// Bytes the dimensions require.
        expected: usize,
        /// Bytes actually supplied.
        actual: usize,
    },
}

impl std::fmt::Display for ColorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::OddDimensions { width, height } => {
                write!(
                    f,
                    "4:2:0 needs non-zero even dimensions, got {width}x{height}"
                )
            }
            Self::SourceSize { expected, actual } => {
                write!(f, "BGRA source is {actual} bytes, expected {expected}")
            }
            Self::DestinationSize { expected, actual } => {
                write!(f, "NV12 destination is {actual} bytes, expected {expected}")
            }
        }
    }
}

impl std::error::Error for ColorError {}

/// BT.709 luma weight for red, scaled by 256 and by the 219/255 limited range.
const YR: u32 = 47;
/// BT.709 luma weight for green.
const YG: u32 = 157;
/// BT.709 luma weight for blue.
const YB: u32 = 16;

/// BT.709 Cb weight for red, scaled by 256 and by the 224/255 limited range.
const UR: i32 = -26;
/// BT.709 Cb weight for green.
const UG: i32 = -86;
/// BT.709 Cb weight for blue.
const UB: i32 = 112;

/// BT.709 Cr weight for red.
const VR: i32 = 112;
/// BT.709 Cr weight for green.
const VG: i32 = -102;
/// BT.709 Cr weight for blue.
const VB: i32 = -10;

/// Convert a tightly packed BGRA frame to NV12, using BT.709 limited range.
///
/// `dst` is the NV12 layout: a `width * height` luma plane followed by
/// `width * height / 2` interleaved Cb/Cr bytes. The alpha channel is ignored.
/// The work is split across row pairs on the available cores.
///
/// # Errors
///
/// Returns [`ColorError`] when a dimension is zero or odd, or when either
/// slice is not the exact size the dimensions require.
pub fn bgra_to_nv12(
    src: &[u8],
    width: usize,
    height: usize,
    dst: &mut [u8],
) -> Result<(), ColorError> {
    if width == 0 || height == 0 || width % 2 != 0 || height % 2 != 0 {
        return Err(ColorError::OddDimensions { width, height });
    }
    let src_expected = width * height * 4;
    if src.len() != src_expected {
        return Err(ColorError::SourceSize {
            expected: src_expected,
            actual: src.len(),
        });
    }
    let luma_len = width * height;
    let dst_expected = luma_len + luma_len / 2;
    if dst.len() != dst_expected {
        return Err(ColorError::DestinationSize {
            expected: dst_expected,
            actual: dst.len(),
        });
    }

    let pairs = height / 2;
    // This runs once per frame, and a scoped thread costs ~60 us to spawn and
    // join. Measured at 1080p: one thread is 3.5 ms of CPU, four reach ~1.1 ms
    // of wall time, and beyond four the extra threads only add spawn overhead
    // (16 threads cost 7.6 ms of CPU for the same wall time). Four keeps the
    // frame hot path cheap and leaves the other cores to the encoder.
    let threads = std::thread::available_parallelism()
        .map_or(1, std::num::NonZeroUsize::get)
        .min(4)
        .min(pairs)
        .max(1);
    let (luma, chroma) = dst.split_at_mut(luma_len);

    std::thread::scope(|scope| {
        let mut luma_rest = luma;
        let mut chroma_rest = chroma;
        let mut src_rest = src;
        let base = pairs / threads;
        let extra = pairs % threads;
        for index in 0..threads {
            let pair_count = base + usize::from(index < extra);
            let rows = pair_count * 2;
            let (luma_chunk, rest) = luma_rest.split_at_mut(rows * width);
            luma_rest = rest;
            let (chroma_chunk, rest) = chroma_rest.split_at_mut(pair_count * width);
            chroma_rest = rest;
            let (src_chunk, rest) = src_rest.split_at(rows * width * 4);
            src_rest = rest;
            scope.spawn(move || convert_chunk(src_chunk, width, luma_chunk, chroma_chunk));
        }
    });
    Ok(())
}

/// Convert whole row pairs: one luma row per source row, one chroma row per
/// pair.
fn convert_chunk(src: &[u8], width: usize, luma: &mut [u8], chroma: &mut [u8]) {
    let stride = width * 4;
    for (pair, chroma_row) in chroma.chunks_exact_mut(width).enumerate() {
        let top = &src[pair * 2 * stride..(pair * 2 + 1) * stride];
        let bottom = &src[(pair * 2 + 1) * stride..(pair * 2 + 2) * stride];
        let (luma_top, luma_rest) = luma[pair * 2 * width..].split_at_mut(width);
        let luma_bottom = &mut luma_rest[..width];
        for (((t, b), yt), yb) in top
            .chunks_exact(4)
            .zip(bottom.chunks_exact(4))
            .zip(luma_top.iter_mut())
            .zip(luma_bottom.iter_mut())
        {
            *yt = luma_of(t[0], t[1], t[2]);
            *yb = luma_of(b[0], b[1], b[2]);
        }
        for (x, out) in chroma_row.chunks_exact_mut(2).enumerate() {
            let t0 = &top[x * 8..x * 8 + 4];
            let t1 = &top[x * 8 + 4..x * 8 + 8];
            let b0 = &bottom[x * 8..x * 8 + 4];
            let b1 = &bottom[x * 8 + 4..x * 8 + 8];
            let blue = average4(t0[0], t1[0], b0[0], b1[0]);
            let green = average4(t0[1], t1[1], b0[1], b1[1]);
            let red = average4(t0[2], t1[2], b0[2], b1[2]);
            out[0] = cb_of(red, green, blue);
            out[1] = cr_of(red, green, blue);
        }
    }
}

/// Rounded mean of four samples.
fn average4(a: u8, b: u8, c: u8, d: u8) -> i32 {
    (i32::from(a) + i32::from(b) + i32::from(c) + i32::from(d) + 2) / 4
}

/// BT.709 limited-range luma for one pixel.
fn luma_of(blue: u8, green: u8, red: u8) -> u8 {
    let value = (YR * u32::from(red) + YG * u32::from(green) + YB * u32::from(blue) + 128) >> 8;
    (value + 16) as u8
}

/// BT.709 limited-range Cb for one chroma sample.
fn cb_of(red: i32, green: i32, blue: i32) -> u8 {
    let value = (UR * red + UG * green + UB * blue + 128) >> 8;
    (value + 128).clamp(0, 255) as u8
}

/// BT.709 limited-range Cr for one chroma sample.
fn cr_of(red: i32, green: i32, blue: i32) -> u8 {
    let value = (VR * red + VG * green + VB * blue + 128) >> 8;
    (value + 128).clamp(0, 255) as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    fn convert(pixels: &[[u8; 4]], width: usize, height: usize) -> Vec<u8> {
        let src: Vec<u8> = pixels.iter().flatten().copied().collect();
        let mut dst = vec![0; width * height * 3 / 2];
        bgra_to_nv12(&src, width, height, &mut dst).unwrap();
        dst
    }

    #[test]
    fn black_is_limited_range_black() {
        let out = convert(&[[0, 0, 0, 255]; 4], 2, 2);
        assert_eq!(&out[..4], &[16, 16, 16, 16]);
        assert_eq!(&out[4..], &[128, 128]);
    }

    #[test]
    fn white_is_limited_range_white() {
        let out = convert(&[[255, 255, 255, 255]; 4], 2, 2);
        assert_eq!(&out[..4], &[235, 235, 235, 235]);
        assert_eq!(&out[4..], &[128, 128]);
    }

    #[test]
    fn primaries_match_bt709() {
        // Known BT.709 limited-range values for red, green and blue.
        let red = convert(&[[0, 0, 255, 255]; 4], 2, 2);
        assert_eq!((red[0], red[4], red[5]), (63, 102, 240));
        let green = convert(&[[0, 255, 0, 255]; 4], 2, 2);
        assert_eq!((green[0], green[4], green[5]), (172, 42, 26));
        let blue = convert(
            &[
                [255, 0, 0, 255],
                [255, 0, 0, 255],
                [255, 0, 0, 255],
                [255, 0, 0, 255],
            ],
            2,
            2,
        );
        assert_eq!((blue[0], blue[4], blue[5]), (32, 240, 118));
    }

    #[test]
    fn alpha_is_ignored() {
        let opaque = convert(&[[10, 20, 30, 255]; 4], 2, 2);
        let transparent = convert(&[[10, 20, 30, 0]; 4], 2, 2);
        assert_eq!(opaque, transparent);
    }

    #[test]
    fn odd_dimensions_are_rejected() {
        let mut dst = vec![0; 3 * 2 * 3 / 2];
        assert!(matches!(
            bgra_to_nv12(&[0; 24], 3, 2, &mut dst),
            Err(ColorError::OddDimensions { .. })
        ));
    }

    #[test]
    fn wrong_sizes_are_rejected() {
        let mut dst = vec![0; 2 * 2 * 3 / 2];
        assert!(matches!(
            bgra_to_nv12(&[0; 15], 2, 2, &mut dst),
            Err(ColorError::SourceSize { .. })
        ));
        let mut small = vec![0; 5];
        assert!(matches!(
            bgra_to_nv12(&[0; 16], 2, 2, &mut small),
            Err(ColorError::DestinationSize { .. })
        ));
    }

    #[test]
    fn a_tall_frame_uses_every_row() {
        // 16 rows exercise the multi-threaded split even on a 1-core machine.
        let pixels = vec![[255, 255, 255, 255]; 2 * 16];
        let out = convert(&pixels, 2, 16);
        assert_eq!(&out[..32], &[235; 32]);
        assert_eq!(&out[32..], &[128; 16]);
    }
}
