use std::mem;
use std::ops::AddAssign;

use hdr10plus::metadata::Hdr10PlusMetadata;
use hdr10plus::metadata_json::{
    Hdr10PlusJsonMetadata, LuminanceDistributions, LuminanceParameters,
};

use super::max_rgb::RowMaxima;
use super::pq::PqEotf;
use super::shot_cuts::LumaBlocks;

/// The largest HDR10+ value in units of 0.00001. It stands for
/// 10 000 cd/m². One unit is 0.1 cd/m²
pub(super) const LARGEST_UNIT: u32 = 100_000;

/// How many units the 0.00001 grid has
pub(super) const UNIT_COUNT: usize = LARGEST_UNIT as usize + 1;

/// DistributionIndex of an HDR10+ JSON, in percent. 99 stands for 99.98 %
const DISTRIBUTION_INDEX: [u8; 9] = [1, 5, 10, 25, 50, 75, 90, 95, 99];

/// The share of a scene's pixels at or below each percentile, in
/// hundredths of a percent
const PERCENTILE_SHARES: [u64; 9] = [100, 500, 1_000, 2_500, 5_000, 7_500, 9_000, 9_500, 9_998];

/// The entries of DistributionMaxRGB that are percentiles of the scene's
/// pixels
const SCENE_PERCENTILE_ENTRIES: [usize; 7] = [0, 3, 4, 5, 6, 7, 8];

/// V1 takes each frame's percentile at this share of the frame's pixels,
/// in hundredths of a percent. It is the last entry's share, so V1 is never
/// below the last entry
const FRAME_POINT_SHARE: u64 = PERCENTILE_SHARES[8];

/// 100 cd/m² in units of 0.00001. V2 counts the pixels at or below it
const DIM_UNITS: usize = 1_000;

/// 0.1 cd/m² in units of 0.00001. A pixel at or below it is black
pub(super) const BLACK_UNITS: u32 = 1;

/// The pixels of a frame, or of a band of its rows, counted for HDR10+
#[derive(Debug)]
pub(crate) struct FrameStatistics {
    /// How many pixels have each maxRGB, rounded up to a unit
    histogram: Vec<u32>,
    /// The brightest unit counted. The histogram holds no pixel above it
    brightest_unit: u32,
    pixels: u64,
    /// The sum of the pixels' linear maxRGB
    sum: f64,
    /// The sum of the sampled pixels' largest of L', M' and S'
    max_lms_sum: f64,
    /// How many sampled pixels `max_lms_sum` holds
    max_lms_samples: u64,
    /// The largest R', G' and B'
    largest: [f64; 3],
    /// The largest R, G and B in units, as the GPU kernel gives them
    largest_units: [u32; 3],
    /// The largest block mean of the pixels' largest of R', G' and B'
    brightest_block: f64,
}

/// A whole frame's counts, as the GPU kernel gives them
pub(crate) struct WholeFrame<'a> {
    /// How many pixels are in each unit, up to the brightest unit counted
    pub(crate) histogram: &'a [u32],
    pub(crate) pixels: u64,
    /// The sum of the pixels' linear maxRGB
    pub(crate) sum: f64,
    /// The sum of the sampled pixels' largest of L', M' and S'
    pub(crate) max_lms_sum: f64,
    /// How many sampled pixels `max_lms_sum` holds
    pub(crate) max_lms_samples: u64,
    /// The largest R, G and B in units. The kernel counts them through the
    /// same f32 table as the histogram. The brightest of them is never below
    /// the histogram's brightest unit
    pub(crate) largest_units: [u32; 3],
    /// The largest block mean of the pixels' largest of R', G' and B'
    pub(crate) brightest_block: f64,
}

impl FrameStatistics {
    pub(crate) fn new() -> FrameStatistics {
        FrameStatistics {
            histogram: vec![0; UNIT_COUNT],
            brightest_unit: 0,
            pixels: 0,
            sum: 0.0,
            max_lms_sum: 0.0,
            max_lms_samples: 0,
            largest: [0.0; 3],
            largest_units: [0; 3],
            brightest_block: 0.0,
        }
    }

    /// Counts the pixels of a frame that the GPU kernel measured whole. The
    /// statistics must hold no pixel yet
    pub(crate) fn count_whole_frame(&mut self, frame: WholeFrame<'_>) {
        let Some(brightest_unit) = frame.histogram.len().checked_sub(1) else {
            return;
        };

        self.histogram[..frame.histogram.len()].copy_from_slice(frame.histogram);
        self.brightest_unit = brightest_unit as u32;
        self.pixels = frame.pixels;
        self.sum = frame.sum;
        self.max_lms_sum = frame.max_lms_sum;
        self.max_lms_samples = frame.max_lms_samples;
        self.largest_units = frame.largest_units;
        self.brightest_block = frame.brightest_block;
    }

    /// Counts the pixels of one row. Returns the row's pixels when every one
    /// of them is black
    pub(crate) fn count_row(&mut self, row: &RowMaxima<'_>) -> Option<BlackPixels> {
        self.largest = larger_per_channel(self.largest, row.largest);
        let mut brightest_units = 0;
        let mut row_pixels = BlackPixels::default();
        for (&linear, &units) in row.max_linear.iter().zip(row.units) {
            self.histogram[units as usize] += 1;
            brightest_units = brightest_units.max(units);
            row_pixels.in_unit_one += u64::from(units == 1);
            row_pixels.sum += linear;
        }

        self.brightest_unit = self.brightest_unit.max(brightest_units);
        row_pixels.pixels = row.max_linear.len() as u64;
        row_pixels.max_lms_sum = row.max_lms_e.iter().sum();
        row_pixels.max_lms_samples = row.max_lms_e.len() as u64;
        self.pixels += row_pixels.pixels;
        self.sum += row_pixels.sum;
        self.max_lms_sum += row_pixels.max_lms_sum;
        self.max_lms_samples += row_pixels.max_lms_samples;

        (brightest_units <= BLACK_UNITS).then_some(row_pixels)
    }

    /// Takes `black` out of the frame's counts. Every one of its pixels was
    /// counted in the frame
    pub(crate) fn leave_out(&mut self, black: BlackPixels) {
        // the GPU kernel counts a pillar's pixels in a pipeline of its own.
        // Its driver can round a pixel at black's edge into the other of
        // units 0 and 1
        let in_unit_zero = (black.pixels - black.in_unit_one) as u32;
        self.histogram[0] = self.histogram[0].saturating_sub(in_unit_zero);
        self.histogram[1] = self.histogram[1].saturating_sub(black.in_unit_one as u32);
        self.pixels -= black.pixels;
        self.sum -= black.sum;
        self.max_lms_sum -= black.max_lms_sum;
        self.max_lms_samples -= black.max_lms_samples;
    }

    /// Takes the largest block mean out of `means`. The band's rows are
    /// then counted
    pub(crate) fn take_brightest_block(&mut self, means: &mut BlockMeans) {
        self.brightest_block = self.brightest_block.max(means.take_brightest());
    }

    /// Moves every pixel counted in `band` into the frame. `band` is left
    /// with none
    pub(crate) fn take_band(&mut self, band: &mut FrameStatistics) {
        let counted = ..=band.brightest_unit as usize;
        let band_counts = &mut band.histogram[counted];
        for (count, taken) in self.histogram[counted].iter_mut().zip(band_counts) {
            *count += mem::take(taken);
        }

        self.brightest_unit = self.brightest_unit.max(mem::take(&mut band.brightest_unit));
        self.pixels += mem::take(&mut band.pixels);
        self.sum += mem::take(&mut band.sum);
        self.max_lms_sum += mem::take(&mut band.max_lms_sum);
        self.max_lms_samples += mem::take(&mut band.max_lms_samples);
        self.largest = larger_per_channel(self.largest, mem::take(&mut band.largest));
        self.largest_units =
            larger_units_per_channel(self.largest_units, mem::take(&mut band.largest_units));
        self.brightest_block = self
            .brightest_block
            .max(mem::take(&mut band.brightest_block));
    }
}

/// What tests compare of a frame's counts
#[cfg(test)]
#[derive(Debug, PartialEq)]
pub(crate) struct FrameSummary {
    pub(crate) pixels: u64,
    /// The frame's percentiles at `PERCENTILE_SHARES`
    pub(crate) percentiles: [u32; 9],
    pub(crate) max_scl: [u32; 3],
    pub(crate) sum: f64,
    pub(crate) max_lms_sum: f64,
    pub(crate) max_lms_samples: u64,
    pub(crate) brightest_block: f64,
}

#[cfg(test)]
impl FrameStatistics {
    pub(crate) fn summary(&self, eotf: &PqEotf) -> FrameSummary {
        FrameSummary {
            pixels: self.pixels,
            percentiles: percentiles(&self.histogram, self.pixels, PERCENTILE_SHARES),
            max_scl: max_scl(self.largest, self.largest_units, eotf),
            sum: self.sum,
            max_lms_sum: self.max_lms_sum,
            max_lms_samples: self.max_lms_samples,
            brightest_block: self.brightest_block,
        }
    }
}

/// Black pixels, counted apart so a frame can leave them out. A black pixel
/// is in unit 0 or 1
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct BlackPixels {
    pub(super) pixels: u64,
    /// How many of the pixels are in unit 1
    pub(super) in_unit_one: u64,
    /// The sum of the pixels' linear maxRGB
    pub(super) sum: f64,
    /// The sum of the sampled pixels' largest of L', M' and S'
    pub(super) max_lms_sum: f64,
    /// How many sampled pixels `max_lms_sum` holds
    pub(super) max_lms_samples: u64,
}

impl BlackPixels {
    /// Counts the pixel of linear maxRGB `linear` when it is black. Returns
    /// whether it is. `max_lms_e` is the pixel's largest of L', M' and S'.
    /// `max_lms_e` is `None` for a pixel that is not sampled
    pub(crate) fn add_if_black(&mut self, linear: f64, max_lms_e: Option<f64>) -> bool {
        let units = units_up(linear);
        if units > BLACK_UNITS {
            return false;
        }

        self.pixels += 1;
        self.in_unit_one += u64::from(units == 1);
        self.sum += linear;
        if let Some(max_lms_e) = max_lms_e {
            self.max_lms_sum += max_lms_e;
            self.max_lms_samples += 1;
        }

        true
    }
}

impl AddAssign for BlackPixels {
    fn add_assign(&mut self, other: BlackPixels) {
        self.pixels += other.pixels;
        self.in_unit_one += other.in_unit_one;
        self.sum += other.sum;
        self.max_lms_sum += other.max_lms_sum;
        self.max_lms_samples += other.max_lms_samples;
    }
}

/// The pixels of every frame of a scene, pooled
#[derive(Debug)]
pub(crate) struct SceneStatistics {
    /// How many pixels have each maxRGB, rounded up to a unit
    histogram: Vec<u64>,
    pixels: u64,
    /// The sum of the pixels' linear maxRGB
    sum: f64,
    /// The sum of the sampled pixels' largest of L', M' and S'
    max_lms_sum: f64,
    /// How many sampled pixels `max_lms_sum` holds
    max_lms_samples: u64,
    /// The largest R', G' and B'
    largest: [f64; 3],
    /// The largest R, G and B in units, as the GPU kernel gives them
    largest_units: [u32; 3],
    /// The largest 99.98 % point of a frame, in units
    largest_frame_point: u32,
    /// The largest block mean of the pixels' largest of R', G' and B'
    brightest_block: f64,
}

impl SceneStatistics {
    pub(crate) fn new() -> SceneStatistics {
        SceneStatistics {
            histogram: vec![0; UNIT_COUNT],
            pixels: 0,
            sum: 0.0,
            max_lms_sum: 0.0,
            max_lms_samples: 0,
            largest: [0.0; 3],
            largest_units: [0; 3],
            largest_frame_point: 0,
            brightest_block: 0.0,
        }
    }

    /// Moves every pixel of `frame` into the scene. `frame` is left with
    /// none
    pub(crate) fn take_frame(&mut self, frame: &mut FrameStatistics) {
        let [frame_point] = percentiles(&frame.histogram, frame.pixels, [FRAME_POINT_SHARE]);
        self.largest_frame_point = self.largest_frame_point.max(frame_point);
        let counted = ..=frame.brightest_unit as usize;
        let frame_counts = &mut frame.histogram[counted];
        for (count, taken) in self.histogram[counted].iter_mut().zip(frame_counts) {
            *count += u64::from(mem::take(taken));
        }

        frame.brightest_unit = 0;
        self.pixels += mem::take(&mut frame.pixels);
        self.sum += mem::take(&mut frame.sum);
        self.max_lms_sum += mem::take(&mut frame.max_lms_sum);
        self.max_lms_samples += mem::take(&mut frame.max_lms_samples);
        self.largest = larger_per_channel(self.largest, mem::take(&mut frame.largest));
        self.largest_units =
            larger_units_per_channel(self.largest_units, mem::take(&mut frame.largest_units));
        self.brightest_block = self
            .brightest_block
            .max(mem::take(&mut frame.brightest_block));
    }

    /// The largest block mean of the pixels' largest of R', G' and B'
    pub(crate) fn brightest_block(&self) -> f64 {
        self.brightest_block
    }

    /// The mean of the sampled pixels' largest of L', M' and S'
    pub(crate) fn mean_max_lms(&self) -> f64 {
        self.max_lms_sum / self.max_lms_samples.max(1) as f64
    }

    /// Forgets every frame taken
    pub(crate) fn clear(&mut self) {
        self.histogram.fill(0);
        self.pixels = 0;
        self.sum = 0.0;
        self.max_lms_sum = 0.0;
        self.max_lms_samples = 0;
        self.largest = [0.0; 3];
        self.largest_units = [0; 3];
        self.largest_frame_point = 0;
        self.brightest_block = 0.0;
    }

    /// The scene's HDR10+ values, by 8.3 to 8.5 of ST 2094-40.
    ///
    /// V1 and V2 follow shipped HDR10+, not 8.5.4. 8.5.4 fixes them at 0
    /// and 0.00255. Shipped files fill them. Displays are built for shipped
    /// files. V1 is the scene's largest per-frame 99.98 % point. V2 is the
    /// percentage of the scene's pixels with maxRGB at or below 100 cd/m²,
    /// rounded up.
    ///
    /// Four checks guard the values. The percentiles of the scene's pixels
    /// rise in order. V1 stays at or above the last of them and at or below
    /// the largest MaxSCL. AverageMaxRGB stays at or below the largest
    /// MaxSCL. The metadata passes the hdr10plus crate's `validate`. The
    /// counting keeps all four. A failed check is a bug
    pub(crate) fn hdr10plus_values(&self, eotf: &PqEotf) -> Result<Hdr10PlusValues, String> {
        let max_scl = max_scl(self.largest, self.largest_units, eotf);
        let average_max_rgb = units_half_up(self.sum / self.pixels.max(1) as f64);
        let mut distribution = percentiles(&self.histogram, self.pixels, PERCENTILE_SHARES);
        distribution[1] = self.largest_frame_point;
        distribution[2] = self.dim_percent();

        let brightest = max_scl[0].max(max_scl[1]).max(max_scl[2]);
        let scene_percentiles = SCENE_PERCENTILE_ENTRIES.map(|index| distribution[index]);
        let frame_point = self.largest_frame_point;
        if !scene_percentiles.is_sorted()
            || distribution[8] > frame_point
            || frame_point > brightest
        {
            return Err(format!(
                "the percentiles {distribution:?} are out of order with MaxSCL {max_scl:?}"
            ));
        }

        if average_max_rgb > brightest {
            return Err(format!(
                "AverageMaxRGB {average_max_rgb} exceeds MaxSCL {max_scl:?}"
            ));
        }

        let values = Hdr10PlusValues {
            max_scl,
            average_max_rgb,
            distribution,
        };
        let json = Hdr10PlusJsonMetadata {
            luminance_parameters: values.luminance_parameters(),
            number_of_windows: 1,
            ..Hdr10PlusJsonMetadata::default()
        };
        Hdr10PlusMetadata::try_from(&json)
            .and_then(|metadata| metadata.validate())
            .map_err(|e| e.to_string())?;

        Ok(values)
    }

    /// The percentage of the scene's pixels with maxRGB at or below
    /// 100 cd/m², rounded up
    fn dim_percent(&self) -> u32 {
        let dim: u64 = self.histogram[..=DIM_UNITS].iter().sum();

        (dim * 100).div_ceil(self.pixels.max(1)) as u32
    }
}

/// The HDR10+ values of one scene, in units of 0.00001
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Hdr10PlusValues {
    /// The largest linear R, G and B
    pub(crate) max_scl: [u32; 3],
    /// The average of the pixels' linear maxRGB
    pub(crate) average_max_rgb: u32,
    /// DistributionMaxRGB, in the order of `DISTRIBUTION_INDEX`. V1 is the
    /// largest per-frame 99.98 % point. V2 is a percentage
    pub(crate) distribution: [u32; 9],
}

impl Hdr10PlusValues {
    /// The values as a frame of an HDR10+ JSON holds them
    pub(crate) fn luminance_parameters(&self) -> LuminanceParameters {
        LuminanceParameters {
            average_rgb: self.average_max_rgb,
            luminance_distributions: LuminanceDistributions {
                distribution_index: DISTRIBUTION_INDEX.to_vec(),
                distribution_values: self.distribution.to_vec(),
            },
            max_scl: self.max_scl.to_vec(),
        }
    }
}

/// The larger of `a` and `b` in each of R', G' and B'
pub(super) fn larger_per_channel(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0].max(b[0]), a[1].max(b[1]), a[2].max(b[2])]
}

/// The larger of `a` and `b` in each of R, G and B
fn larger_units_per_channel(a: [u32; 3], b: [u32; 3]) -> [u32; 3] {
    [a[0].max(b[0]), a[1].max(b[1]), a[2].max(b[2])]
}

/// MaxSCL's units: the largest R, G and B of the CPU kernel's `largest`
/// R', G' and B', and of the GPU kernel's `largest_units`
fn max_scl(largest: [f64; 3], largest_units: [u32; 3], eotf: &PqEotf) -> [u32; 3] {
    let cpu_units = largest.map(|e| units_up(eotf.linear(e)));

    larger_units_per_channel(cpu_units, largest_units)
}

/// The percentile of each of `shares` in `histogram`. A share is in
/// hundredths of a percent, and the shares rise in order. `pixels` is the
/// sum of the histogram's counts. A percentile is the smallest unit with at
/// least its share of the pixels at or below it
fn percentiles<const N: usize>(
    histogram: &[impl Copy + Into<u64>],
    pixels: u64,
    shares: [u64; N],
) -> [u32; N] {
    let mut out = [0; N];
    let mut next = 0;
    let mut at_or_below = 0;
    for (unit, &count) in (0..).zip(histogram) {
        at_or_below += count.into();
        while next < N && at_or_below * 10_000 >= pixels * shares[next] {
            out[next] = unit;
            next += 1;
        }

        if next == N {
            break;
        }
    }

    out
}

/// `linear` rounded up to a unit. Every pixel at or below `linear` stays
/// at or below the unit. 8.5.2 asks for at least J % of the pixels at or
/// below each percentile. The rounding up avoids `f64::ceil`. On baseline
/// x86-64, `f64::ceil` is a call into the C runtime
pub(super) fn units_up(linear: f64) -> u32 {
    let units = linear * f64::from(LARGEST_UNIT);
    let whole = units as u32;

    whole
        .saturating_add(u32::from(f64::from(whole) < units))
        .min(LARGEST_UNIT)
}

fn units_half_up(linear: f64) -> u32 {
    ((linear * f64::from(LARGEST_UNIT) + 0.5).floor() as u32).min(LARGEST_UNIT)
}

/// The means of the pixels' largest of R', G' and B' over the blocks of
/// the detector's grid, taken a row of pixels at a time. Only the largest
/// mean is kept
pub(crate) struct BlockMeans {
    /// How many pixels a block's side spans
    side: usize,
    /// The sums of the row of blocks being filled, one per block
    sums: Vec<f64>,
    /// How many rows of pixels the row of blocks being filled has taken
    rows: usize,
    /// The largest mean of the rows of blocks filled so far
    brightest: f64,
}

impl BlockMeans {
    pub(crate) fn new(blocks: &LumaBlocks) -> BlockMeans {
        BlockMeans {
            side: blocks.side(),
            sums: vec![0.0; blocks.columns()],
            rows: 0,
            brightest: 0.0,
        }
    }

    /// Adds the next row of pixels. `max_e` holds each pixel's largest of
    /// R', G' and B'. Columns that fill no block are left out
    pub(crate) fn add_row(&mut self, max_e: &[f64]) {
        add_row_to_block_sums(self.side, &mut self.sums, max_e);
        self.rows += 1;
        if self.rows == self.side {
            let largest = self.sums.iter().copied().fold(0.0, f64::max);
            let pixels = (self.side * self.side) as f64;
            self.brightest = self.brightest.max(largest / pixels);
            self.sums.fill(0.0);
            self.rows = 0;
        }
    }

    /// The largest mean since the last call. Rows that fill no block are
    /// left out
    fn take_brightest(&mut self) -> f64 {
        self.sums.fill(0.0);
        self.rows = 0;

        mem::take(&mut self.brightest)
    }
}

/// Adds each block of `side` values of `max_e` to its sum in `sums`
fn add_row_to_block_sums(side: usize, sums: &mut [f64], max_e: &[f64]) {
    // a 4K picture's side is 4, a 1080p picture's 2
    match side {
        4 => add_row_to_sums_of_blocks::<4>(sums, max_e),
        2 => add_row_to_sums_of_blocks::<2>(sums, max_e),
        _ => {
            for (sum, block) in sums.iter_mut().zip(max_e.chunks_exact(side)) {
                *sum += block.iter().sum::<f64>();
            }
        }
    }
}

/// Adds each block of `SIDE` values of `max_e` to its sum in `sums`. A side
/// known when compiling lets the loop vectorize across blocks
fn add_row_to_sums_of_blocks<const SIDE: usize>(sums: &mut [f64], max_e: &[f64]) {
    let (blocks, _) = max_e.as_chunks::<SIDE>();
    for (sum, block) in sums.iter_mut().zip(blocks) {
        *sum += block.iter().sum::<f64>();
    }
}

#[cfg(test)]
mod tests {
    use super::super::max_lms::{LMS_SAMPLE_STEP, MaxLms};
    use super::*;

    /// A dark frame's pixels. Each pixel is its R', G' and B'
    const DARK: [[f64; 3]; 3] = [[0.3, 0.2, 0.1], [0.25, 0.25, 0.25], [0.1, 0.4, 0.2]];

    /// A bright frame's pixels. Each pixel is its R', G' and B'
    const BRIGHT: [[f64; 3]; 4] = [
        [0.75, 0.5, 0.5],
        [0.6, 0.62, 0.7],
        [0.5, 0.5, 0.5],
        [0.9, 0.1, 0.2],
    ];

    /// A histogram of `counts`. Each entry is a unit and the number of
    /// pixels at it
    fn histogram(counts: &[(u32, u64)]) -> Vec<u64> {
        let mut histogram = vec![0; UNIT_COUNT];
        for &(unit, count) in counts {
            histogram[unit as usize] += count;
        }

        histogram
    }

    /// The statistics of a frame of `pixels`. Each pixel is its R', G' and
    /// B'
    fn frame(pixels: &[[f64; 3]], eotf: &PqEotf) -> FrameStatistics {
        let lms = MaxLms::new();
        let mut frame = FrameStatistics::new();
        for &rgb in pixels {
            let max_e = rgb[0].max(rgb[1]).max(rgb[2]);
            frame.count_row(&RowMaxima {
                max_e: &[max_e],
                max_linear: &[eotf.linear(max_e)],
                units: &[units_up(eotf.linear(max_e))],
                max_lms_e: &[lms.max_lms_e(rgb.map(|e| eotf.linear(e)))],
                lms_first_column: 0,
                lms_sample_step: 1,
                largest: rgb,
            });
        }

        frame
    }

    /// The values of a scene of `frames`
    fn scene_values(frames: Vec<FrameStatistics>, eotf: &PqEotf) -> Hdr10PlusValues {
        let mut scene = SceneStatistics::new();
        for mut frame in frames {
            scene.take_frame(&mut frame);
        }

        scene.hdr10plus_values(eotf).unwrap()
    }

    #[test]
    fn the_percentiles_of_annex_c() {
        // ten values from 0.2 to 0.65, one pixel each
        let counts: Vec<(u32, u64)> = (0..10).map(|i| (20_000 + 5_000 * i, 1)).collect();

        assert_eq!(
            percentiles(&histogram(&counts), 10, PERCENTILE_SHARES),
            [
                20_000, 20_000, 20_000, 30_000, 40_000, 55_000, 60_000, 65_000, 65_000
            ]
        );
    }

    #[test]
    fn the_last_percentile_is_the_99_98_percent_point() {
        let last = |counts: &[(u32, u64)]| percentiles(&histogram(counts), 10_000, [9_998])[0];

        assert_eq!(last(&[(10_000, 9_998), (50_000, 2)]), 10_000);
        assert_eq!(last(&[(10_000, 9_997), (50_000, 3)]), 50_000);
    }

    #[test]
    fn rounding_up_keeps_at_least_each_share_at_or_below_its_percentile() {
        // 997 values a little more than a unit apart, so most fall between
        // two units
        let linear: Vec<f64> = (0..997).map(|i| f64::from(i) / 99_700.0).collect();
        let counts: Vec<(u32, u64)> = linear.iter().map(|&value| (units_up(value), 1)).collect();
        let pixels = linear.len() as u64;
        let found = percentiles(&histogram(&counts), pixels, PERCENTILE_SHARES);

        for (share, unit) in PERCENTILE_SHARES.into_iter().zip(found) {
            let limit = f64::from(unit) / f64::from(LARGEST_UNIT);
            let at_or_below = linear.iter().filter(|&&value| value <= limit).count() as u64;
            assert!(at_or_below * 10_000 >= pixels * share, "{share}: {unit}");
        }
    }

    #[test]
    fn a_value_between_two_units_rounds_up_or_to_the_nearest() {
        assert_eq!(
            units_up(0.000_014),
            2,
            "to nearest it would be 1, below the pixel"
        );
        assert_eq!(units_half_up(0.000_014), 1);
        assert_eq!(units_up(1.0), LARGEST_UNIT);
    }

    #[test]
    fn a_scene_pools_its_frames_as_one_frame_of_all_their_pixels() {
        let eotf = PqEotf::new();
        let both = [&DARK[..], &BRIGHT[..]].concat();

        let pooled = scene_values(vec![frame(&DARK, &eotf), frame(&BRIGHT, &eotf)], &eotf);
        assert_eq!(pooled, scene_values(vec![frame(&both, &eotf)], &eotf));
    }

    #[test]
    fn a_frame_takes_its_bands_as_one_band_of_all_their_pixels() {
        let eotf = PqEotf::new();
        let mut bands = frame(&DARK, &eotf);
        let mut bright = frame(&BRIGHT, &eotf);
        bands.take_band(&mut bright);
        let whole = frame(&[&DARK[..], &BRIGHT[..]].concat(), &eotf);

        assert_eq!(bands.histogram, whole.histogram);
        assert_eq!((bands.pixels, bands.largest), (whole.pixels, whole.largest));
        let sums = (bands.sum, whole.sum);
        assert!((sums.0 - sums.1).abs() < 1e-12, "{sums:?}");
    }

    #[test]
    fn a_scene_takes_its_values_from_every_pixel() {
        let eotf = PqEotf::new();
        let pixels = [
            [0.75, 0.5, 0.5],
            [0.5, 0.6, 0.5],
            [0.5, 0.5, 0.58],
            [0.5, 0.5, 0.5],
        ];
        let units = |e: f64| units_up(eotf.linear(e));

        let values = scene_values(vec![frame(&pixels, &eotf)], &eotf);
        assert_eq!(values.max_scl, [units(0.75), units(0.6), units(0.58)]);
        assert_eq!(values.distribution[0], units(0.5));
        // E' 0.5 is 92 cd/m², the other three above 100
        assert_eq!(values.distribution[1..3], [units(0.75), 25]);
        assert_eq!(values.distribution[8], units(0.75));
        // each pixel's largest E'
        let largest = [0.75, 0.6, 0.58, 0.5];
        let average = largest.into_iter().map(|e| eotf.linear(e)).sum::<f64>() / 4.0;
        assert_eq!(values.average_max_rgb, units_half_up(average));
    }

    #[test]
    fn the_largest_lms_is_averaged_over_the_sampled_pixels_of_the_scene() {
        let (eotf, lms) = (PqEotf::new(), MaxLms::new());
        let mut scene = SceneStatistics::new();
        scene.take_frame(&mut frame(&DARK, &eotf));
        let mut bright = frame(&BRIGHT, &eotf);
        // a row whose pixel is not sampled
        bright.count_row(&RowMaxima {
            max_e: &[1.0],
            max_linear: &[1.0],
            units: &[units_up(1.0)],
            max_lms_e: &[],
            lms_first_column: 1,
            lms_sample_step: LMS_SAMPLE_STEP,
            largest: [1.0; 3],
        });
        scene.take_frame(&mut bright);

        let pixels = DARK.iter().chain(&BRIGHT);
        let sum: f64 = pixels
            .map(|rgb| lms.max_lms_e(rgb.map(|e| eotf.linear(e))))
            .sum();
        let count = (DARK.len() + BRIGHT.len()) as f64;
        assert!((scene.mean_max_lms() - sum / count).abs() < 1e-12);
    }

    #[test]
    fn a_black_scene_measures_0() {
        let eotf = PqEotf::new();
        let values = scene_values(vec![frame(&[[0.0; 3]; 4], &eotf)], &eotf);

        assert_eq!(values.max_scl, [0; 3]);
        assert_eq!(values.average_max_rgb, 0);
        assert_eq!(values.distribution, [0, 0, 100, 0, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn v1_is_the_largest_point_of_a_frame_and_v2_rounds_up() {
        let eotf = PqEotf::new();
        let units = |e: f64| units_up(eotf.linear(e));
        // 3 of a frame's 10 000 pixels are bright, so its 99.98 % point is
        // theirs. With a dark frame beside it, the pooled point is not
        let spotted = [vec![[0.1; 3]; 9_997], vec![[0.9; 3]; 3]].concat();
        let dark = [[0.1; 3]; 10_000];

        let values = scene_values(vec![frame(&spotted, &eotf), frame(&dark, &eotf)], &eotf);
        assert_eq!(values.distribution[8], units(0.1));
        assert_eq!(values.distribution[1], units(0.9));

        // one of three pixels at or below 100 cd/m² is 33.3 %
        let third = scene_values(vec![frame(&[[0.3; 3], [0.75; 3], [0.75; 3]], &eotf)], &eotf);
        assert_eq!(third.distribution[2], 34);
    }

    #[test]
    fn a_blocks_mean_takes_its_whole_square_and_a_lone_pixel_counts_little() {
        let mut means = BlockMeans {
            side: 2,
            sums: vec![0.0; 2],
            rows: 0,
            brightest: 0.0,
        };
        // the fifth column fills no block
        means.add_row(&[0.8, 0.8, 0.2, 0.2, 1.0]);
        means.add_row(&[0.8, 0.6, 0.2, 0.2, 1.0]);
        assert!((means.take_brightest() - 0.75).abs() < 1e-12);

        means.add_row(&[0.0, 1.0, 0.0, 0.0]);
        means.add_row(&[0.0, 0.0, 0.0, 0.0]);
        // a row that fills no block is dropped with the frame
        means.add_row(&[1.0, 1.0, 1.0, 1.0]);
        assert!((means.take_brightest() - 0.25).abs() < 1e-12);
        assert_eq!(means.take_brightest(), 0.0);
    }

    #[test]
    fn values_that_break_the_counting_fail() {
        let eotf = PqEotf::new();
        let mut scene = SceneStatistics::new();
        scene.take_frame(&mut frame(&[[0.5; 3]], &eotf));
        scene.largest = [0.1; 3];

        let failed = scene.hdr10plus_values(&eotf).unwrap_err();
        assert!(failed.contains("out of order"), "{failed}");
    }
}
