use std::ops::Range;

/// BT.2020's luma weight of red
const KR: f64 = 0.2627;

/// BT.2020's luma weight of blue
const KB: f64 = 0.0593;

/// BT.2020's luma weight of green
const KG: f64 = 1.0 - KR - KB;

/// The share of Cr in R'
const R_CR: f64 = 2.0 * (1.0 - KR);

/// The share of Cb subtracted from G'
const G_CB: f64 = 2.0 * KB * (1.0 - KB) / KG;

/// The share of Cr subtracted from G'
const G_CR: f64 = 2.0 * KR * (1.0 - KR) / KG;

/// The share of Cb in B'
const B_CB: f64 = 2.0 * (1.0 - KB);

/// The zero of the interpolated chroma. The interpolation keeps chroma
/// times 16
const CHROMA_ZERO: f64 = 512.0 * 16.0;

/// How many codes a 10-bit sample has
pub(super) const TEN_BIT_CODES: u16 = 1 << 10;

/// ST 2084's m1
const M1: f64 = 2610.0 / 16384.0;

/// ST 2084's m2
const M2: f64 = 2523.0 / 4096.0 * 128.0;

/// ST 2084's c1
const C1: f64 = 3424.0 / 4096.0;

/// ST 2084's c2
const C2: f64 = 2413.0 / 4096.0 * 32.0;

/// ST 2084's c3
const C3: f64 = 2392.0 / 4096.0 * 32.0;

/// How many steps of equal width the EOTF's table splits [0, 1] into
const EOTF_STEPS: usize = 4096;

/// Where the chroma samples of a 4:2:0 picture sit among its luma samples.
/// The variants are HEVC's `chroma_sample_loc_type` 0 to 5
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
    fn offsets(self) -> (usize, usize) {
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
    /// The chroma neighbours of each luma column
    column_neighbours: Vec<ChromaNeighbours>,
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
        let (across, _) = siting.offsets();
        let chroma_width = width.div_ceil(2);
        let column_neighbours =
            (0..width).map(|column| ChromaNeighbours::new(column, across, chroma_width));

        YcbcrToRgb {
            width,
            height,
            siting,
            luma_of_code: luma_of_code.collect(),
            chroma_scale: 1.0 / (16.0 * chroma_span),
            column_neighbours: column_neighbours.collect(),
        }
    }

    /// How many bytes the luma plane of a frame takes. A frame starts with
    /// it
    pub(crate) fn luma_plane_len(&self) -> usize {
        2 * self.width * self.height
    }

    fn chroma_plane_len(&self) -> usize {
        2 * self.chroma_width() * self.chroma_height()
    }

    fn chroma_width(&self) -> usize {
        self.width.div_ceil(2)
    }

    fn chroma_height(&self) -> usize {
        self.height.div_ceil(2)
    }

    /// Converts the pixels of `rows` in `frame` to R', G' and B', a row at a
    /// time. Each value is clipped to [0, 1]. `row` is called once per row.
    /// Its first argument holds each pixel's largest of the three. Its
    /// second is the row's largest R', G' and B'.
    ///
    /// A whole row is converted before `row` is called. A loop with no call
    /// in it runs about twice as fast as one call per pixel
    #[expect(
        clippy::manual_clamp,
        reason = "clamp keeps a NaN, and that makes the conversion 8 % slower"
    )]
    pub(crate) fn each_row(
        &self,
        frame: &[u8],
        rows: Range<usize>,
        mut row: impl FnMut(&[f64], [f64; 3]),
    ) {
        let chroma_len = self.chroma_plane_len();
        let (luma_plane, chroma_planes) = frame.split_at(self.luma_plane_len());
        let (cb_plane, cr_plane) = chroma_planes[..2 * chroma_len].split_at(chroma_len);
        let mut blend = vec![0; self.chroma_width()];
        let mut cb_row = vec![0; self.width];
        let mut cr_row = vec![0; self.width];
        let mut max_e = vec![0.0; self.width];

        for row_index in rows {
            self.interpolate_chroma_row(cb_plane, row_index, &mut blend, &mut cb_row);
            self.interpolate_chroma_row(cr_plane, row_index, &mut blend, &mut cr_row);
            let luma_row = &luma_plane[2 * row_index * self.width..][..2 * self.width];
            let (luma_row, _) = luma_row.as_chunks();
            let mut largest = [0.0_f64; 3];
            let pixels = luma_row.iter().zip(&cb_row).zip(&cr_row).zip(&mut max_e);
            for (((&luma, &cb), &cr), pixel_max_e) in pixels {
                let y = self.luma_of_code[usize::from(sample_code(luma))];
                let cb = (f64::from(cb) - CHROMA_ZERO) * self.chroma_scale;
                let cr = (f64::from(cr) - CHROMA_ZERO) * self.chroma_scale;
                let r = (y + R_CR * cr).max(0.0).min(1.0);
                let g = (y - G_CB * cb - G_CR * cr).max(0.0).min(1.0);
                let b = (y + B_CB * cb).max(0.0).min(1.0);
                largest = super::scene_statistics::larger_per_channel(largest, [r, g, b]);
                *pixel_max_e = r.max(g).max(b);
            }

            row(&max_e, largest);
        }
    }

    /// Writes the chroma of `plane` at each luma sample of `row` into `out`.
    /// The chroma is kept times 16. `blend` is scratch space for the
    /// weighted sum of the two chroma rows
    fn interpolate_chroma_row(&self, plane: &[u8], row: usize, blend: &mut [u16], out: &mut [u16]) {
        let (_, down) = self.siting.offsets();
        let row_neighbours = ChromaNeighbours::new(row, down, self.chroma_height());
        let row_len = 2 * self.chroma_width();
        let (first_row, _) = plane[row_neighbours.first * row_len..][..row_len].as_chunks();
        let (second_row, _) = plane[row_neighbours.second * row_len..][..row_len].as_chunks();
        for ((blended, &first), &second) in blend.iter_mut().zip(first_row).zip(second_row) {
            *blended = row_neighbours.weighted_sum(sample_code(first), sample_code(second));
        }

        for (chroma, column) in out.iter_mut().zip(&self.column_neighbours) {
            *chroma = column.weighted_sum(blend[column.first], blend[column.second]);
        }
    }
}

/// The 10-bit code of a sample's two bytes. Dropping the top six bits keeps
/// the code inside the luma table
fn sample_code(sample: [u8; 2]) -> u16 {
    u16::from_le_bytes(sample) & (TEN_BIT_CODES - 1)
}

/// ST 2084's EOTF over [0, 1], as a cubic Hermite table of exact values
/// and slopes. Its largest error is under 2e-12
pub(crate) struct PqEotf {
    /// The cubic of each step, in powers of how far into the step `e` is.
    /// The step's value at its start comes first. Then come the factors of
    /// the first, second and third power
    steps: Vec<[f64; 4]>,
    /// The E' up to which the EOTF is 0. Below it, the table's cubic is a
    /// few 1e-15 off 0. A statistic rounded up would be one unit too high
    black: f64,
}

impl PqEotf {
    pub(crate) fn new() -> PqEotf {
        let step = 1.0 / EOTF_STEPS as f64;
        // the value and the slope over one step at each node
        let node = |index: usize| {
            let e = index as f64 * step;
            (pq_eotf(e), pq_eotf_slope(e) * step)
        };
        let cubic = |index: usize| {
            let ((value, slope), (next_value, next_slope)) = (node(index), node(index + 1));
            [
                value,
                slope,
                3.0 * (next_value - value) - 2.0 * slope - next_slope,
                2.0 * (value - next_value) + slope + next_slope,
            ]
        };

        PqEotf {
            steps: (0..EOTF_STEPS).map(cubic).collect(),
            black: C1.powf(M2),
        }
    }

    /// The linear value of `e`. `e` lies in [0, 1]. A linear value of 1 is
    /// 10 000 cd/m²
    pub(crate) fn linear(&self, e: f64) -> f64 {
        if e <= self.black {
            return 0.0;
        }

        let x = e * EOTF_STEPS as f64;
        let index = (x as usize).min(EOTF_STEPS - 1);
        let t = x - index as f64;
        let [value, first, second, third] = self.steps[index];

        value + t * (first + t * (second + t * third))
    }
}

/// ST 2084's EOTF of `e`. `e` lies in [0, 1]. A linear value of 1 is
/// 10 000 cd/m²
fn pq_eotf(e: f64) -> f64 {
    let p = e.powf(1.0 / M2);

    ((p - C1).max(0.0) / (C2 - C3 * p)).powf(1.0 / M1)
}

/// The slope of `pq_eotf` at `e`. It is 0 where the EOTF is 0
fn pq_eotf_slope(e: f64) -> f64 {
    let p = e.powf(1.0 / M2);
    if p <= C1 {
        return 0.0;
    }

    let ratio = (p - C1) / (C2 - C3 * p);
    let ratio_slope = (C2 - C1 * C3) / (C2 - C3 * p).powi(2);
    let p_slope = e.powf(1.0 / M2 - 1.0) / M2;

    ratio.powf(1.0 / M1 - 1.0) / M1 * ratio_slope * p_slope
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::raw_frames::frame_len;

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

    /// The linear maxRGB of each pixel of `frame`
    fn max_rgb(to_rgb: &YcbcrToRgb, frame: &[u8]) -> Vec<f64> {
        let eotf = PqEotf::new();
        let mut values = Vec::new();
        to_rgb.each_row(frame, 0..to_rgb.height, |max_e, _| {
            values.extend(max_e.iter().map(|&e| eotf.linear(e)));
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
    fn the_table_holds_the_eotf_to_two_trillionths() {
        let eotf = PqEotf::new();
        // a prime, so the samples fall between the nodes
        let samples = 1_000_003;
        let worst = (0..=samples)
            .map(|i| f64::from(i) / f64::from(samples))
            .map(|e| (eotf.linear(e) - pq_eotf(e)).abs())
            .fold(0.0, f64::max);

        assert!(worst < 2e-12, "{worst}");
        assert_eq!(eotf.linear(0.0), 0.0);
        assert_eq!(eotf.linear(1.0), 1.0);
        // 7e-7 lies just under the E' where the EOTF leaves 0
        assert_eq!(pq_eotf(7e-7), 0.0);
        assert_eq!(eotf.linear(7e-7), 0.0, "the EOTF's black is exactly 0");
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
        let sitings = [
            ChromaSiting::Left,
            ChromaSiting::Center,
            ChromaSiting::TopLeft,
            ChromaSiting::Top,
            ChromaSiting::BottomLeft,
            ChromaSiting::Bottom,
        ];

        for siting in sitings {
            let to_rgb = YcbcrToRgb::new(width, height, false, siting);
            let chroma_width = to_rgb.chroma_width();
            let mut plane = vec![512_u16; chroma_width * to_rgb.chroma_height()];
            plane[row * chroma_width + column] += impulse;
            let plane = plane_bytes(&plane);
            let (across, down) = siting.offsets();
            let mut blend = vec![0; chroma_width];
            let mut out = vec![0; width];
            let mut responses = Vec::new();

            for y in 0..height {
                to_rgb.interpolate_chroma_row(&plane, y, &mut blend, &mut out);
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
                expected.push(
                    rgb.map(|v| v.clamp(0.0, 1.0))
                        .into_iter()
                        .fold(0.0, f64::max),
                );
            }
        }

        let mut converted = Vec::new();
        to_rgb.each_row(&frame, 0..height, |max_e, _| {
            converted.extend_from_slice(max_e)
        });
        assert_eq!(converted.len(), expected.len());
        for (pixel, (got, want)) in converted.iter().zip(&expected).enumerate() {
            assert!(
                (got - want).abs() < 1e-12,
                "pixel {pixel}: {got} against {want}"
            );
        }
    }

    #[test]
    fn a_sample_past_an_edge_is_the_edge_sample() {
        let to_rgb = YcbcrToRgb::new(4, 4, false, ChromaSiting::Center);
        let plane = plane_bytes(&[500, 600, 700, 800]);
        let mut blend = vec![0; 2];
        let mut out = vec![0; 4];

        to_rgb.interpolate_chroma_row(&plane, 0, &mut blend, &mut out);
        assert_eq!(out[0], 16 * 500);
        to_rgb.interpolate_chroma_row(&plane, 3, &mut blend, &mut out);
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
