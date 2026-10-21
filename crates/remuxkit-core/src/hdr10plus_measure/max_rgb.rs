use std::ops::Range;

use fearless_simd::{Level, Simd, SimdBase, SimdFrom, dispatch, f64x4};

use super::frame_planes::{Chroma, FramePlanes};
use super::max_lms::{LMS_SAMPLE_STEP, MaxLms, first_sampled_column};
use super::pq::PqEotf;
use super::scene_statistics::{larger_per_channel, units_up};

/// BT.2020's luma weight of red
const KR: f64 = 0.2627;

/// BT.2020's luma weight of blue
const KB: f64 = 0.0593;

/// BT.2020's luma weight of green
const KG: f64 = 1.0 - KR - KB;

/// The share of Cr in R'
pub(super) const R_CR: f64 = 2.0 * (1.0 - KR);

/// The share of Cb subtracted from G'
pub(super) const G_CB: f64 = 2.0 * KB * (1.0 - KB) / KG;

/// The share of Cr subtracted from G'
pub(super) const G_CR: f64 = 2.0 * KR * (1.0 - KR) / KG;

/// The share of Cb in B'
pub(super) const B_CB: f64 = 2.0 * (1.0 - KB);

/// The zero of the interpolated chroma. The interpolation keeps chroma
/// times 16
pub(super) const CHROMA_ZERO: f64 = 512.0 * 16.0;

/// How many codes a 10-bit sample has
pub(super) const TEN_BIT_CODES: u16 = 1 << 10;

/// Where the chroma samples of a 4:2:0 picture sit among its luma samples.
/// The variants are HEVC's `chroma_sample_loc_type` 0 to 5
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum ChromaSiting {
    /// Type 0: on the even columns, halfway between two rows
    Left,
    /// Type 1: halfway between two columns and halfway between two rows
    Center,
    /// Type 2: on the even columns and the even rows
    TopLeft,
    /// Type 3: halfway between two columns, on the even rows
    Top,
    /// Type 4: on the even columns and the odd rows
    BottomLeft,
    /// Type 5: halfway between two columns, on the odd rows
    Bottom,
}

impl ChromaSiting {
    /// The siting ffprobe reports as `chroma_location`. HEVC infers `Left`
    /// for a stream that declares none
    pub(crate) fn from_ffprobe(chroma_location: Option<&str>) -> ChromaSiting {
        match chroma_location {
            Some("center") => ChromaSiting::Center,
            Some("topleft") => ChromaSiting::TopLeft,
            Some("top") => ChromaSiting::Top,
            Some("bottomleft") => ChromaSiting::BottomLeft,
            Some("bottom") => ChromaSiting::Bottom,
            _ => ChromaSiting::Left,
        }
    }

    /// How far chroma sample 0 sits past luma sample 0, across and then
    /// down. The unit is half a luma sample
    pub(super) fn offsets(self) -> (usize, usize) {
        match self {
            ChromaSiting::Left => (0, 1),
            ChromaSiting::Center => (1, 1),
            ChromaSiting::TopLeft => (0, 0),
            ChromaSiting::Top => (1, 0),
            ChromaSiting::BottomLeft => (0, 2),
            ChromaSiting::Bottom => (1, 2),
        }
    }
}

/// The two chroma samples a luma sample lies between in one direction.
/// Their weights are in quarters and add up to 4. `second_weight` is the
/// second sample's weight
#[derive(Debug, Clone, Copy)]
struct ChromaNeighbours {
    first: usize,
    second: usize,
    second_weight: u16,
}

impl ChromaNeighbours {
    /// The neighbours of the luma sample at `position` among `count` chroma
    /// samples. Chroma sample 0 sits `offset` halves of a luma sample past
    /// luma sample 0. A neighbour past an edge is the edge's sample
    fn new(position: usize, offset: usize, count: usize) -> ChromaNeighbours {
        let quarters = 2 * position as isize - offset as isize;
        let first = quarters.div_euclid(4);
        let last = count as isize - 1;

        ChromaNeighbours {
            first: first.clamp(0, last) as usize,
            second: (first + 1).clamp(0, last) as usize,
            second_weight: quarters.rem_euclid(4) as u16,
        }
    }

    /// The sum of `first` and `second`, each times its weight. The sum is 4
    /// times the interpolated value
    fn weighted_sum(self, first: u16, second: u16) -> u16 {
        (4 - self.second_weight) * first + self.second_weight * second
    }
}

/// A row's maxima, and the row's largest R', G' and B'. `max_e`,
/// `max_linear` and `units` hold one value per pixel
pub(crate) struct RowMaxima<'a> {
    /// Each pixel's largest of R', G' and B'
    pub(crate) max_e: &'a [f64],
    /// The linear value of each pixel's largest of R', G' and B'
    pub(crate) max_linear: &'a [f64],
    /// Each pixel's linear value in units of 0.00001, rounded up
    pub(crate) units: &'a [u32],
    /// The largest of L', M' and S' of every `lms_sample_step`th pixel,
    /// from the pixel in column `lms_first_column`
    pub(crate) max_lms_e: &'a [f64],
    /// The column of the first pixel of `max_lms_e`
    pub(crate) lms_first_column: usize,
    /// How many pixels apart the pixels of `max_lms_e` are
    pub(crate) lms_sample_step: usize,
    /// The row's largest R', G' and B'
    pub(crate) largest: [f64; 3],
}

impl RowMaxima<'_> {
    /// The largest of L', M' and S' of the pixel in `column`. `None` when
    /// the pixel is not sampled
    pub(crate) fn max_lms_e_at(&self, column: usize) -> Option<f64> {
        let offset = column.checked_sub(self.lms_first_column)?;
        if !offset.is_multiple_of(self.lms_sample_step) {
            return None;
        }

        self.max_lms_e.get(offset / self.lms_sample_step).copied()
    }
}

/// The code that converts the pixels of a row. The SIMD kernel gives the
/// scalar loop's results bit for bit
#[derive(Debug, Clone, Copy)]
enum RowKernel {
    /// The reference the SIMD kernel is tested against
    #[cfg(test)]
    Scalar,
    /// 4 pixels at a time, on the instructions of the level
    Simd(Level),
}

/// The conversion of a decoded 4:2:0 frame's 10-bit codes into R', G' and
/// B'. A frame holds the Y' plane, then the Cb plane, then the Cr plane.
/// Each sample is two bytes, little-endian
pub(crate) struct YcbcrToRgb {
    width: usize,
    height: usize,
    siting: ChromaSiting,
    /// The Y' of each luma code
    luma_of_code: Vec<f64>,
    /// The size in Cb or Cr of one unit of the interpolated chroma
    chroma_scale: f64,
    kernel: RowKernel,
}

/// A row's samples: each luma sample's two bytes, and the chroma at each
/// luma sample, times 16
struct RowPixels<'a> {
    luma: &'a [[u8; 2]],
    cb: &'a [u16],
    cr: &'a [u16],
    /// The first column the L1 average samples
    lms_first_column: usize,
}

/// A row's pixels as `each_row` converts them, kept from row to row
struct ConvertedRow {
    max_e: Vec<f64>,
    max_linear: Vec<f64>,
    units: Vec<u32>,
    max_lms_e: Vec<f64>,
    /// The R', G' and B' of each pixel the SIMD kernel samples, before their
    /// L', M' and S' are worked out
    sampled_rgb: [Vec<f64>; 3],
}

impl ConvertedRow {
    /// The buffers for rows of `width` pixels
    fn new(width: usize) -> ConvertedRow {
        let sampled = width.div_ceil(LMS_SAMPLE_STEP);

        ConvertedRow {
            max_e: vec![0.0; width],
            max_linear: vec![0.0; width],
            units: vec![0; width],
            max_lms_e: Vec::with_capacity(sampled),
            sampled_rgb: std::array::from_fn(|_| Vec::with_capacity(sampled)),
        }
    }

    /// Empties the samples of the row before
    fn clear_samples(&mut self) {
        self.max_lms_e.clear();
        for sampled in &mut self.sampled_rgb {
            sampled.clear();
        }
    }
}

impl YcbcrToRgb {
    /// The conversion of a picture of `width` by `height` luma samples.
    /// `full_range` is false for a limited range picture. A limited range
    /// picture has its black at code 64 and its white at 940
    pub(crate) fn new(
        width: usize,
        height: usize,
        full_range: bool,
        siting: ChromaSiting,
    ) -> YcbcrToRgb {
        let (luma_black, luma_span, chroma_span) = if full_range {
            (0.0, 1023.0, 1023.0)
        } else {
            (64.0, 876.0, 896.0)
        };
        let luma_of_code =
            (0..TEN_BIT_CODES).map(|code| (f64::from(code) - luma_black) / luma_span);

        YcbcrToRgb {
            width,
            height,
            siting,
            luma_of_code: luma_of_code.collect(),
            chroma_scale: 1.0 / (16.0 * chroma_span),
            kernel: RowKernel::Simd(Level::new()),
        }
    }

    /// The conversion with `kernel` in place of the CPU's best SIMD level
    #[cfg(test)]
    fn with_kernel(self, kernel: RowKernel) -> YcbcrToRgb {
        YcbcrToRgb { kernel, ..self }
    }

    pub(super) fn chroma_width(&self) -> usize {
        self.width.div_ceil(2)
    }

    pub(super) fn chroma_height(&self) -> usize {
        self.height.div_ceil(2)
    }

    /// The Y' of each luma code
    pub(super) fn luma_of_code(&self) -> &[f64] {
        &self.luma_of_code
    }

    /// The size in Cb or Cr of one unit of the interpolated chroma. The
    /// interpolated chroma is 16 times the chroma
    pub(super) fn chroma_scale(&self) -> f64 {
        self.chroma_scale
    }

    pub(super) fn siting(&self) -> ChromaSiting {
        self.siting
    }

    /// Converts the pixels of `rows` in `frame` to R', G' and B', a row at a
    /// time. Each value is clipped to [0, 1]. `eotf` makes each pixel's
    /// largest E' linear. `lms` takes the linear R, G and B of every
    /// `LMS_SAMPLE_STEP`th pixel of each row to L', M' and S'.
    /// `first_sampled_column` gives a row's first sampled pixel. `row` is
    /// called once per row with the row's maxima.
    ///
    /// A whole row is converted before `row` is called. A loop with no call
    /// in it runs about twice as fast as one call per pixel
    pub(crate) fn each_row(
        &self,
        frame: &FramePlanes<'_>,
        rows: Range<usize>,
        eotf: &PqEotf,
        lms: &MaxLms,
        mut row: impl FnMut(&RowMaxima<'_>),
    ) {
        debug_assert_eq!(frame.size, (self.width, self.height));
        let mut blend = vec![0; self.chroma_width()];
        let mut cb_row = vec![0; self.width];
        let mut cr_row = vec![0; self.width];
        let mut converted = ConvertedRow::new(self.width);
        let mut luma_scratch = Vec::new();
        let mut chroma_rows = [Vec::new(), Vec::new()];

        for row_index in rows {
            for (chroma, out) in [(Chroma::Cb, &mut cb_row), (Chroma::Cr, &mut cr_row)] {
                let scratch = &mut chroma_rows;
                self.interpolate_chroma_row(frame, chroma, row_index, scratch, &mut blend, out);
            }

            let pixels = RowPixels {
                luma: frame.luma_row(row_index, &mut luma_scratch),
                cb: &cb_row,
                cr: &cr_row,
                lms_first_column: first_sampled_column(row_index),
            };
            converted.clear_samples();
            let largest = match self.kernel {
                #[cfg(test)]
                RowKernel::Scalar => {
                    self.convert_columns(&pixels, 0..self.width, eotf, lms, &mut converted)
                }
                RowKernel::Simd(level) => dispatch!(level, simd => {
                    self.convert_row_simd(simd, &pixels, eotf, lms, &mut converted)
                }),
            };

            row(&RowMaxima {
                max_e: &converted.max_e,
                max_linear: &converted.max_linear,
                units: &converted.units,
                max_lms_e: &converted.max_lms_e,
                lms_first_column: pixels.lms_first_column,
                lms_sample_step: LMS_SAMPLE_STEP,
                largest,
            });
        }
    }

    /// Converts the pixels of `columns` into `converted`. Returns their
    /// largest R', G' and B'. The largest L', M' and S' of each sampled
    /// pixel goes on the end of `converted.max_lms_e`
    #[expect(
        clippy::manual_clamp,
        reason = "clamp keeps a NaN, and that makes the conversion 8 % slower"
    )]
    fn convert_columns(
        &self,
        pixels: &RowPixels<'_>,
        columns: Range<usize>,
        eotf: &PqEotf,
        lms: &MaxLms,
        converted: &mut ConvertedRow,
    ) -> [f64; 3] {
        let ConvertedRow {
            max_e,
            max_linear,
            units,
            max_lms_e,
            ..
        } = converted;
        let samples = (pixels.luma[columns.clone()].iter())
            .zip(&pixels.cb[columns.clone()])
            .zip(&pixels.cr[columns.clone()]);
        let outputs = (max_e[columns.clone()].iter_mut())
            .zip(&mut max_linear[columns.clone()])
            .zip(&mut units[columns.clone()]);
        let mut largest = [0.0_f64; 3];
        for (column, (((&luma, &cb), &cr), ((out_e, out_linear), out_units))) in
            columns.zip(samples.zip(outputs))
        {
            let y = self.luma_of_code[usize::from(sample_code(luma))];
            let cb = (f64::from(cb) - CHROMA_ZERO) * self.chroma_scale;
            let cr = (f64::from(cr) - CHROMA_ZERO) * self.chroma_scale;
            let r = (y + R_CR * cr).max(0.0).min(1.0);
            let g = (y - G_CB * cb - G_CR * cr).max(0.0).min(1.0);
            let b = (y + B_CB * cb).max(0.0).min(1.0);
            largest = larger_per_channel(largest, [r, g, b]);
            *out_e = r.max(g).max(b);
            // the EOTF rises, so the linear largest E' is the largest
            // linear value
            *out_linear = eotf.linear(*out_e);
            *out_units = units_up(*out_linear);
            if column % LMS_SAMPLE_STEP == pixels.lms_first_column {
                max_lms_e.push(lms.max_lms_e([r, g, b].map(|e| eotf.linear(e))));
            }
        }

        largest
    }

    /// Converts a row's pixels into `converted` 4 at a time, on the SIMD
    /// level of `simd`. Returns their largest R', G' and B'. Its results are
    /// `convert_columns`'s bit for bit: the same operations in the same
    /// order, and no fused multiply-add. Each group of 4 pixels holds one
    /// sampled pixel. The sampled pixels' L', M' and S' are worked out after
    /// the groups, 4 at a time. The columns past the last group go through
    /// `convert_columns`.
    ///
    /// No closure here holds a SIMD operation. A closure does not take the
    /// target features of `dispatch!`, so its operations are called, not
    /// inlined
    #[inline(always)]
    fn convert_row_simd<S: Simd>(
        &self,
        simd: S,
        pixels: &RowPixels<'_>,
        eotf: &PqEotf,
        lms: &MaxLms,
        converted: &mut ConvertedRow,
    ) -> [f64; 3] {
        // each group of 4 pixels holds one sampled pixel
        const { assert!(LMS_SAMPLE_STEP == 4) };
        let width = pixels.luma.len();
        let tail_start = width / 4 * 4;
        let (zero, one) = (f64x4::splat(simd, 0.0), f64x4::splat(simd, 1.0));
        let sampled_lane = pixels.lms_first_column;

        let ConvertedRow {
            max_e,
            max_linear,
            units,
            max_lms_e,
            sampled_rgb,
        } = &mut *converted;
        let [sampled_r, sampled_g, sampled_b] = sampled_rgb;
        let samples = (pixels.luma.as_chunks::<4>().0.iter())
            .zip(pixels.cb.as_chunks::<4>().0)
            .zip(pixels.cr.as_chunks::<4>().0);
        let outputs = (max_e.as_chunks_mut::<4>().0.iter_mut())
            .zip(max_linear.as_chunks_mut::<4>().0)
            .zip(units.as_chunks_mut::<4>().0);
        let (mut largest_r, mut largest_g, mut largest_b) = (zero, zero, zero);
        for (((luma, cb), cr), ((out_e, out_linear), out_units)) in samples.zip(outputs) {
            let y = luma.map(|sample| self.luma_of_code[usize::from(sample_code(sample))]);
            let y = f64x4::simd_from(simd, y);
            let cb = (f64x4::simd_from(simd, cb.map(f64::from)) - CHROMA_ZERO) * self.chroma_scale;
            let cr = (f64x4::simd_from(simd, cr.map(f64::from)) - CHROMA_ZERO) * self.chroma_scale;
            let r = (y + cr * R_CR).max(zero).min(one);
            let g = (y - cb * G_CB - cr * G_CR).max(zero).min(one);
            let b = (y + cb * B_CB).max(zero).min(one);
            largest_r = largest_r.max(r);
            largest_g = largest_g.max(g);
            largest_b = largest_b.max(b);

            let e = r.max(g).max(b);
            let linear = eotf.linear_x4(e);
            e.store_slice(out_e);
            linear.store_slice(out_linear);
            *out_units = <[f64; 4]>::from(linear).map(units_up);
            sampled_r.push(r[sampled_lane]);
            sampled_g.push(g[sampled_lane]);
            sampled_b.push(b[sampled_lane]);
        }

        let (r_fours, r_rest) = sampled_r.as_chunks::<4>();
        let (g_fours, g_rest) = sampled_g.as_chunks::<4>();
        let (b_fours, b_rest) = sampled_b.as_chunks::<4>();
        for ((&r, &g), &b) in r_fours.iter().zip(g_fours).zip(b_fours) {
            let r = eotf.linear_x4(f64x4::simd_from(simd, r));
            let g = eotf.linear_x4(f64x4::simd_from(simd, g));
            let b = eotf.linear_x4(f64x4::simd_from(simd, b));
            max_lms_e.extend_from_slice(&<[f64; 4]>::from(lms.max_lms_e_x4([r, g, b])));
        }

        for ((&r, &g), &b) in r_rest.iter().zip(g_rest).zip(b_rest) {
            max_lms_e.push(lms.max_lms_e([r, g, b].map(|e| eotf.linear(e))));
        }

        let groups_largest = [largest_r, largest_g, largest_b]
            .map(|largest| <[f64; 4]>::from(largest).into_iter().fold(0.0, f64::max));
        let tail_largest = self.convert_columns(pixels, tail_start..width, eotf, lms, converted);

        larger_per_channel(groups_largest, tail_largest)
    }

    /// Writes the `chroma` of `frame` at each luma sample of `row` into
    /// `out`. The chroma is kept times 16. `rows` is scratch space for the
    /// two chroma rows. `blend` is scratch space for their weighted sum
    fn interpolate_chroma_row(
        &self,
        frame: &FramePlanes<'_>,
        chroma: Chroma,
        row: usize,
        rows: &mut [Vec<[u8; 2]>; 2],
        blend: &mut [u16],
        out: &mut [u16],
    ) {
        let (across, down) = self.siting.offsets();
        let row_neighbours = ChromaNeighbours::new(row, down, self.chroma_height());
        let [first_scratch, second_scratch] = rows;
        let first_row = frame.chroma_row(chroma, row_neighbours.first, first_scratch);
        let second_row = frame.chroma_row(chroma, row_neighbours.second, second_scratch);
        for ((blended, &first), &second) in blend.iter_mut().zip(first_row).zip(second_row) {
            *blended = row_neighbours.weighted_sum(sample_code(first), sample_code(second));
        }

        interpolate_chroma_columns(blend, across, out);
    }
}

/// Writes the chroma of `blend` at each luma column into `out`. Each value
/// is 4 times the interpolated chroma. Chroma sample `k` sits `across`
/// halves of a luma column past luma column `2k`. `across` is 0 or 1. A
/// neighbour past an edge is the edge's sample. The columns away from the
/// edges are written by a loop with no clamp. That loop vectorizes
fn interpolate_chroma_columns(blend: &[u16], across: usize, out: &mut [u16]) {
    let last = blend.len() - 1;
    let at = |k: usize| blend[k.min(last)];
    // the chroma at luma columns 2k and 2k + 1
    let pair_at = |k: usize| match across {
        0 => [4 * at(k), 2 * at(k) + 2 * at(k + 1)],
        1 => [at(k.saturating_sub(1)) + 3 * at(k), 3 * at(k) + at(k + 1)],
        _ => unreachable!("chroma sits at most half a column across"),
    };
    let (pairs, odd_column) = out.as_chunks_mut::<2>();
    let count = pairs.len();
    // the pairs from 1 up to `inner_end` have both neighbours in the row
    let inner_end = count.min(last);
    if inner_end > 1 {
        let inner = pairs[1..inner_end].iter_mut();
        let neighbours = blend.iter().zip(&blend[1..]).zip(&blend[2..]);
        match across {
            0 => {
                for (pair, ((_, &here), &next)) in inner.zip(neighbours) {
                    *pair = [4 * here, 2 * here + 2 * next];
                }
            }
            1 => {
                for (pair, ((&before, &here), &next)) in inner.zip(neighbours) {
                    *pair = [before + 3 * here, 3 * here + next];
                }
            }
            _ => unreachable!("chroma sits at most half a column across"),
        }
    }

    // pair 0 and, for an even width, the last pair go through the clamp
    for k in (0..count.min(1)).chain(inner_end.max(1)..count) {
        pairs[k] = pair_at(k);
    }

    if let [column] = odd_column {
        *column = pair_at(count)[0];
    }
}

/// The 10-bit code of a sample's two bytes. Dropping the top six bits keeps
/// the code inside the luma table
pub(super) fn sample_code(sample: [u8; 2]) -> u16 {
    u16::from_le_bytes(sample) & (TEN_BIT_CODES - 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hdr10plus_measure::frame_planes::PlaneLayout;
    use crate::raw_frames::frame_len;

    const SITINGS: [ChromaSiting; 6] = [
        ChromaSiting::Left,
        ChromaSiting::Center,
        ChromaSiting::TopLeft,
        ChromaSiting::Top,
        ChromaSiting::BottomLeft,
        ChromaSiting::Bottom,
    ];

    /// A row's maxima as bits, to compare them exactly
    #[derive(Debug, PartialEq)]
    struct RowBits {
        max_e: Vec<u64>,
        max_linear: Vec<u64>,
        units: Vec<u32>,
        max_lms_e: Vec<u64>,
        largest: [u64; 3],
    }

    impl RowBits {
        fn of(row: &RowMaxima<'_>) -> RowBits {
            let bits = |values: &[f64]| values.iter().map(|v| v.to_bits()).collect();

            RowBits {
                max_e: bits(row.max_e),
                max_linear: bits(row.max_linear),
                units: row.units.to_vec(),
                max_lms_e: bits(row.max_lms_e),
                largest: row.largest.map(f64::to_bits),
            }
        }
    }

    /// The bytes of a plane whose samples are `codes`
    fn plane_bytes(codes: &[u16]) -> Vec<u8> {
        codes.iter().flat_map(|code| code.to_le_bytes()).collect()
    }

    /// A frame of `to_rgb` in which every Y' sample is `y`, every Cb sample
    /// `cb` and every Cr sample `cr`
    fn uniform_frame(to_rgb: &YcbcrToRgb, [y, cb, cr]: [u16; 3]) -> Vec<u8> {
        let luma = to_rgb.width * to_rgb.height;
        let chroma = to_rgb.chroma_width() * to_rgb.chroma_height();
        let codes = [vec![y; luma], vec![cb; chroma], vec![cr; chroma]].concat();
        let frame = plane_bytes(&codes);
        assert_eq!(frame.len(), frame_len(to_rgb.width, to_rgb.height));

        frame
    }

    /// A frame of `to_rgb`'s size whose Cb plane is `plane` and whose
    /// other planes are empty
    fn cb_alone<'a>(to_rgb: &YcbcrToRgb, plane: &'a [u8]) -> FramePlanes<'a> {
        FramePlanes {
            layout: PlaneLayout::Planar,
            size: (to_rgb.width, to_rgb.height),
            planes: [&[], plane, &[]],
            strides: [0, 2 * to_rgb.chroma_width(), 0],
        }
    }

    /// The linear maxRGB of each pixel of `frame`
    fn max_rgb(to_rgb: &YcbcrToRgb, frame: &[u8]) -> Vec<f64> {
        let mut values = Vec::new();
        let (eotf, lms) = (PqEotf::new(), MaxLms::new());
        let frame = FramePlanes::packed(frame, (to_rgb.width, to_rgb.height));
        to_rgb.each_row(&frame, 0..to_rgb.height, &eotf, &lms, |row| {
            values.extend_from_slice(row.max_linear);
        });

        values
    }

    #[test]
    fn limited_range_codes_give_their_linear_values() {
        let to_rgb = YcbcrToRgb::new(2, 2, false, ChromaSiting::TopLeft);
        // in units of 0.00001, worked to 50 digits
        let vectors = [
            ([64, 512, 512], 0.0),
            ([940, 512, 512], 100_000.0),
            ([509, 512, 512], 999.127_984_894_438_4),
            ([769, 512, 512], 16_250.587_938_950_11),
            // R' is 1.2, clipped to 1
            ([700, 300, 800], 100_000.0),
        ];

        for (codes, units) in vectors {
            for value in max_rgb(&to_rgb, &uniform_frame(&to_rgb, codes)) {
                assert!((value * 1e5 - units).abs() < 1e-6, "{codes:?}: {value}");
            }
        }
    }

    #[test]
    fn the_greys_of_st_2094_40s_example_give_its_linear_values() {
        let to_rgb = YcbcrToRgb::new(2, 2, true, ChromaSiting::TopLeft);
        // ST 2094-40 rounds the middle grey to 0.1008 in 4.6
        let greys = [(0, 0.0), (0x302, 0.100_793_015_831_440_3), (0x3FF, 1.0)];

        for (code, linear) in greys {
            for value in max_rgb(&to_rgb, &uniform_frame(&to_rgb, [code, 512, 512])) {
                assert!((value - linear).abs() < 1e-12, "{code}: {value}");
            }
        }
    }

    #[test]
    fn each_siting_weights_its_neighbours_bilinearly() {
        // a chroma impulse of 100 codes at chroma column 2, row 3
        let (width, height, column, row, impulse) = (12, 12, 2, 3, 100);
        // The bilinear weight in quarters of chroma sample `place`, seen
        // from luma sample `position`. Chroma sample 0 sits `offset` halves
        // of a luma sample past luma sample 0
        let weight = |position: usize, place: usize, offset: usize| {
            let distance = (2 * position).abs_diff(4 * place + offset);
            4_usize.saturating_sub(distance) as u16
        };

        for siting in SITINGS {
            let to_rgb = YcbcrToRgb::new(width, height, false, siting);
            let chroma_width = to_rgb.chroma_width();
            let mut plane = vec![512_u16; chroma_width * to_rgb.chroma_height()];
            plane[row * chroma_width + column] += impulse;
            let plane = plane_bytes(&plane);
            let (across, down) = siting.offsets();
            let (mut rows, mut blend) = (Default::default(), vec![0; chroma_width]);
            let mut out = vec![0; width];
            let mut responses = Vec::new();
            let frame = cb_alone(&to_rgb, &plane);

            for y in 0..height {
                let cb = Chroma::Cb;
                to_rgb.interpolate_chroma_row(&frame, cb, y, &mut rows, &mut blend, &mut out);
                for (x, &chroma) in out.iter().enumerate() {
                    let share = weight(x, column, across) * weight(y, row, down);
                    assert_eq!(chroma, 16 * 512 + impulse * share, "{siting:?} at {x},{y}");
                    responses.push(share);
                }
            }

            if siting == ChromaSiting::Center {
                responses.retain(|&share| share > 0);
                responses.sort_unstable();
                responses.dedup();
                assert_eq!(responses, [1, 3, 9], "the centre is weighted in sixteenths");
            }
        }
    }

    #[test]
    fn an_odd_sized_frame_converts_each_pixel_by_its_neighbours() {
        let (width, height) = (5, 3);
        let siting = ChromaSiting::Center;
        let to_rgb = YcbcrToRgb::new(width, height, false, siting);
        let (chroma_width, chroma_height) = (to_rgb.chroma_width(), to_rgb.chroma_height());
        let chroma_len = chroma_width * chroma_height;
        let luma: Vec<u16> = (0..width * height).map(|i| 200 + 41 * i as u16).collect();
        let cb: Vec<u16> = (0..chroma_len).map(|i| 380 + 53 * i as u16).collect();
        let cr: Vec<u16> = (0..chroma_len).map(|i| 640 - 47 * i as u16).collect();
        let frame = plane_bytes(&[&luma[..], &cb[..], &cr[..]].concat());
        // where chroma sample 0 sits, in luma samples
        let (across, down) = siting.offsets();
        let (across, down) = (across as f64 / 2.0, down as f64 / 2.0);
        // The chroma of `plane` at luma sample `x`, `y`, interpolated in
        // f64. A sample past an edge is the edge sample
        let chroma = |plane: &[u16], x: usize, y: usize| {
            let between = |position: usize, offset: f64, count: usize| {
                let place = (position as f64 - offset) / 2.0;
                let first = place.floor();
                let index = |i: f64| (i.max(0.0) as usize).min(count - 1);
                (index(first), index(first + 1.0), place - first)
            };
            let (left, right, tx) = between(x, across, chroma_width);
            let (top, bottom, ty) = between(y, down, chroma_height);
            let sample = |column: usize, row: usize| f64::from(plane[row * chroma_width + column]);
            let row_value = |row| (1.0 - tx) * sample(left, row) + tx * sample(right, row);
            (1.0 - ty) * row_value(top) + ty * row_value(bottom)
        };
        let mut expected = Vec::new();
        for y in 0..height {
            for x in 0..width {
                let luma_value = (f64::from(luma[y * width + x]) - 64.0) / 876.0;
                let cb_value = (chroma(&cb, x, y) - 512.0) / 896.0;
                let cr_value = (chroma(&cr, x, y) - 512.0) / 896.0;
                let rgb = [
                    luma_value + R_CR * cr_value,
                    luma_value - G_CB * cb_value - G_CR * cr_value,
                    luma_value + B_CB * cb_value,
                ];
                expected.push(rgb.map(|v| v.clamp(0.0, 1.0)));
            }
        }

        let (eotf, lms) = (PqEotf::new(), MaxLms::new());
        let (mut converted, mut sampled) = (Vec::new(), Vec::new());
        let mut y = 0;
        let frame = FramePlanes::packed(&frame, (width, height));
        to_rgb.each_row(&frame, 0..height, &eotf, &lms, |row| {
            converted.extend_from_slice(row.max_e);
            let sample_at = |x| row.max_lms_e_at(x).map(|max_lms_e| (x, y, max_lms_e));
            sampled.extend((0..width).filter_map(sample_at));
            y += 1;
        });
        assert_eq!(converted.len(), expected.len());
        for (pixel, (&max_e, &rgb)) in converted.iter().zip(&expected).enumerate() {
            let want = rgb.into_iter().fold(0.0, f64::max);
            assert!(
                (max_e - want).abs() < 1e-12,
                "pixel {pixel}: {max_e} against {want}"
            );
        }

        // every 4th pixel, from columns 0, 1 and 3 of rows 0, 1 and 2
        let positions: Vec<(usize, usize)> = sampled.iter().map(|&(x, y, _)| (x, y)).collect();
        assert_eq!(positions, [(0, 0), (4, 0), (1, 1), (3, 2)]);
        for (x, y, max_lms_e) in sampled {
            let want = lms.max_lms_e(expected[y * width + x].map(|e| eotf.linear(e)));
            assert!((max_lms_e - want).abs() < 1e-9, "pixel {x},{y}");
        }
    }

    #[test]
    fn each_luma_column_takes_the_chroma_of_its_two_neighbours() {
        for width in 1_usize..=19 {
            let chroma_width = width.div_ceil(2);
            let blend: Vec<u16> = (0..chroma_width).map(|k| 1_000 + 337 * k as u16).collect();
            for across in [0, 1] {
                let mut out = vec![0; width];
                interpolate_chroma_columns(&blend, across, &mut out);
                let expected: Vec<u16> = (0..width)
                    .map(|column| {
                        let neighbours = ChromaNeighbours::new(column, across, chroma_width);
                        neighbours.weighted_sum(blend[neighbours.first], blend[neighbours.second])
                    })
                    .collect();
                assert_eq!(out, expected, "width {width}, across {across}");
            }
        }
    }

    #[test]
    fn each_simd_level_converts_a_row_bit_for_bit_as_the_scalar_loop_does() {
        let (eotf, lms) = (PqEotf::new(), MaxLms::new());
        // xorshift, for samples anywhere in 16 bits: junk in the top six
        // bits, and codes past white that clip
        let mut state = 0x2545_f491_4f6c_dd1d_u64;
        let mut next_sample = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u16
        };
        // 71 holds 17 sampled pixels, 4 groups of 4 and one more, then a
        // tail of 3 columns
        let sizes = [
            (1, 1),
            (3, 2),
            (4, 4),
            (5, 3),
            (8, 2),
            (9, 9),
            (71, 6),
            (130, 4),
        ];

        for (width, height) in sizes {
            let samples = frame_len(width, height) / 2;
            let frame = plane_bytes(&(0..samples).map(|_| next_sample()).collect::<Vec<_>>());
            for siting in SITINGS {
                for full_range in [false, true] {
                    let converted_rows = |kernel| {
                        let to_rgb =
                            YcbcrToRgb::new(width, height, full_range, siting).with_kernel(kernel);
                        let mut rows = Vec::new();
                        let frame = FramePlanes::packed(&frame, (width, height));
                        to_rgb.each_row(&frame, 0..height, &eotf, &lms, |row| {
                            rows.push(RowBits::of(row));
                        });
                        rows
                    };
                    let scalar = converted_rows(RowKernel::Scalar);
                    for level in crate::testing::simd_levels() {
                        let simd = converted_rows(RowKernel::Simd(level));
                        for (index, (simd, scalar)) in simd.iter().zip(&scalar).enumerate() {
                            assert_eq!(
                                simd, scalar,
                                "row {index}, {width}x{height} {siting:?} full {full_range} {level:?}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn a_sample_past_an_edge_is_the_edge_sample() {
        let to_rgb = YcbcrToRgb::new(4, 4, false, ChromaSiting::Center);
        let plane = plane_bytes(&[500, 600, 700, 800]);
        let frame = cb_alone(&to_rgb, &plane);
        let (mut rows, mut blend) = (Default::default(), vec![0; 2]);
        let mut out = vec![0; 4];

        to_rgb.interpolate_chroma_row(&frame, Chroma::Cb, 0, &mut rows, &mut blend, &mut out);
        assert_eq!(out[0], 16 * 500);
        to_rgb.interpolate_chroma_row(&frame, Chroma::Cb, 3, &mut rows, &mut blend, &mut out);
        assert_eq!(out[3], 16 * 800);
    }

    #[test]
    fn a_siting_comes_from_ffprobes_name() {
        let siting = |name| ChromaSiting::from_ffprobe(name);

        assert_eq!(siting(Some("topleft")), ChromaSiting::TopLeft);
        assert_eq!(siting(Some("center")), ChromaSiting::Center);
        assert_eq!(siting(Some("left")), ChromaSiting::Left);
        assert_eq!(siting(Some("unspecified")), ChromaSiting::Left);
        assert_eq!(siting(None), ChromaSiting::Left);
    }
}
