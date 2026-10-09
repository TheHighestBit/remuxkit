mod max_rgb;
mod shot_cuts;

use std::collections::VecDeque;
use std::fs::File;
use std::io::BufWriter;
use std::mem;
use std::ops::Range;
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use hdr10plus::metadata::Hdr10PlusMetadata;
use hdr10plus::metadata_json::{
    Hdr10PlusJsonMetadata, LuminanceDistributions, LuminanceParameters,
};
use rayon::prelude::*;
use rayon::{ThreadPool, ThreadPoolBuilder};

pub(crate) use max_rgb::ChromaSiting;
use max_rgb::{PqEotf, YcbcrToRgb};
use shot_cuts::{LumaBlocks, ShotCuts};

use crate::backends::ffmpeg::measured_leading_frames_warning;
use crate::dovi::{self, Failure, Hdr10PlusJsonWriter, StreamFormat};
use crate::job::{JobError, JobOutcome};
use crate::local::Sink;
use crate::raw_frames::{self, DecodeFailure, DecodedTrack};

/// How many bands of rows a frame is cut into for the workers. More bands
/// than workers keep each worker busy to the frame's end
const BANDS: usize = 32;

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

    /// Counts the pixels of one row. `max_e` holds each pixel's largest of
    /// R', G' and B'. `largest` is the row's largest R', G' and B'
    pub(crate) fn count_row(&mut self, max_e: &[f64], largest: [f64; 3], eotf: &PqEotf) {
        self.largest = larger_per_channel(self.largest, largest);
        for &e in max_e {
            let linear = eotf.linear(e);
            self.histogram[units_up(linear) as usize] += 1;
            self.sum += linear;
        }

        self.pixels += max_e.len() as u64;
    }

    /// Moves every pixel counted in `band` into the frame. `band` is left
    /// with none
    pub(crate) fn take_band(&mut self, band: &mut FrameStatistics) {
        for (count, taken) in self.histogram.iter_mut().zip(&mut band.histogram) {
            *count += mem::take(taken);
        }

        self.pixels += mem::take(&mut band.pixels);
        self.sum += mem::take(&mut band.sum);
        self.largest = larger_per_channel(self.largest, mem::take(&mut band.largest));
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

    /// Moves every pixel of `frame` into the scene. `frame` is left with
    /// none
    pub(crate) fn take_frame(&mut self, frame: &mut FrameStatistics) {
        for (count, taken) in self.histogram.iter_mut().zip(&mut frame.histogram) {
            *count += u64::from(mem::take(taken));
        }

        self.pixels += mem::take(&mut frame.pixels);
        self.sum += mem::take(&mut frame.sum);
        self.largest = larger_per_channel(self.largest, mem::take(&mut frame.largest));
    }

    /// Forgets every frame taken
    pub(crate) fn clear(&mut self) {
        self.histogram.fill(0);
        self.pixels = 0;
        self.sum = 0.0;
        self.largest = [0.0; 3];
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

/// What a measurement reads, and how the codes of its picture are read
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Measurement {
    pub(crate) input: PathBuf,
    pub(crate) format: StreamFormat,
    /// The Matroska track number. `None` is the first HEVC video track of
    /// a Matroska file. A bare stream ignores it
    pub(crate) track: Option<u64>,
    /// How a message names the track: `video #0`
    pub(crate) name: String,
    /// ffmpeg's filters on the decoded picture. An encoded track gets the
    /// encode's crop and scale. The picture measured is then the output's
    pub(crate) filters: Vec<String>,
    /// Whether the picture's black is at code 0 and its white at 1023. A
    /// limited range picture has them at 64 and 940
    pub(crate) full_range: bool,
    pub(crate) siting: ChromaSiting,
    /// The HDR10+ JSON the measurement writes
    pub(crate) output: PathBuf,
}

/// `measure` as a job's work. ffmpeg runs from the path `ffmpeg`
pub(crate) fn run(
    measurement: &Measurement,
    ffmpeg: &Path,
    sink: &Sink,
) -> Result<JobOutcome, JobError> {
    let progress = |p| sink.progress(p);
    // the job would report a panic as a failed conversion
    let measured = panic::catch_unwind(AssertUnwindSafe(|| {
        measure(measurement, ffmpeg, &progress, sink.cancel())
    }));
    let Ok(measured) = measured else {
        let errors = vec![format!("the measurement of {} panicked", measurement.name)];
        return Err(JobError::Measure { errors });
    };

    match measured {
        Ok(warnings) => Ok(dovi::job_outcome(warnings, sink)),
        Err(DecodeFailure::Pass(failure)) => Err(match dovi::job_error(failure, sink) {
            JobError::Conversion { errors } => JobError::Measure { errors },
            JobError::ConversionIo(error) => JobError::MeasureIo(error),
            error => error,
        }),
        Err(DecodeFailure::Ffmpeg { code, errors }) => Err(JobError::Failed { code, errors }),
    }
}

/// Measures the HDR10+ of `measurement`'s track and writes it as a JSON.
/// ffmpeg runs from the path `ffmpeg`. `progress` receives the share of
/// the source read. Once `cancel` is set, the decode stops. Returns the
/// warnings.
///
/// The JSON has an entry for each frame of the source. The decode leaves
/// out the RASL pictures of a CRA that starts the stream. Their entries
/// come first and take the first scene's values. The JSON is written
/// once every frame is measured, so a failed measurement leaves none
fn measure(
    measurement: &Measurement,
    ffmpeg: &Path,
    progress: &(dyn Fn(f32) + Sync),
    cancel: &AtomicBool,
) -> Result<Vec<String>, DecodeFailure> {
    let name = &measurement.name;
    let track = DecodedTrack {
        input: &measurement.input,
        format: measurement.format,
        track: measurement.track,
        name,
    };
    let filters = &measurement.filters;
    // the frames' size comes with the first frame
    let mut started: Option<MeasuringLoop> = None;
    let decoded = raw_frames::decode(
        ffmpeg,
        &track,
        filters,
        cancel,
        progress,
        &mut |size, frame| {
            let measuring = match &mut started {
                Some(measuring) => measuring,
                None => started.insert(MeasuringLoop::new(size, measurement)?),
            };
            measuring.add_frame(frame)
        },
    )?;

    let mut scenes = match started {
        Some(measuring) => measuring.finish()?,
        None => Vec::new(),
    };
    let Some(first) = scenes.first_mut() else {
        return Err(Failure::Stream(format!("the decode of {name} returned no frames")).into());
    };
    first.frames += decoded.leading as usize;

    let out = BufWriter::new(File::create(&measurement.output)?);
    let mut json = Hdr10PlusJsonWriter::new(out)?;
    for scene in &scenes {
        json.write_scene(&scene.values.luminance_parameters(), scene.frames)?;
    }

    json.finish()?;
    let leading =
        (decoded.leading > 0).then(|| measured_leading_frames_warning(name, decoded.leading));

    Ok(decoded.concealed.into_iter().chain(leading).collect())
}

/// The frames measured so far, and the workers that measure them
struct MeasuringLoop {
    to_rgb: YcbcrToRgb,
    eotf: PqEotf,
    blocks: LumaBlocks,
    shot_cuts: ShotCuts,
    bands: Vec<Band>,
    workers: ThreadPool,
    scenes: MeasuredScenes,
}

impl MeasuringLoop {
    /// The measurement of frames of `width` by `height`
    fn new(
        (width, height): (usize, usize),
        measurement: &Measurement,
    ) -> Result<MeasuringLoop, Failure> {
        let to_rgb = YcbcrToRgb::new(width, height, measurement.full_range, measurement.siting);
        let blocks = LumaBlocks::new(width, height);
        let workers = ThreadPoolBuilder::new()
            .thread_name(|worker| format!("measure {worker}"))
            .build()
            .map_err(|e| {
                Failure::Stream(format!("the measurement's workers did not start: {e}"))
            })?;

        Ok(MeasuringLoop {
            to_rgb,
            eotf: PqEotf::new(),
            blocks,
            shot_cuts: ShotCuts::new(blocks),
            bands: bands(&blocks, height),
            workers,
            scenes: MeasuredScenes::new(&measurement.name),
        })
    }

    /// Counts the pixels of the next frame and sums its blocks. Places the
    /// frame the detector has decided on into its scene
    fn add_frame(&mut self, frame: &[u8]) -> Result<(), Failure> {
        let MeasuringLoop {
            to_rgb,
            eotf,
            blocks,
            shot_cuts,
            bands,
            workers,
            scenes,
        } = self;
        let luma_plane = &frame[..to_rgb.luma_plane_len()];
        workers.install(|| {
            bands.par_iter_mut().for_each(|band| {
                to_rgb.each_row(frame, band.luma_rows.clone(), |max_e, largest| {
                    band.statistics.count_row(max_e, largest, eotf);
                });
                blocks.sum_block_rows(luma_plane, band.block_rows.clone(), &mut band.sums);
            });
        });

        let mut statistics = scenes.spare.pop().unwrap_or_else(FrameStatistics::new);
        let mut sums = Vec::with_capacity(blocks.len());
        for band in bands.iter_mut() {
            statistics.take_band(&mut band.statistics);
            sums.extend_from_slice(&band.sums);
        }

        scenes.undecided.push_back(statistics);
        match shot_cuts.add_frame(sums) {
            Some(opens_scene) => scenes.place_oldest(opens_scene, eotf),
            None => Ok(()),
        }
    }

    /// Places the last frames and ends the last scene. Returns every scene
    fn finish(self) -> Result<Vec<EndedScene>, Failure> {
        let MeasuringLoop {
            eotf,
            shot_cuts,
            mut scenes,
            ..
        } = self;
        for opens_scene in shot_cuts.finish() {
            scenes.place_oldest(opens_scene, &eotf)?;
        }

        scenes.end_scene(&eotf)?;

        Ok(scenes.ended)
    }
}

/// A band of a frame's rows, and what its worker counted in them
struct Band {
    luma_rows: Range<usize>,
    block_rows: Range<usize>,
    statistics: FrameStatistics,
    /// The luma sums of the band's blocks
    sums: Vec<u32>,
}

/// The bands a frame of `blocks` and `height` rows is cut into. A band
/// holds whole rows of blocks. The last band also holds the rows that fill
/// no block
fn bands(blocks: &LumaBlocks, height: usize) -> Vec<Band> {
    let block_row_count = blocks.rows();
    let count = BANDS.min(block_row_count).max(1);
    let band = |index: usize| {
        let block_rows = index * block_row_count / count..(index + 1) * block_row_count / count;
        let mut luma_rows = blocks.luma_rows(block_rows.clone());
        if index + 1 == count {
            luma_rows.end = height;
        }

        let sums = vec![0; block_rows.len() * blocks.columns()];
        Band {
            luma_rows,
            block_rows,
            statistics: FrameStatistics::new(),
            sums,
        }
    };

    (0..count).map(band).collect()
}

/// A scene's HDR10+ values and how many frames it has
struct EndedScene {
    values: Hdr10PlusValues,
    frames: usize,
}

/// The measured frames, placed into scenes as the detector decides where
/// each scene starts
struct MeasuredScenes {
    /// How a message names the track: `video #0`
    name: String,
    /// The frames not yet placed, oldest first
    undecided: VecDeque<FrameStatistics>,
    /// Frames emptied into their scene, to count the next frames in
    spare: Vec<FrameStatistics>,
    scene: SceneStatistics,
    scene_frames: usize,
    /// How many frames have been placed
    placed: usize,
    ended: Vec<EndedScene>,
}

impl MeasuredScenes {
    fn new(name: &str) -> MeasuredScenes {
        MeasuredScenes {
            name: name.to_owned(),
            undecided: VecDeque::new(),
            spare: Vec::new(),
            scene: SceneStatistics::new(),
            scene_frames: 0,
            placed: 0,
            ended: Vec::new(),
        }
    }

    /// Places the oldest undecided frame. When `opens_scene` is set, the
    /// scene before it ends first
    fn place_oldest(&mut self, opens_scene: bool, eotf: &PqEotf) -> Result<(), Failure> {
        let oldest = self.undecided.pop_front();
        let mut frame = oldest.expect("the detector decides only on a frame already added");
        if opens_scene {
            self.end_scene(eotf)?;
        }

        self.scene.take_frame(&mut frame);
        self.scene_frames += 1;
        self.placed += 1;
        self.spare.push(frame);

        Ok(())
    }

    /// Ends the scene of the frames placed since the last scene ended. A
    /// value that fails its check fails the measurement
    fn end_scene(&mut self, eotf: &PqEotf) -> Result<(), Failure> {
        if self.scene_frames == 0 {
            return Ok(());
        }

        let values = self.scene.hdr10plus_values(eotf).map_err(|reason| {
            let (name, first) = (&self.name, self.placed - self.scene_frames);
            let failed = format!("the HDR10+ of the scene at decoded frame {first} fails a check");
            Failure::Stream(format!("{name}: {failed}: {reason}"))
        })?;
        self.ended.push(EndedScene {
            values,
            frames: self.scene_frames,
        });
        self.scene.clear();
        self.scene_frames = 0;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use hdr10plus::metadata_json::MetadataJsonRoot;

    use super::*;
    use crate::testing::{dev_tool, lossless_hevc, open_gop_cut_at_cra};

    const NAME: &str = "video #0";

    /// The width and height of the test frames
    const SIZE: (usize, usize) = (64, 48);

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
            frame.count_row(&[e[0].max(e[1]).max(e[2])], e, eotf);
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
    fn the_bands_hold_every_row_once_in_order() {
        for (width, height) in [(3840, 1634), (1920, 1081), (64, 48), (7, 3)] {
            let blocks = LumaBlocks::new(width, height);
            let bands = bands(&blocks, height);
            let (mut luma_row, mut block_row) = (0, 0);

            for band in &bands {
                assert_eq!(band.luma_rows.start, luma_row, "{width}x{height}");
                assert_eq!(band.block_rows.start, block_row, "{width}x{height}");
                (luma_row, block_row) = (band.luma_rows.end, band.block_rows.end);
            }
            assert_eq!(luma_row, height, "{width}x{height}");
            assert_eq!(block_row, blocks.rows(), "{width}x{height}");
        }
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
        let values = scene_values(vec![frame(&[[0.0; 3]; 4], &eotf)], &eotf);

        assert_eq!(values.max_scl, [0; 3]);
        assert_eq!(values.average_max_rgb, 0);
        assert_eq!(values.distribution, [0, 0, 255, 0, 0, 0, 0, 0, 0]);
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

    /// Frames of `SIZE` with grey luma, yuv420p10le. The first `left`
    /// columns of a frame have luma `left_code`, the rest `right_code`
    fn grey_frames(count: usize, left: usize, (left_code, right_code): (u16, u16)) -> Vec<Vec<u8>> {
        let (width, height) = SIZE;
        let codes = |_| (0..width).map(|x| if x < left { left_code } else { right_code });
        let luma = (0..height).flat_map(codes);
        let chroma = std::iter::repeat_n(512_u16, 2 * width.div_ceil(2) * height.div_ceil(2));
        let frame: Vec<u8> = luma.chain(chroma).flat_map(u16::to_le_bytes).collect();

        vec![frame; count]
    }

    /// The measurement of the bare stream or Matroska file `input` into
    /// `output`
    fn measurement(input: &Path, format: StreamFormat, output: &Path) -> Measurement {
        Measurement {
            input: input.to_owned(),
            format,
            track: None,
            name: NAME.to_owned(),
            filters: Vec::new(),
            full_range: false,
            siting: ChromaSiting::TopLeft,
            output: output.to_owned(),
        }
    }

    /// Each frame of the JSON at `path`: its average, MaxSCL,
    /// distribution and scene
    fn json_frames(path: &Path) -> Vec<(u32, Vec<u32>, Vec<u32>, usize)> {
        let json = MetadataJsonRoot::from_file(path).unwrap();
        let entry = |frame: Hdr10PlusJsonMetadata| {
            let parameters = frame.luminance_parameters;
            let distribution = parameters.luminance_distributions.distribution_values;
            (
                parameters.average_rgb,
                parameters.max_scl,
                distribution,
                frame.scene_id,
            )
        };

        json.scene_info.into_iter().map(entry).collect()
    }

    #[test]
    fn a_lossless_source_measures_to_the_values_of_its_codes() {
        let Some(ffmpeg) = dev_tool("ffmpeg") else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let (input, output) = (dir.path().join("in.mkv"), dir.path().join("out.json"));
        // a shot of grey at 0.00999128 linear, then a shot of half that and
        // half grey at 0.16250588. Code 509 is the first grey, 769 the second
        let frames = [
            grey_frames(6, 64, (509, 509)),
            grey_frames(6, 32, (509, 769)),
        ]
        .concat();
        lossless_hevc(&ffmpeg, &frames, SIZE, "matroska", &input);

        let source = measurement(&input, StreamFormat::Matroska, &output);
        let warnings = measure(&source, &ffmpeg, &|_| {}, &AtomicBool::new(false)).unwrap();
        assert_eq!(warnings, Vec::<String>::new());

        let grey = vec![1_000, 0, 255, 1_000, 1_000, 1_000, 1_000, 1_000, 1_000];
        let halves = vec![1_000, 0, 255, 1_000, 1_000, 16_251, 16_251, 16_251, 16_251];
        let frame = |index: usize| match index {
            0..6 => (999, vec![1_000; 3], grey.clone(), 0),
            _ => (8_625, vec![16_251; 3], halves.clone(), 1),
        };
        assert_eq!(json_frames(&output), (0..12).map(frame).collect::<Vec<_>>());
    }

    #[test]
    fn the_frames_a_decode_leaves_out_take_the_first_scenes_values() {
        let Some(ffmpeg) = dev_tool("ffmpeg") else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let (input, output) = (dir.path().join("cut.hevc"), dir.path().join("out.json"));
        open_gop_cut_at_cra(&ffmpeg, &input);
        let not_cancelled = AtomicBool::new(false);
        let track = DecodedTrack {
            input: &input,
            format: StreamFormat::Raw,
            track: None,
            name: NAME,
        };
        let decoded = raw_frames::decode(
            &ffmpeg,
            &track,
            &[],
            &not_cancelled,
            &|_| {},
            &mut |_, _| Ok(()),
        )
        .unwrap();

        let source = measurement(&input, StreamFormat::Raw, &output);
        let warnings = measure(&source, &ffmpeg, &|_| {}, &not_cancelled).unwrap();
        assert_eq!(
            warnings,
            [measured_leading_frames_warning(NAME, decoded.leading)]
        );
        let frames = json_frames(&output);
        assert_eq!(frames.len() as u64, decoded.frames);
        let leading = decoded.leading as usize;
        let leading_entries = &frames[..leading];
        assert!(
            leading_entries
                .iter()
                .all(|frame| *frame == frames[leading]),
            "{frames:?}"
        );
    }

    #[tokio::test]
    async fn a_failed_decode_fails_the_job_as_ffmpegs_and_an_unread_source_as_the_measurements() {
        let Some(ffmpeg) = dev_tool("ffmpeg") else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let (garbage, output) = (dir.path().join("in.hevc"), dir.path().join("out.json"));
        std::fs::write(&garbage, vec![0x55; 4096]).unwrap();
        let missing = dir.path().join("missing.hevc");
        let outcome = |input: PathBuf| {
            let (ffmpeg, output) = (ffmpeg.clone(), output.clone());
            let measurement = measurement(&input, StreamFormat::Raw, &output);
            crate::local::spawn(move |sink| run(&measurement, &ffmpeg, sink))
                .handle
                .wait()
        };

        let failed = outcome(garbage).await;
        assert!(matches!(failed, Err(JobError::Failed { .. })), "{failed:?}");
        let unread = outcome(missing).await;
        assert!(matches!(unread, Err(JobError::MeasureIo(_))), "{unread:?}");
    }
}
