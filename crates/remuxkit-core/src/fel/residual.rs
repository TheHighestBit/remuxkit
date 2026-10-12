use dolby_vision::rpu::rpu_data_header::RpuDataHeader;
use dolby_vision::rpu::rpu_data_nlq::RpuDataNlq;

use super::mapping::{EL_BIT_DEPTH, MIN_COEFFICIENT_LOG2_DENOM, PictureComponent, fixed_point};

/// The largest sample the upsampling keeps (B, `Clip3`)
const UPSAMPLED_MAX: i32 = u16::MAX as i32;

/// The vertical taps of an even and an odd output row of the luma (B.3).
/// An even output row falls a quarter of a row above its input row. An odd
/// one falls a quarter below
const LUMA_TAPS: [[i32; 4]; 2] = [[-3, 29, 111, -9], [-9, 111, 29, -3]];

/// The input rows the luma taps reach, as offsets from the output row's
/// input row
const LUMA_TAP_ROWS: [[isize; 4]; 2] = [[-2, -1, 0, 1], [-1, 0, 1, 2]];

/// The luma taps sum to 2 to this power
const LUMA_TAP_SHIFT: u32 = 7;

/// The vertical taps of an even and an odd output row of the chroma (B.3)
const CHROMA_TAPS: [[i32; 2]; 2] = [[64, 192], [192, 64]];

/// The input rows the chroma taps reach, as offsets from the output row's
/// input row
const CHROMA_TAP_ROWS: [[isize; 2]; 2] = [[-1, 0], [0, 1]];

/// The chroma taps sum to 2 to this power
const CHROMA_TAP_SHIFT: u32 = 8;

/// The horizontal taps of an odd output sample (B.2), from the input
/// sample 3 before it to the one 4 after
const HORIZONTAL_TAPS: [i32; 8] = [22, 94, -524, 2456, 2456, -524, 94, 22];

/// The horizontal taps sum to 2 to this power
const HORIZONTAL_TAP_SHIFT: u32 = 12;

/// How far the NLQ shifts left: `10 - EL_bit_depth` (5.4.3.2). A dead
/// zone's threshold and limit shift one further
const NLQ_SHIFT: u32 = 10 - EL_BIT_DEPTH;

/// How many EL samples each component's residual table holds. An
/// upsampled 10-bit EL sample is at most 1405. A sample past the table
/// takes the dead zone's formula
const RESIDUAL_TABLE_LEN: usize = 2048;

/// The EL's dequantization of one RPU (5.4.3.2, `NLQ_LINEAR_DZ`)
#[derive(Debug, Clone)]
pub(crate) struct ElDequantization {
    /// The dead zone of luma, Cb and Cr
    dead_zones: [LinearDeadZone; 3],
    /// The residual of each EL sample below `RESIDUAL_TABLE_LEN`, for luma,
    /// Cb and Cr
    residuals: Box<[[i32; RESIDUAL_TABLE_LEN]; 3]>,
}

/// One component's linear dead zone. Its slope, threshold and limit are in
/// fixed point
#[derive(Debug, Clone, Copy)]
struct LinearDeadZone {
    offset: i64,
    slope: i64,
    /// The threshold, shifted left by `NLQ_SHIFT + 1`
    threshold: i64,
    /// The largest dequantized value, shifted left by `NLQ_SHIFT + 1`
    limit: i64,
    /// The last shift: `coefficient_log2_denom` less
    /// `MIN_COEFFICIENT_LOG2_DENOM`
    shift: u32,
}

impl ElDequantization {
    /// The dequantization of the RPU with `header` and `nlq`. It fails for
    /// a `vdr_in_max` that wraps the limit below 0
    pub(crate) fn new(
        header: &RpuDataHeader,
        nlq: &RpuDataNlq,
    ) -> Result<ElDequantization, String> {
        let log2_denom = header.coefficient_log2_denom as u32;
        let dead_zone = |i: usize| LinearDeadZone {
            offset: i64::from(nlq.nlq_offset[i]),
            slope: fixed_point(
                nlq.linear_deadzone_slope_int[i] as i64,
                nlq.linear_deadzone_slope[i],
                log2_denom,
            ),
            threshold: fixed_point(
                nlq.linear_deadzone_threshold_int[i] as i64,
                nlq.linear_deadzone_threshold[i],
                log2_denom,
            ) << (NLQ_SHIFT + 1),
            limit: fixed_point(nlq.vdr_in_max_int[i] as i64, nlq.vdr_in_max[i], log2_denom)
                << (NLQ_SHIFT + 1),
            shift: (header.coefficient_log2_denom - MIN_COEFFICIENT_LOG2_DENOM) as u32,
        };

        let dead_zones: [LinearDeadZone; 3] = std::array::from_fn(dead_zone);
        // clamp panics on a limit below 0. A vdr_in_max past an i64 can wrap
        // to one
        if dead_zones.iter().any(|zone| zone.limit < 0) {
            return Err("the RPU's NLQ has a vdr_in_max out of range".to_owned());
        }

        let residuals =
            Box::new(dead_zones.map(|zone| std::array::from_fn(|e| zone.residual(e as u16))));

        Ok(ElDequantization {
            dead_zones,
            residuals,
        })
    }

    /// Adds the residual of each upsampled EL sample of `el` to the sum at
    /// its index in `sums`. `sums` holds the mapped BL samples of
    /// `component`
    #[inline(always)]
    pub(crate) fn add_residual_row(
        &self,
        component: PictureComponent,
        el: &[u16],
        sums: &mut [i32],
    ) {
        let residuals = &self.residuals[component.sample_index()];
        let dead_zone = &self.dead_zones[component.sample_index()];
        for (sum, &e) in sums.iter_mut().zip(el) {
            *sum += match residuals.get(usize::from(e)) {
                Some(&residual) => residual,
                None => dead_zone.residual(e),
            };
        }
    }
}

impl LinearDeadZone {
    /// The residual of the EL sample `e`. It fits 17 signed bits
    fn residual(&self, e: u16) -> i32 {
        // `rr` of 5.4.3.2
        let rr = i64::from(e) - self.offset;
        if rr == 0 {
            return 0;
        }

        let sign = rr.signum();
        let halfway = ((rr << 1) - sign) << NLQ_SHIFT;
        let dequantized =
            (halfway * self.slope + self.threshold * sign).clamp(-self.limit, self.limit);

        (dequantized >> self.shift) as i32
    }
}

/// One plane of an EL frame: its samples, row by row
#[derive(Debug, Clone, Copy)]
pub(crate) struct ElPlane<'a> {
    pub(crate) samples: &'a [u16],
    pub(crate) width: usize,
    pub(crate) height: usize,
}

impl ElPlane<'_> {
    /// The row at `index`. Past either edge it is the edge row
    fn row(&self, index: isize) -> &[u16] {
        let index = index.clamp(0, self.height as isize - 1) as usize;

        &self.samples[index * self.width..][..self.width]
    }
}

/// Output row `row` of `plane`, upsampled to twice its width and height,
/// into `out` (B.3). The vertical filter writes into `vertical` first.
/// `vertical` is as wide as `plane`. The horizontal filter then takes it
/// into `out`
#[inline(always)]
pub(crate) fn upsampled_el_row(
    plane: ElPlane<'_>,
    component: PictureComponent,
    row: usize,
    vertical: &mut [u16],
    out: &mut [u16],
) {
    let input_row = (row / 2) as isize;
    let phase = row % 2;
    match component {
        PictureComponent::Luma => {
            let rows = LUMA_TAP_ROWS[phase].map(|offset| plane.row(input_row + offset));
            vertically_upsampled(&LUMA_TAPS[phase], &rows, LUMA_TAP_SHIFT, vertical);
        }
        PictureComponent::Chroma(_) => {
            let rows = CHROMA_TAP_ROWS[phase].map(|offset| plane.row(input_row + offset));
            vertically_upsampled(&CHROMA_TAPS[phase], &rows, CHROMA_TAP_SHIFT, vertical);
        }
    }

    horizontally_upsampled(vertical, out);
}

/// Filters `rows` down into `out`, one tap of `taps` to each row. The taps
/// sum to 2 to the power `shift`
#[inline(always)]
fn vertically_upsampled<const TAPS: usize>(
    taps: &[i32; TAPS],
    rows: &[&[u16]; TAPS],
    shift: u32,
    out: &mut [u16],
) {
    // rows as long as `out` let the loop index them unchecked
    let rows = rows.map(|row| &row[..out.len()]);
    for (x, sample) in out.iter_mut().enumerate() {
        let sum: i32 = (taps.iter().zip(&rows))
            .map(|(&tap, row)| tap * i32::from(row[x]))
            .sum();
        *sample = upsampled_sample(sum, shift);
    }
}

/// `row` at twice its width (B.2). An even output sample is the input
/// sample. An odd one takes 8 taps. Past either edge the input is the edge
/// sample
#[inline(always)]
fn horizontally_upsampled(row: &[u16], out: &mut [u16]) {
    let (pairs, _) = out.as_chunks_mut::<2>();
    let pairs = &mut pairs[..row.len()];

    // the taps of input n's pair reach from n - 3 to n + 4. For n in
    // `interior` they stay within `row`
    let interior = 3..3 + row.len().saturating_sub(7);
    for n in (0..row.len()).filter(|n| !interior.contains(n)) {
        pairs[n] = upsampled_edge_pair(row, n);
    }

    if interior.is_empty() {
        return;
    }

    // `inputs[k]` holds the input under tap k of each interior pair
    let inputs: [&[u16]; 8] = std::array::from_fn(|k| &row[k..][..interior.len()]);
    for (i, pair) in pairs[interior].iter_mut().enumerate() {
        // the taps are symmetric, so each of the first 4 taps multiplies the
        // sum of two inputs
        let mut sum = 0;
        for k in 0..4 {
            sum += HORIZONTAL_TAPS[k] * (i32::from(inputs[k][i]) + i32::from(inputs[7 - k][i]));
        }

        *pair = [inputs[3][i], upsampled_sample(sum, HORIZONTAL_TAP_SHIFT)];
    }
}

/// The output pair of input sample `n` of `row`. A tap past either edge
/// takes the edge sample
fn upsampled_edge_pair(row: &[u16], n: usize) -> [u16; 2] {
    let last = row.len() as isize - 1;
    let at = |index: isize| i32::from(row[index.clamp(0, last) as usize]);
    let first = n as isize - 3;
    let sum: i32 = (HORIZONTAL_TAPS.iter().enumerate())
        .map(|(k, &tap)| tap * at(first + k as isize))
        .sum();

    [row[n], upsampled_sample(sum, HORIZONTAL_TAP_SHIFT)]
}

/// A filter's sum, rounded, shifted and clamped to an upsampled sample
#[inline(always)]
fn upsampled_sample(sum: i32, shift: u32) -> u16 {
    let round = 1 << (shift - 1);

    ((sum + round) >> shift).clamp(0, UPSAMPLED_MAX) as u16
}

#[cfg(test)]
mod tests {
    use super::super::mapping::ChromaComponent;
    use super::*;

    /// The `coefficient_log2_denom` of the tests' RPUs
    const LOG2_DENOM: u32 = 23;

    fn header() -> RpuDataHeader {
        RpuDataHeader {
            coefficient_log2_denom: u64::from(LOG2_DENOM),
            ..RpuDataHeader::default()
        }
    }

    /// A dead zone around 512 on every component, of slope 1/1024, and
    /// threshold and limit in 2^-23
    fn dead_zone(threshold: u64, limit: u64) -> RpuDataNlq {
        RpuDataNlq {
            nlq_offset: [512; 3],
            linear_deadzone_slope: [1 << (LOG2_DENOM - 10); 3],
            linear_deadzone_threshold: [threshold; 3],
            vdr_in_max: [limit; 3],
            ..RpuDataNlq::default()
        }
    }

    /// The residuals of `samples` of luma under `nlq`
    fn residuals(nlq: &RpuDataNlq, samples: &[u16]) -> Vec<i32> {
        let mut sums = vec![0; samples.len()];
        let dequantization = ElDequantization::new(&header(), nlq).unwrap();
        dequantization.add_residual_row(PictureComponent::Luma, samples, &mut sums);

        sums
    }

    /// `plane` upsampled, row by row
    fn upsampled(plane: ElPlane<'_>, component: PictureComponent) -> Vec<Vec<u16>> {
        let mut vertical = vec![0; plane.width];
        let upsampled_row = |row| {
            let mut out = vec![0; 2 * plane.width];
            upsampled_el_row(plane, component, row, &mut vertical, &mut out);
            out
        };

        (0..2 * plane.height).map(upsampled_row).collect()
    }

    #[test]
    fn the_offset_stays_zero_and_the_rest_is_scaled() {
        // a step of 1 from the offset is (2 - 1) times the slope, 2^13 in
        // units of 2^-23. The last shift is 23 - 15 = 8, which leaves 32
        let nlq = dead_zone(0, 1 << LOG2_DENOM);
        assert_eq!(residuals(&nlq, &[512, 513, 511, 514]), [0, 32, -32, 96]);
    }

    #[test]
    fn the_threshold_moves_away_from_zero_and_the_limit_clamps() {
        // a threshold of 2^-11, doubled, adds 32 away from zero. A limit
        // of 2^-9, doubled, stops at 128. 3000 is past the residual table
        let nlq = dead_zone(1 << (LOG2_DENOM - 11), 1 << (LOG2_DENOM - 9));
        assert_eq!(
            residuals(&nlq, &[512, 513, 511, 520, 500, 3000]),
            [0, 64, -64, 128, -128, 128]
        );
    }

    #[test]
    fn a_flat_plane_upsamples_to_itself() {
        let samples = vec![500; 8 * 6];
        let plane = ElPlane {
            samples: &samples,
            width: 8,
            height: 6,
        };
        let cb = PictureComponent::Chroma(ChromaComponent::Cb);
        for component in [PictureComponent::Luma, cb] {
            let rows = upsampled(plane, component);
            assert!(
                rows.iter().flatten().all(|&sample| sample == 500),
                "{component:?}"
            );
        }
    }

    #[test]
    fn each_output_row_falls_a_quarter_row_from_its_input_row() {
        // rows of 128 times their index
        let samples: Vec<u16> = (0..8).flat_map(|row| [128 * row; 4]).collect();
        let plane = ElPlane {
            samples: &samples,
            width: 4,
            height: 8,
        };
        let cr = PictureComponent::Chroma(ChromaComponent::Cr);
        for component in [PictureComponent::Luma, cr] {
            let rows = upsampled(plane, component);
            for n in 2..6 {
                assert_eq!(rows[2 * n][0], 128 * n as u16 - 32, "{component:?} {n}");
                assert_eq!(rows[2 * n + 1][0], 128 * n as u16 + 32, "{component:?} {n}");
            }
        }

        // the luma's top row reaches above the plane, where the first row
        // repeats. Its sum is below 0 and clamps there
        let rows = upsampled(plane, PictureComponent::Luma);
        assert_eq!(rows[0][0], 0);
    }

    #[test]
    fn an_odd_sample_across_falls_halfway_between_its_neighbours() {
        let row: Vec<u16> = (0..16).map(|x| 100 * x).collect();
        let mut out = vec![0; 32];
        horizontally_upsampled(&row, &mut out);

        for n in 3..12 {
            assert_eq!(out[2 * n], row[n]);
            assert_eq!(out[2 * n + 1], row[n] + 50, "{n}");
        }

        // the last sample repeats past the right edge: the taps take
        // 1200, 1300 and 1400, then 1500 five times
        let sum = 22 * 1200 + 94 * 1300 - 524 * 1400 + (2456 + 2456 - 524 + 94 + 22) * 1500;
        assert_eq!(i32::from(out[31]), (sum + 2048) >> 12);
    }

    #[test]
    fn an_interior_pair_is_what_the_edge_formula_gives() {
        let row: Vec<u16> = (0..40).map(|x| (x * 7919) as u16).collect();
        let mut out = vec![0; 80];
        horizontally_upsampled(&row, &mut out);

        let (pairs, _) = out.as_chunks::<2>();
        for (n, &pair) in pairs.iter().enumerate() {
            assert_eq!(pair, upsampled_edge_pair(&row, n), "{n}");
        }
    }
}
