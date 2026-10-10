mod bars;
mod max_rgb;
mod scene_statistics;
mod shot_cuts;

use std::collections::VecDeque;
use std::fs::File;
use std::io::BufWriter;
use std::ops::Range;
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use rayon::prelude::*;
use rayon::{ThreadPool, ThreadPoolBuilder};

use bars::BandEdges;
pub(crate) use max_rgb::ChromaSiting;
use max_rgb::{PqEotf, YcbcrToRgb};
use scene_statistics::{BlockMeans, FrameStatistics, Hdr10PlusValues, SceneStatistics};
use shot_cuts::{LumaBlocks, ShotCuts};

use crate::backends::ffmpeg::measured_leading_frames_warning;
use crate::dovi::{self, BlockPeak, Failure, Hdr10PlusJsonWriter, StreamFormat};
use crate::job::{JobError, JobOutcome};
use crate::local::Sink;
use crate::raw_frames::{self, DecodeFailure, DecodedTrack};
use crate::spec::MeasuredBars;

/// How many bands of rows a frame is cut into for the workers. More bands
/// than workers keep each worker busy to the frame's end
const BANDS: usize = 32;

/// The largest 12-bit PQ code. It stands for 10 000 cd/m² in L1
const LARGEST_PQ_CODE: f64 = 4_095.0;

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
    pub(crate) bars: MeasuredBars,
    /// The HDR10+ JSON the measurement writes
    pub(crate) output: PathBuf,
    /// Where the measurement writes each scene's `BlockPeak`, for RPUs
    /// generated with the `brightest-block` peak. `None` when no RPUs are
    /// generated with it
    pub(crate) block_peaks: Option<PathBuf>,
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
/// once every frame is measured, so a failed measurement leaves none. The
/// block peaks are written after the JSON when `measurement.block_peaks`
/// is set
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
    if let Some(path) = &measurement.block_peaks {
        let peaks: Vec<BlockPeak> = scenes.iter().map(EndedScene::block_peak).collect();
        dovi::write_block_peaks(path, &peaks)?;
    }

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
        let edges = (measurement.bars == MeasuredBars::LeftOut).then(|| BandEdges::new(width));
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
            bands: bands(&blocks, height, edges),
            workers,
            scenes: MeasuredScenes::new(&measurement.name),
        })
    }

    /// Counts the pixels of the next frame and sums its blocks. Takes the
    /// frame's bars out of its counts when the measurement leaves them out.
    /// Places the frame the detector has decided on into its scene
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
                if let Some(edges) = &mut band.edges {
                    edges.clear();
                }

                to_rgb.each_row(frame, band.luma_rows.clone(), |max_e, largest| {
                    let black_row = band.statistics.count_row(max_e, largest, eotf);
                    band.block_means.add_row(max_e);
                    if let Some(edges) = &mut band.edges {
                        edges.add_row(black_row, max_e, eotf);
                    }
                });
                band.statistics.take_brightest_block(&mut band.block_means);
                blocks.sum_block_rows(luma_plane, band.block_rows.clone(), &mut band.sums);
            });
        });

        let mut statistics = scenes.spare.pop().unwrap_or_else(FrameStatistics::new);
        let mut sums = Vec::with_capacity(blocks.len());
        for band in bands.iter_mut() {
            statistics.take_band(&mut band.statistics);
            sums.extend_from_slice(&band.sums);
        }

        let edges: Vec<&BandEdges> = bands
            .iter()
            .filter_map(|band| band.edges.as_ref())
            .collect();
        if !edges.is_empty() {
            statistics.leave_out(bars::frame_bars(&edges));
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
    block_means: BlockMeans,
    /// The band's black edges, when the frame's bars are left out
    edges: Option<BandEdges>,
    /// The luma sums of the band's blocks
    sums: Vec<u32>,
}

/// The bands a frame of `blocks` and `height` rows is cut into. A band
/// holds whole rows of blocks. The last band also holds the rows that fill
/// no block. Each band holds its own clone of `edges`
fn bands(blocks: &LumaBlocks, height: usize, edges: Option<BandEdges>) -> Vec<Band> {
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
            block_means: BlockMeans::new(blocks),
            edges: edges.clone(),
            sums,
        }
    };

    (0..count).map(band).collect()
}

/// A scene's HDR10+ values, its brightest block and how many frames it
/// has
struct EndedScene {
    values: Hdr10PlusValues,
    /// The largest block mean of the pixels' largest of R', G' and B'
    brightest_block: f64,
    frames: usize,
}

impl EndedScene {
    /// The scene's brightest block as the generated shot takes it
    fn block_peak(&self) -> BlockPeak {
        BlockPeak {
            frames: self.frames,
            max_pq: (self.brightest_block * LARGEST_PQ_CODE).round() as u16,
        }
    }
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
            brightest_block: self.scene.brightest_block(),
            frames: self.scene_frames,
        });
        self.scene.clear();
        self.scene_frames = 0;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use hdr10plus::metadata_json::{Hdr10PlusJsonMetadata, MetadataJsonRoot};

    use super::*;
    use crate::testing::{dev_tool, lossless_hevc, open_gop_cut_at_cra};

    const NAME: &str = "video #0";

    /// The width and height of the test frames
    const SIZE: (usize, usize) = (64, 48);

    #[test]
    fn the_bands_hold_every_row_once_in_order() {
        for (width, height) in [(3840, 1634), (1920, 1081), (64, 48), (7, 3)] {
            let blocks = LumaBlocks::new(width, height);
            let bands = bands(&blocks, height, None);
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

    /// Frames of `SIZE` with grey luma, yuv420p10le. The first `left`
    /// columns of a frame have luma `left_code`, the rest `right_code`
    fn grey_frames(count: usize, left: usize, (left_code, right_code): (u16, u16)) -> Vec<Vec<u8>> {
        let (width, height) = SIZE;
        let frame = frame_of(
            width,
            height,
            |x, _| if x < left { left_code } else { right_code },
        );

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
            bars: MeasuredBars::LeftOut,
            output: output.to_owned(),
            block_peaks: None,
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

    /// A frame of `width` by `height`, yuv420p10le with grey chroma. `luma`
    /// gives each pixel's code from its column and row
    fn frame_of(width: usize, height: usize, luma: impl Fn(usize, usize) -> u16) -> Vec<u8> {
        let positions = (0..height).flat_map(|y| (0..width).map(move |x| (x, y)));
        let luma_codes = positions.map(|(x, y)| luma(x, y));
        let chroma = std::iter::repeat_n(512_u16, 2 * width.div_ceil(2) * height.div_ceil(2));

        luma_codes
            .chain(chroma)
            .flat_map(u16::to_le_bytes)
            .collect()
    }

    /// The values of each scene of `frames`, measured at `size` with `bars`
    fn scene_values(
        frames: &[Vec<u8>],
        size: (usize, usize),
        bars: MeasuredBars,
    ) -> Vec<Hdr10PlusValues> {
        let unread = Path::new("in.mkv");
        let mut source = measurement(unread, StreamFormat::Matroska, Path::new("out.json"));
        source.bars = bars;
        let mut measuring = MeasuringLoop::new(size, &source).unwrap();
        for frame in frames {
            measuring.add_frame(frame).unwrap();
        }

        let scenes = measuring.finish().unwrap();
        scenes.into_iter().map(|scene| scene.values).collect()
    }

    #[test]
    fn a_frame_without_its_bars_measures_as_its_picture_cropped() {
        let picture = |x: usize, y: usize| 400 + ((7 * x + 13 * y) % 300) as u16;
        // bars of 8 rows and pillars of 8 columns, black at code 64 and
        // at 65, which is in unit 1
        let boxed = |x: usize, y: usize| match (x.checked_sub(8), y.checked_sub(8)) {
            (Some(x), Some(y)) if x < 48 && y < 32 => picture(x, y),
            _ => 64 + u16::from((x + y).is_multiple_of(5)),
        };
        let frames = vec![frame_of(64, 48, boxed); 4];
        let cropped = vec![frame_of(48, 32, picture); 4];

        let left_out = scene_values(&frames, (64, 48), MeasuredBars::LeftOut);
        let picture_alone = scene_values(&cropped, (48, 32), MeasuredBars::Counted);
        assert_eq!(left_out, picture_alone);
        let counted = scene_values(&frames, (64, 48), MeasuredBars::Counted);
        assert_ne!(counted, picture_alone);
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

        let mut source = measurement(&input, StreamFormat::Matroska, &output);
        let block_peaks = dir.path().join("peaks.json");
        source.block_peaks = Some(block_peaks.clone());
        let warnings = measure(&source, &ffmpeg, &|_| {}, &AtomicBool::new(false)).unwrap();
        assert_eq!(warnings, Vec::<String>::new());

        // the first grey is just below 100 cd/m²
        let grey = vec![1_000, 1_000, 100, 1_000, 1_000, 1_000, 1_000, 1_000, 1_000];
        let halves = vec![
            1_000, 16_251, 50, 1_000, 1_000, 16_251, 16_251, 16_251, 16_251,
        ];
        let frame = |index: usize| match index {
            0..6 => (999, vec![1_000; 3], grey.clone(), 0),
            _ => (8_625, vec![16_251; 3], halves.clone(), 1),
        };
        assert_eq!(json_frames(&output), (0..12).map(frame).collect::<Vec<_>>());

        // a block of the 64-wide picture is one pixel. Code 509 is E' 0.508,
        // 769 is 0.805
        let peaks: Vec<BlockPeak> =
            serde_json::from_slice(&std::fs::read(&block_peaks).unwrap()).unwrap();
        let expected = [
            BlockPeak {
                frames: 6,
                max_pq: 2_080,
            },
            BlockPeak {
                frames: 6,
                max_pq: 3_296,
            },
        ];
        assert_eq!(peaks, expected);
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
