mod bars;
mod max_lms;
mod max_rgb;
mod pq;
mod scene_statistics;
mod shot_cuts;

use std::collections::VecDeque;
use std::fs::File;
use std::io::BufWriter;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use rayon::prelude::*;
use rayon::{ThreadPool, ThreadPoolBuilder};

use bars::BandEdges;
use max_lms::MaxLms;
pub(crate) use max_rgb::ChromaSiting;
use max_rgb::YcbcrToRgb;
use pq::PqEotf;
use scene_statistics::{BlockMeans, FrameStatistics, Hdr10PlusValues, SceneStatistics};
use shot_cuts::{LumaBlocks, ShotCuts};

use crate::backends::ffmpeg::{HardwareDecoder, measured_leading_frames_warning};
use crate::dovi::{self, Failure, Hdr10PlusJsonWriter, MeasuredLevel1, StreamFormat};
use crate::job::{JobError, JobOutcome};
use crate::local::Sink;
use crate::raw_frames::{self, DecodeFailure, DecodedTrack, DecodedWork, DecodingStep};

/// How many bands of rows a frame is cut into for the workers. More bands
/// than workers keep each worker busy to the frame's end
const BANDS: usize = 32;

/// The largest 12-bit PQ code. It stands for 10 000 cd/m² in L1
const LARGEST_PQ_CODE: f64 = 4_095.0;

/// What a measurement decodes, and how it measures the decoded picture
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
    /// The track's width and height. `None` when the container crops the
    /// track
    pub(crate) size: Option<(usize, usize)>,
    pub(crate) picture: MeasuredPicture,
    pub(crate) files: MeasuredFiles,
}

/// How a measured picture's codes are read
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct MeasuredPicture {
    /// Whether the picture's black is at code 0 and its white at 1023. A
    /// limited range picture has them at 64 and 940
    pub(crate) full_range: bool,
    pub(crate) siting: ChromaSiting,
}

/// The files a measurement writes
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct MeasuredFiles {
    /// The HDR10+ JSON
    pub(crate) json: PathBuf,
    /// Each scene's `MeasuredLevel1`, for RPUs generated from the
    /// measurement. `None` when no RPUs are generated from it
    pub(crate) level1: Option<PathBuf>,
}

/// The measurement's work and errors, as a job names them
const MEASURING: DecodingStep = DecodingStep {
    work: "measurement",
    failed: |errors| JobError::Measure { errors },
    io: JobError::MeasureIo,
};

/// `measure` as a job's work, on the decoder that `run_on_decoder` picks
/// by `gpu`. ffmpeg runs from the path `ffmpeg`
pub(crate) fn run(
    measurement: &Measurement,
    ffmpeg: &Path,
    gpu: Option<&str>,
    sink: &Sink,
) -> Result<JobOutcome, JobError> {
    let progress = |p| sink.progress(p);
    raw_frames::run_on_decoder(
        ffmpeg,
        gpu,
        MEASURING,
        &measurement.name,
        sink,
        |hardware| measure(measurement, ffmpeg, hardware, &progress, sink.cancel()),
    )
}

/// Measures the HDR10+ of `measurement`'s track and writes it as a JSON.
/// ffmpeg runs from the path `ffmpeg`. `hardware` decodes the track when
/// it is set. `progress` receives the share of the source read. Once
/// `cancel` is set, the decode stops.
///
/// The JSON has an entry for each frame of the source. The decode leaves
/// out the RASL pictures of a CRA that starts the stream. Their entries
/// come first and take the first scene's values
fn measure(
    measurement: &Measurement,
    ffmpeg: &Path,
    hardware: Option<&HardwareDecoder>,
    progress: &(dyn Fn(f32) + Sync),
    cancel: &AtomicBool,
) -> Result<DecodedWork, DecodeFailure> {
    let name = &measurement.name;
    let track = DecodedTrack {
        input: &measurement.input,
        format: measurement.format,
        track: measurement.track,
        name,
        uncropped: false,
        size: measurement.size,
    };
    let mut measuring = FrameMeasurement::new(name, measurement.picture, &measurement.files);
    let decoded = raw_frames::decode(
        ffmpeg,
        &track,
        &measurement.filters,
        hardware,
        cancel,
        progress,
        &mut |size, frame| measuring.add_frame(size, frame),
    )?;
    measuring.write(decoded.leading)?;

    let leading =
        (decoded.leading > 0).then(|| measured_leading_frames_warning(name, decoded.leading));

    Ok(DecodedWork {
        warnings: decoded.concealed.into_iter().chain(leading).collect(),
        software_fallback: decoded.software_fallback,
    })
}

/// A measurement of frames handed to it one at a time, in display order.
/// It writes nothing before `write`, so a failed measurement leaves no JSON
pub(crate) struct FrameMeasurement<'a> {
    /// How a message names the track: `video #0`
    name: &'a str,
    picture: MeasuredPicture,
    files: &'a MeasuredFiles,
    /// `None` until the first frame gives the frames' size
    started: Option<MeasuringLoop>,
}

impl<'a> FrameMeasurement<'a> {
    pub(crate) fn new(
        name: &'a str,
        picture: MeasuredPicture,
        files: &'a MeasuredFiles,
    ) -> FrameMeasurement<'a> {
        FrameMeasurement {
            name,
            picture,
            files,
            started: None,
        }
    }

    /// Measures the next frame. `size` is its width and height
    pub(crate) fn add_frame(&mut self, size: (usize, usize), frame: &[u8]) -> Result<(), Failure> {
        let measuring = match &mut self.started {
            Some(measuring) => measuring,
            None => (self.started).insert(MeasuringLoop::new(size, self.name, self.picture)?),
        };

        measuring.add_frame(frame)
    }

    /// Writes the HDR10+ JSON of the frames measured. The `leading` frames
    /// before the first measured one take the first scene's values. Each
    /// scene's L1 values are written after the JSON when the files name one
    /// for them. Fails when no frame came
    pub(crate) fn write(self, leading: u64) -> Result<(), Failure> {
        let name = self.name;
        let mut scenes = match self.started {
            Some(measuring) => measuring.finish()?,
            None => Vec::new(),
        };
        let Some(first) = scenes.first_mut() else {
            return Err(Failure::Stream(format!(
                "the measurement of {name} got no frames"
            )));
        };
        first.frames += leading as usize;

        let out = BufWriter::new(File::create(&self.files.json)?);
        let mut json = Hdr10PlusJsonWriter::new(out)?;
        for scene in &scenes {
            json.write_scene(&scene.values.luminance_parameters(), scene.frames)?;
        }

        json.finish()?;
        if let Some(path) = &self.files.level1 {
            let level1: Vec<MeasuredLevel1> = scenes.iter().map(EndedScene::level1).collect();
            dovi::write_measured_level1(path, &level1)?;
        }

        Ok(())
    }
}

/// The frames measured so far, and the workers that measure them
struct MeasuringLoop {
    to_rgb: YcbcrToRgb,
    eotf: PqEotf,
    lms: MaxLms,
    blocks: LumaBlocks,
    shot_cuts: ShotCuts,
    /// The block sums of the frame being added. The detector hands back
    /// the buffer of the frame before
    block_sums: Vec<u32>,
    bands: Vec<Band>,
    workers: ThreadPool,
    scenes: MeasuredScenes,
}

impl MeasuringLoop {
    /// The measurement of `picture`'s frames of `width` by `height`.
    /// `name` is how a message names the track
    fn new(
        (width, height): (usize, usize),
        name: &str,
        picture: MeasuredPicture,
    ) -> Result<MeasuringLoop, Failure> {
        let to_rgb = YcbcrToRgb::new(width, height, picture.full_range, picture.siting);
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
            lms: MaxLms::new(),
            blocks,
            shot_cuts: ShotCuts::new(blocks),
            block_sums: Vec::with_capacity(blocks.len()),
            bands: bands(&blocks, width, height),
            workers,
            scenes: MeasuredScenes::new(name),
        })
    }

    /// Counts the pixels of the next frame and sums its blocks. Takes the
    /// frame's bars out of its counts. Places the frame the detector has
    /// decided on into its scene
    fn add_frame(&mut self, frame: &[u8]) -> Result<(), Failure> {
        let MeasuringLoop {
            to_rgb,
            eotf,
            lms,
            blocks,
            shot_cuts,
            block_sums,
            bands,
            workers,
            scenes,
        } = self;
        let luma_plane = &frame[..to_rgb.luma_plane_len()];
        workers.install(|| {
            bands.par_iter_mut().for_each(|band| {
                band.edges.clear();
                to_rgb.each_row(frame, band.luma_rows.clone(), eotf, lms, |row| {
                    let black_row = band.statistics.count_row(row);
                    band.block_means.add_row(row.max_e);
                    band.edges.add_row(black_row, row);
                });
                band.statistics.take_brightest_block(&mut band.block_means);
                blocks.sum_block_rows(luma_plane, band.block_rows.clone(), &mut band.sums);
            });
        });

        let mut statistics = scenes.spare.pop().unwrap_or_else(FrameStatistics::new);
        block_sums.clear();
        for band in bands.iter_mut() {
            statistics.take_band(&mut band.statistics);
            block_sums.extend_from_slice(&band.sums);
        }

        let edges: Vec<&BandEdges> = bands.iter().map(|band| &band.edges).collect();
        statistics.leave_out(bars::frame_bars(&edges));

        scenes.undecided.push_back(statistics);
        match shot_cuts.add_frame(block_sums) {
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
    edges: BandEdges,
    /// The luma sums of the band's blocks
    sums: Vec<u32>,
}

/// The bands a frame of `width` by `height` is cut into. A band holds whole
/// rows of `blocks`. The last band also holds the rows that fill no block
fn bands(blocks: &LumaBlocks, width: usize, height: usize) -> Vec<Band> {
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
            edges: BandEdges::new(width),
            sums,
        }
    };

    (0..count).map(band).collect()
}

/// A scene's HDR10+ values, the values its L1 takes and how many frames
/// it has
struct EndedScene {
    values: Hdr10PlusValues,
    /// The largest block mean of the pixels' largest of R', G' and B'
    brightest_block: f64,
    /// The mean of the pixels' largest of L', M' and S'
    mean_max_lms: f64,
    frames: usize,
}

impl EndedScene {
    /// The scene's L1 values as the generated shot takes them
    fn level1(&self) -> MeasuredLevel1 {
        let code = |e: f64| (e * LARGEST_PQ_CODE).round() as u16;

        MeasuredLevel1 {
            frames: self.frames,
            max_pq: code(self.brightest_block),
            avg_pq: code(self.mean_max_lms),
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
            mean_max_lms: self.scene.mean_max_lms(),
            frames: self.scene_frames,
        });
        self.scene.clear();
        self.scene_frames = 0;

        Ok(())
    }
}

/// Every SIMD level the CPU runs. The tests compare each with the scalar
/// code
#[cfg(test)]
fn simd_levels() -> Vec<fearless_simd::Level> {
    use fearless_simd::Level;

    let best = Level::new();
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    let levels = [
        best.as_avx512().map(Level::Avx512),
        best.as_avx2().map(Level::Avx2),
        best.as_sse4_2().map(Level::Sse4_2),
        best.as_sse2().map(Level::Sse2),
    ]
    .into_iter()
    .flatten()
    .collect();
    #[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
    let levels = vec![best];

    levels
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
            let bands = bands(&blocks, width, height);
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
            size: None,
            picture: MeasuredPicture {
                full_range: false,
                siting: ChromaSiting::TopLeft,
            },
            files: MeasuredFiles {
                json: output.to_owned(),
                level1: None,
            },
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

    /// Each scene of `frames`, measured at `size`
    fn scenes(frames: &[Vec<u8>], size: (usize, usize)) -> Vec<EndedScene> {
        let unread = Path::new("in.mkv");
        let source = measurement(unread, StreamFormat::Matroska, Path::new("out.json"));
        let mut measuring = MeasuringLoop::new(size, NAME, source.picture).unwrap();
        for frame in frames {
            measuring.add_frame(frame).unwrap();
        }

        measuring.finish().unwrap()
    }

    #[test]
    fn a_frame_with_bars_measures_as_its_picture_cropped() {
        let picture = |x: usize, y: usize| 400 + ((7 * x + 13 * y) % 300) as u16;
        // bars of 8 rows and pillars of 8 columns, black at code 64 and
        // at 65, which is in unit 1
        let boxed = |x: usize, y: usize| match (x.checked_sub(8), y.checked_sub(8)) {
            (Some(x), Some(y)) if x < 48 && y < 32 => picture(x, y),
            _ => 64 + u16::from((x + y).is_multiple_of(5)),
        };
        let frames = vec![frame_of(64, 48, boxed); 4];
        let cropped = vec![frame_of(48, 32, picture); 4];

        let boxed_scenes = scenes(&frames, (64, 48));
        let cropped_scenes = scenes(&cropped, (48, 32));
        assert_eq!((boxed_scenes.len(), cropped_scenes.len()), (1, 1));
        assert_eq!(boxed_scenes[0].values, cropped_scenes[0].values);
        let means = (boxed_scenes[0].mean_max_lms, cropped_scenes[0].mean_max_lms);
        assert!((means.0 - means.1).abs() < 1e-12, "{means:?}");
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
        let level1 = dir.path().join("level1.json");
        source.files.level1 = Some(level1.clone());
        let measured = measure(&source, &ffmpeg, None, &|_| {}, &AtomicBool::new(false)).unwrap();
        assert_eq!(measured.warnings, Vec::<String>::new());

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
        // 769 is 0.805. A grey's largest of L', M' and S' is its E'
        let measured: Vec<MeasuredLevel1> =
            serde_json::from_slice(&std::fs::read(&level1).unwrap()).unwrap();
        let expected = [
            MeasuredLevel1 {
                frames: 6,
                max_pq: 2_080,
                avg_pq: 2_080,
            },
            MeasuredLevel1 {
                frames: 6,
                max_pq: 3_296,
                avg_pq: 2_688,
            },
        ];
        assert_eq!(measured, expected);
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
            uncropped: false,
            size: None,
        };
        let decoded = raw_frames::decode(
            &ffmpeg,
            &track,
            &[],
            None,
            &not_cancelled,
            &|_| {},
            &mut |_, _| Ok(()),
        )
        .unwrap();

        let source = measurement(&input, StreamFormat::Raw, &output);
        let measured = measure(&source, &ffmpeg, None, &|_| {}, &not_cancelled).unwrap();
        assert_eq!(
            measured.warnings,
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
            crate::local::spawn(move |sink| run(&measurement, &ffmpeg, None, sink))
                .handle
                .wait()
        };

        let failed = outcome(garbage).await;
        assert!(matches!(failed, Err(JobError::Failed { .. })), "{failed:?}");
        let unread = outcome(missing).await;
        assert!(matches!(unread, Err(JobError::MeasureIo(_))), "{unread:?}");
    }
}
