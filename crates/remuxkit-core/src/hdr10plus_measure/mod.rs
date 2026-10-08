mod max_rgb;
mod shot_cuts;

use hdr10plus::metadata::Hdr10PlusMetadata;
use hdr10plus::metadata_json::{
    Hdr10PlusJsonMetadata, LuminanceDistributions, LuminanceParameters,
};

use max_rgb::PqEotf;

/// The largest HDR10+ value in units of 0.00001. It stands for
/// 10 000 cd/m². One unit is 0.1 cd/m²
const LARGEST_UNIT: u32 = 100_000;

/// How many units the 0.00001 grid has
const UNIT_COUNT: usize = LARGEST_UNIT as usize + 1;

/// DistributionIndex of an HDR10+ JSON, in percent. 99 stands for 99.98 %
const DISTRIBUTION_INDEX: [u8; 9] = [1, 5, 10, 25, 50, 75, 90, 95, 99];

/// The share of a scene's pixels at or below each percentile, in
/// hundredths of a percent
const PERCENTILE_SHARES: [u64; 9] = [100, 500, 1_000, 2_500, 5_000, 7_500, 9_000, 9_500, 9_998];

/// The entries of DistributionMaxRGB that are measured percentiles
const MEASURED_ENTRIES: [usize; 7] = [0, 3, 4, 5, 6, 7, 8];

/// V1 and V2 in units of 0.00001. ST 2094-40 sets them to 0 and 0.00255
/// when J1 is 5 % and J2 is 10 % (8.5.4). They are then not percentiles
const FIXED_V1_V2: [u32; 2] = [0, 255];

/// The pixels of a frame, or of a band of its rows, counted for HDR10+
#[derive(Debug)]
pub(crate) struct FrameStatistics {
    /// How many pixels have each maxRGB, rounded up to a unit
    histogram: Vec<u32>,
    pixels: u64,
    /// The sum of the pixels' linear maxRGB
    sum: f64,
    /// The largest R', G' and B'
    largest: [f64; 3],
}

impl FrameStatistics {
    pub(crate) fn new() -> FrameStatistics {
        FrameStatistics {
            histogram: vec![0; UNIT_COUNT],
            pixels: 0,
            sum: 0.0,
            largest: [0.0; 3],
        }
    }

    /// Counts one pixel. `e` is its R', G' and B'
    pub(crate) fn count_pixel(&mut self, e: [f64; 3], eotf: &PqEotf) {
        self.largest = larger_per_channel(self.largest, e);
        let linear = eotf.linear(e[0].max(e[1]).max(e[2]));
        self.histogram[units_up(linear) as usize] += 1;
        self.pixels += 1;
        self.sum += linear;
    }

    /// Adds the pixels counted in `band`
    pub(crate) fn add_band(&mut self, band: &FrameStatistics) {
        for (count, added) in self.histogram.iter_mut().zip(&band.histogram) {
            *count += added;
        }

        self.pixels += band.pixels;
        self.sum += band.sum;
        self.largest = larger_per_channel(self.largest, band.largest);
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
    /// The largest R', G' and B'
    largest: [f64; 3],
}

impl SceneStatistics {
    pub(crate) fn new() -> SceneStatistics {
        SceneStatistics {
            histogram: vec![0; UNIT_COUNT],
            pixels: 0,
            sum: 0.0,
            largest: [0.0; 3],
        }
    }

    /// Adds every pixel of `frame`
    pub(crate) fn add_frame(&mut self, frame: &FrameStatistics) {
        for (count, &added) in self.histogram.iter_mut().zip(&frame.histogram) {
            *count += u64::from(added);
        }

        self.pixels += frame.pixels;
        self.sum += frame.sum;
        self.largest = larger_per_channel(self.largest, frame.largest);
    }

    /// The scene's HDR10+ values, by 8.3 to 8.5 of ST 2094-40.
    ///
    /// Three checks guard the values. The measured percentiles rise in
    /// order and stay at or below the largest MaxSCL. AverageMaxRGB stays
    /// at or below the largest MaxSCL. The metadata passes the hdr10plus
    /// crate's `validate`. The counting keeps all three. A failed check is
    /// a bug
    pub(crate) fn hdr10plus_values(&self, eotf: &PqEotf) -> Result<Hdr10PlusValues, String> {
        let max_scl = self.largest.map(|e| units_up(eotf.linear(e)));
        let average_max_rgb = units_half_up(self.sum / self.pixels.max(1) as f64);
        let mut distribution = percentiles(&self.histogram, self.pixels);
        distribution[1..3].copy_from_slice(&FIXED_V1_V2);

        let brightest = max_scl[0].max(max_scl[1]).max(max_scl[2]);
        let measured = MEASURED_ENTRIES.map(|index| distribution[index]);
        if !measured.is_sorted() || distribution[8] > brightest {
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
}

/// The HDR10+ values of one scene, in units of 0.00001
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Hdr10PlusValues {
    /// The largest linear R, G and B
    pub(crate) max_scl: [u32; 3],
    /// The average of the pixels' linear maxRGB
    pub(crate) average_max_rgb: u32,
    /// DistributionMaxRGB, in the order of `DISTRIBUTION_INDEX`. V1 and V2
    /// hold `FIXED_V1_V2`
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
fn larger_per_channel(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0].max(b[0]), a[1].max(b[1]), a[2].max(b[2])]
}

/// The percentile of each of `PERCENTILE_SHARES` in `histogram`. `pixels`
/// is the sum of the histogram's counts. A percentile is the smallest unit
/// with at least its share of the pixels at or below it
fn percentiles(histogram: &[u64], pixels: u64) -> [u32; 9] {
    let mut out = [0; 9];
    let mut next = 0;
    let mut at_or_below = 0;
    for (unit, &count) in (0..).zip(histogram) {
        at_or_below += count;
        while next < PERCENTILE_SHARES.len()
            && at_or_below * 10_000 >= pixels * PERCENTILE_SHARES[next]
        {
            out[next] = unit;
            next += 1;
        }

        if next == PERCENTILE_SHARES.len() {
            break;
        }
    }

    out
}

/// `linear` rounded up to a unit. Every pixel at or below `linear` stays
/// at or below the unit. 8.5.2 asks for at least J % of the pixels at or
/// below each percentile
fn units_up(linear: f64) -> u32 {
    ((linear * f64::from(LARGEST_UNIT)).ceil() as u32).min(LARGEST_UNIT)
}

fn units_half_up(linear: f64) -> u32 {
    ((linear * f64::from(LARGEST_UNIT) + 0.5).floor() as u32).min(LARGEST_UNIT)
}

#[cfg(test)]
mod tests {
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
        let mut frame = FrameStatistics::new();
        for &e in pixels {
            frame.count_pixel(e, eotf);
        }

        frame
    }

    /// The values of a scene of `frames`
    fn scene_values(frames: &[FrameStatistics], eotf: &PqEotf) -> Hdr10PlusValues {
        let mut scene = SceneStatistics::new();
        for frame in frames {
            scene.add_frame(frame);
        }

        scene.hdr10plus_values(eotf).unwrap()
    }

    #[test]
    fn the_percentiles_of_annex_c() {
        // ten values from 0.2 to 0.65, one pixel each
        let counts: Vec<(u32, u64)> = (0..10).map(|i| (20_000 + 5_000 * i, 1)).collect();

        assert_eq!(
            percentiles(&histogram(&counts), 10),
            [
                20_000, 20_000, 20_000, 30_000, 40_000, 55_000, 60_000, 65_000, 65_000
            ]
        );
    }

    #[test]
    fn the_last_percentile_is_the_99_98_percent_point() {
        let last = |counts: &[(u32, u64)]| percentiles(&histogram(counts), 10_000)[8];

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
        let found = percentiles(&histogram(&counts), pixels);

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

        let pooled = scene_values(&[frame(&DARK, &eotf), frame(&BRIGHT, &eotf)], &eotf);
        assert_eq!(pooled, scene_values(&[frame(&both, &eotf)], &eotf));
    }

    #[test]
    fn a_frame_adds_its_bands_as_one_band_of_all_their_pixels() {
        let eotf = PqEotf::new();
        let mut bands = frame(&DARK, &eotf);
        bands.add_band(&frame(&BRIGHT, &eotf));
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

        let values = scene_values(&[frame(&pixels, &eotf)], &eotf);
        assert_eq!(values.max_scl, [units(0.75), units(0.6), units(0.58)]);
        assert_eq!(values.distribution[1..3], FIXED_V1_V2);
        assert_eq!(values.distribution[0], units(0.5));
        assert_eq!(values.distribution[8], units(0.75));
        // each pixel's largest E'
        let largest = [0.75, 0.6, 0.58, 0.5];
        let average = largest.into_iter().map(|e| eotf.linear(e)).sum::<f64>() / 4.0;
        assert_eq!(values.average_max_rgb, units_half_up(average));
    }

    #[test]
    fn a_black_scene_measures_0() {
        let eotf = PqEotf::new();
        let values = scene_values(&[frame(&[[0.0; 3]; 4], &eotf)], &eotf);

        assert_eq!(values.max_scl, [0; 3]);
        assert_eq!(values.average_max_rgb, 0);
        assert_eq!(values.distribution, [0, 0, 255, 0, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn values_that_break_the_counting_fail() {
        let eotf = PqEotf::new();
        let mut scene = SceneStatistics::new();
        scene.add_frame(&frame(&[[0.5; 3]], &eotf));
        scene.largest = [0.1; 3];

        let failed = scene.hdr10plus_values(&eotf).unwrap_err();
        assert!(failed.contains("out of order"), "{failed}");
    }
}
