mod bars;
#[cfg(test)]
pub(crate) mod command_line_measure_tests;
mod cpu_kernel;
mod frame_planes;
mod gpu_counts;
mod gpu_kernel;
#[cfg(test)]
mod gpu_kernel_tests;
mod max_lms;
mod max_rgb;
mod measuring_gpu;
mod pq;
mod scene_statistics;
#[cfg_attr(target_os = "macos", path = "no_shared_gpu.rs")]
mod shared_gpu;
#[cfg(all(test, not(target_os = "macos")))]
mod shared_gpu_tests;
mod shot_cuts;

use std::collections::VecDeque;
use std::fs::File;
use std::io::BufWriter;
use std::mem;
use std::path::PathBuf;

use remuxkit_ffmpeg::decode::DecodedFrame;

use cpu_kernel::CpuKernel;
use frame_planes::TakenFrame;
pub(crate) use frame_planes::{FramePlanes, HeldFrame, PlaneLayout};
use gpu_counts::GpuCounts;
pub(crate) use gpu_kernel::GpuFailure;
use gpu_kernel::{GpuKernel, KernelGpu};
use max_lms::MaxLms;
pub(crate) use max_rgb::ChromaSiting;
use max_rgb::YcbcrToRgb;
pub(crate) use measuring_gpu::{
    CPU_AFTER_GPU_FAILED, GpuMeasuring, MeasuringGpu, measuring_device_name, measuring_gpu,
};
use pq::PqEotf;
pub(crate) use scene_statistics::Hdr10PlusValues;
use scene_statistics::{FrameStatistics, SceneStatistics};
use shot_cuts::{LumaBlocks, ShotCuts};

use crate::dovi::{self, Failure, Hdr10PlusJsonWriter, MeasuredLevel1, StreamFormat};
use crate::raw_frames::DecodedTrack;
use crate::spec::VideoCodec;

/// The largest 12-bit PQ code. It stands for 10 000 cd/m² in L1
const LARGEST_PQ_CODE: f64 = 4_095.0;

/// What a measurement decodes, and how it measures the decoded picture
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Measurement {
    pub(crate) input: PathBuf,
    pub(crate) format: StreamFormat,
    /// It picks the track's decoder and the feed's reader of the track
    pub(crate) codec: VideoCodec,
    /// The Matroska track number, or the MP4 track's `tkhd` track_ID.
    /// `None` is the first video track of `codec` in a Matroska or an MP4
    /// file. A bare stream and an IVF file ignore it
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

impl Measurement {
    /// The track the measurement decodes
    pub(crate) fn decoded_track(&self) -> DecodedTrack<'_> {
        DecodedTrack {
            input: &self.input,
            format: self.format,
            codec: self.codec,
            track: self.track,
            name: &self.name,
            uncropped: false,
            size: self.size,
        }
    }
}

/// How many frames `FrameMeasurement::add_held_frame` holds at most. The
/// GPU kernel keeps one in each slot. It holds one more while it waits for a
/// free slot
pub(crate) const HELD_FRAMES: usize = gpu_kernel::FRAMES_IN_FLIGHT + 1;

/// How a measured picture's codes are read
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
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

/// Why a measurement of frames stopped short
#[derive(Debug)]
pub(crate) enum MeasureFailure {
    /// The frames or the files failed the measurement
    Measure(Failure),
    /// The GPU failed while it held the only copies of frames: frames
    /// copied from their decoder's images on the GPU. Only a new decode can
    /// measure them
    GpuLost(GpuFailure),
}

impl From<Failure> for MeasureFailure {
    fn from(failure: Failure) -> MeasureFailure {
        MeasureFailure::Measure(failure)
    }
}

impl From<MeasureFailure> for Failure {
    fn from(failure: MeasureFailure) -> Failure {
        match failure {
            MeasureFailure::Measure(failure) => failure,
            MeasureFailure::GpuLost(failure) => {
                Failure::Stream(format!("the GPU lost decoded frames ({failure})"))
            }
        }
    }
}

/// A measurement of frames handed to it one at a time, in display order
pub(crate) struct FrameMeasurement<'a> {
    /// How a message names the track: `video #0`
    name: &'a str,
    picture: MeasuredPicture,
    /// The GPU the kernel runs on. `None` measures on the CPU
    gpu: Option<&'a MeasuringGpu>,
    /// `None` until the first frame gives the frames' size and layout
    started: Option<MeasuringLoop>,
}

impl<'a> FrameMeasurement<'a> {
    pub(crate) fn new(
        name: &'a str,
        picture: MeasuredPicture,
        gpu: Option<&'a MeasuringGpu>,
    ) -> FrameMeasurement<'a> {
        FrameMeasurement {
            name,
            picture,
            gpu,
            started: None,
        }
    }

    /// Measures the next frame, `frame` of `size`, as `FramePlanes::packed`
    /// reads it. A GPU that fails leaves the frames in memory to the CPU,
    /// so no frame is lost
    pub(crate) fn add_packed_frame(
        &mut self,
        size: (usize, usize),
        frame: &[u8],
    ) -> Result<(), Failure> {
        let packed = TakenFrame::Packed { bytes: frame, size };
        self.add_taken_frame(packed).map_err(Failure::from)
    }

    /// Measures the next frame. `frame` is dropped once it is counted. Up to
    /// `HELD_FRAMES` frames are held at once
    pub(crate) fn add_held_frame(
        &mut self,
        frame: Box<dyn HeldFrame>,
    ) -> Result<(), MeasureFailure> {
        self.add_taken_frame(TakenFrame::Held(frame))
    }

    /// Measures the next frame, whose picture stays in its decoder's image
    /// on the device that the measuring GPU shares. `frame` is dropped once
    /// it is copied
    pub(crate) fn add_image_frame(&mut self, frame: DecodedFrame) -> Result<(), MeasureFailure> {
        self.add_taken_frame(TakenFrame::InImage(frame))
    }

    /// Measures `frame`. Fails when its size or the layout of its planes is
    /// not the first frame's
    fn add_taken_frame(&mut self, frame: TakenFrame<'_>) -> Result<(), MeasureFailure> {
        let (size, layout) = frame.size_and_layout();
        let measuring = match &mut self.started {
            Some(measuring) if measuring.conversion.size != size => {
                let (width, height) = size;
                return Err(MeasureFailure::Measure(Failure::Stream(format!(
                    "a frame of {} changes the picture's size to {width}x{height}",
                    self.name
                ))));
            }
            Some(measuring) if measuring.layout != layout => {
                return Err(MeasureFailure::Measure(Failure::Stream(format!(
                    "a frame of {} changes the picture's sample layout",
                    self.name
                ))));
            }
            Some(measuring) => measuring,
            None => {
                let gpu = self.gpu.map(MeasuringGpu::kernel_gpu);
                let started = MeasuringLoop::new(size, layout, self.name, self.picture, gpu)?;
                (self.started).insert(started)
            }
        };

        measuring.add_frame(frame)
    }

    /// Whether the CPU kernel measures in place of a GPU kernel that failed
    pub(crate) fn left_the_gpu(&self) -> bool {
        (self.started.as_ref()).is_some_and(|measuring| measuring.gpu_fallback.is_some())
    }

    /// Places the frames still undecided into their scenes. No scene comes
    /// back when no frame came
    pub(crate) fn finish(self) -> Result<FinishedMeasurement, MeasureFailure> {
        let Some(measuring) = self.started else {
            return Ok(FinishedMeasurement {
                scenes: Vec::new(),
                gpu_fallback: None,
            });
        };
        let finished = measuring.finish()?;

        Ok(FinishedMeasurement {
            scenes: finished.scenes.iter().map(EndedScene::measured).collect(),
            gpu_fallback: (finished.gpu_fallback).map(|fallback| fallback.warning(self.name)),
        })
    }
}

/// The scenes of a finished measurement
pub(crate) struct FinishedMeasurement {
    pub(crate) scenes: Vec<MeasuredScene>,
    /// The warning of a GPU that left frames to the CPU
    pub(crate) gpu_fallback: Option<String>,
}

/// A measured scene's values, as integers. They cross from a measuring
/// child to its parent. Floats would not survive JSON bit for bit
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct MeasuredScene {
    pub(crate) values: Hdr10PlusValues,
    /// The scene's L1, with its frame count
    pub(crate) level1: MeasuredLevel1,
}

/// Writes the HDR10+ JSON of `scenes`, the measured scenes of the track
/// `name`, to `files`. The `leading` frames before the first measured one
/// take the first scene's values. Each scene's L1 values are written after
/// the JSON when the files name one for them. Fails when no scene came,
/// before it creates the JSON
pub(crate) fn write_measured_scenes(
    name: &str,
    files: &MeasuredFiles,
    mut scenes: Vec<MeasuredScene>,
    leading: u64,
) -> Result<(), Failure> {
    let Some(first) = scenes.first_mut() else {
        return Err(Failure::Stream(format!(
            "the measurement of {name} got no frames"
        )));
    };
    first.level1.frames += leading as usize;

    let out = BufWriter::new(File::create(&files.json)?);
    let mut json = Hdr10PlusJsonWriter::new(out)?;
    for scene in &scenes {
        json.write_scene(&scene.values.luminance_parameters(), scene.level1.frames)?;
    }

    json.finish()?;
    if let Some(path) = &files.level1 {
        let level1: Vec<MeasuredLevel1> = scenes.iter().map(|scene| scene.level1).collect();
        dovi::write_measured_level1(path, &level1)?;
    }

    Ok(())
}

/// How a frame's codes become what the measurement counts. Both kernels
/// take their tables from it
struct CodeConversion {
    to_rgb: YcbcrToRgb,
    eotf: PqEotf,
    lms: MaxLms,
    blocks: LumaBlocks,
    /// The frames' width and height
    size: (usize, usize),
}

impl CodeConversion {
    /// The conversion of `picture`'s frames of `width` by `height`
    fn new((width, height): (usize, usize), picture: MeasuredPicture) -> CodeConversion {
        CodeConversion {
            to_rgb: YcbcrToRgb::new(width, height, picture.full_range, picture.siting),
            eotf: PqEotf::new(),
            lms: MaxLms::new(),
            blocks: LumaBlocks::new(width, height),
            size: (width, height),
        }
    }
}

/// The kernel that counts the pixels of each frame
enum FrameKernel {
    Cpu(CpuKernel),
    Gpu(Box<GpuKernel>),
}

/// What a measuring loop found once its last frame was placed
struct FinishedLoop {
    scenes: Vec<EndedScene>,
    /// The GPU kernel's failure, when it left frames to the CPU kernel
    gpu_fallback: Option<GpuFallback>,
}

/// A GPU kernel that failed, and the frames the CPU kernel took over
#[derive(Debug)]
struct GpuFallback {
    failure: GpuFailure,
    /// The first frame the CPU kernel measured. Frame 0 when the GPU
    /// kernel did not start
    first_cpu_frame: usize,
}

impl GpuFallback {
    /// The job's warning of the fallback. `name` is how a message names
    /// the track
    fn warning(&self, name: &str) -> String {
        let failure = &self.failure;
        match self.first_cpu_frame {
            0 => format!(
                "{name}: the GPU did not measure the HDR10+ ({failure}), so the CPU measured it"
            ),
            frame => format!(
                "{name}: the GPU stopped measuring the HDR10+ at decoded frame {frame} ({failure}), so the CPU measured the rest"
            ),
        }
    }
}

/// The frames measured so far, and the kernel that measures them
struct MeasuringLoop {
    conversion: CodeConversion,
    /// The layout every frame must have
    layout: PlaneLayout,
    kernel: FrameKernel,
    /// The GPU kernel's failure, when it left frames to the CPU kernel
    gpu_fallback: Option<GpuFallback>,
    /// How many frames were added
    frames: usize,
    scenes: MeasuredScenes,
}

impl MeasuringLoop {
    /// The measurement of `picture`'s frames of `size`, whose samples lie
    /// in their planes as `layout` says. `name` is how a message names the
    /// track. The GPU kernel measures on `gpu` when it is set and the kernel
    /// starts there. The CPU kernel measures otherwise
    fn new(
        size: (usize, usize),
        layout: PlaneLayout,
        name: &str,
        picture: MeasuredPicture,
        gpu: Option<KernelGpu<'_>>,
    ) -> Result<MeasuringLoop, Failure> {
        let conversion = CodeConversion::new(size, picture);
        let started = gpu.map(|gpu| GpuKernel::new(gpu, &conversion, layout));
        let (kernel, gpu_fallback) = match started {
            Some(Ok(gpu)) => (FrameKernel::Gpu(Box::new(gpu)), None),
            Some(Err(failure)) => {
                let fallback = GpuFallback {
                    failure,
                    first_cpu_frame: 0,
                };
                (
                    FrameKernel::Cpu(CpuKernel::new(&conversion)?),
                    Some(fallback),
                )
            }
            None => (FrameKernel::Cpu(CpuKernel::new(&conversion)?), None),
        };

        Ok(MeasuringLoop {
            layout,
            kernel,
            gpu_fallback,
            frames: 0,
            scenes: MeasuredScenes::new(name, conversion.blocks),
            conversion,
        })
    }

    /// Counts the pixels of the next frame and sums its blocks. Takes the
    /// frame's bars out of its counts. Places the frame the detector has
    /// decided on into its scene. With the GPU kernel, a frame is counted
    /// when the frame two after it is added
    fn add_frame(&mut self, frame: TakenFrame<'_>) -> Result<(), MeasureFailure> {
        self.frames += 1;
        self.measure_frame(frame)
    }

    /// `add_frame` of `frame`, as `FramePlanes::packed` reads a frame
    #[cfg(test)]
    fn add_packed_frame(&mut self, frame: &[u8]) -> Result<(), MeasureFailure> {
        let size = self.conversion.size;
        self.add_frame(TakenFrame::Packed { bytes: frame, size })
    }

    /// `add_frame` of a frame that `frames` already counts
    fn measure_frame(&mut self, frame: TakenFrame<'_>) -> Result<(), MeasureFailure> {
        let MeasuringLoop {
            conversion,
            kernel,
            scenes,
            ..
        } = self;
        let gpu = match kernel {
            FrameKernel::Cpu(cpu) => {
                let Some(planes) = frame.planes() else {
                    return Err(self.lost_on_cpu());
                };
                let mut statistics = scenes.next_statistics();
                cpu.count_frame(conversion, &planes, &mut statistics, &mut scenes.block_sums);
                return Ok(scenes.add_frame(statistics, &conversion.eotf)?);
            }
            FrameKernel::Gpu(gpu) => gpu,
        };

        let place = |counts: &GpuCounts<'_>| scenes.add_counted_frame(counts, &conversion.eotf);
        if !gpu.has_free_slot() {
            match gpu.read_oldest(place) {
                Ok(placed) => placed?,
                Err(failure) => return self.leave_gpu(failure, Some(frame)),
            }
        }

        match gpu.submit(frame) {
            Ok(()) => Ok(()),
            // the kernel holds the frame once it is submitted
            Err(failure) => self.leave_gpu(failure, None),
        }
    }

    /// The failure of a frame in its decoder's image that came to the CPU
    /// kernel. Only a GPU kernel on the decoder's device takes one
    fn lost_on_cpu(&self) -> MeasureFailure {
        let failure = match &self.gpu_fallback {
            Some(fallback) => fallback.failure.clone(),
            None => GpuFailure("the CPU kernel got a frame on the GPU".to_owned()),
        };

        MeasureFailure::GpuLost(failure)
    }

    /// Measures on the CPU from now on, once the GPU failed with `failure`.
    /// The CPU kernel first measures the frames the GPU kept, then
    /// `unsubmitted`, a frame the GPU never got. Fails when the GPU held
    /// frames copied from their decoder's images
    fn leave_gpu(
        &mut self,
        failure: GpuFailure,
        unsubmitted: Option<TakenFrame<'_>>,
    ) -> Result<(), MeasureFailure> {
        let cpu = FrameKernel::Cpu(CpuKernel::new(&self.conversion)?);
        let FrameKernel::Gpu(gpu) = mem::replace(&mut self.kernel, cpu) else {
            unreachable!("only the GPU kernel fails with a GpuFailure");
        };
        let Some(kept) = gpu.into_kept_frames() else {
            return Err(MeasureFailure::GpuLost(failure));
        };
        self.gpu_fallback = Some(GpuFallback {
            failure,
            first_cpu_frame: self.frames - kept.len() - usize::from(unsubmitted.is_some()),
        });

        for frame in kept {
            self.measure_frame(frame.into_taken())?;
        }
        match unsubmitted {
            Some(frame) => self.measure_frame(frame),
            None => Ok(()),
        }
    }

    /// Places the last frames and ends the last scene
    fn finish(mut self) -> Result<FinishedLoop, MeasureFailure> {
        while let FrameKernel::Gpu(gpu) = &mut self.kernel
            && gpu.holds_frames()
        {
            let scenes = &mut self.scenes;
            let eotf = &self.conversion.eotf;
            match gpu.read_oldest(|counts| scenes.add_counted_frame(counts, eotf)) {
                Ok(placed) => placed?,
                Err(failure) => self.leave_gpu(failure, None)?,
            }
        }

        Ok(FinishedLoop {
            scenes: self.scenes.finish(&self.conversion.eotf)?,
            gpu_fallback: self.gpu_fallback,
        })
    }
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
    /// The scene's values, with its L1 values as the generated shot takes
    /// them
    fn measured(&self) -> MeasuredScene {
        let code = |e: f64| (e * LARGEST_PQ_CODE).round() as u16;

        MeasuredScene {
            values: self.values,
            level1: MeasuredLevel1 {
                frames: self.frames,
                max_pq: code(self.brightest_block),
                avg_pq: code(self.mean_max_lms),
            },
        }
    }
}

/// The measured frames, placed into scenes as the detector decides where
/// each scene starts
struct MeasuredScenes {
    /// How a message names the track: `video #0`
    name: String,
    shot_cuts: ShotCuts,
    /// The block sums of the frame being added. The detector hands back
    /// the buffer of the frame before
    block_sums: Vec<u32>,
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
    /// The scenes of frames cut into `blocks` for the shot detector. `name`
    /// is how a message names the track
    fn new(name: &str, blocks: LumaBlocks) -> MeasuredScenes {
        MeasuredScenes {
            name: name.to_owned(),
            shot_cuts: ShotCuts::new(blocks),
            block_sums: Vec::with_capacity(blocks.len()),
            undecided: VecDeque::new(),
            spare: Vec::new(),
            scene: SceneStatistics::new(),
            scene_frames: 0,
            placed: 0,
            ended: Vec::new(),
        }
    }

    /// Statistics that hold no pixel, to count the next frame in
    fn next_statistics(&mut self) -> FrameStatistics {
        self.spare.pop().unwrap_or_else(FrameStatistics::new)
    }

    /// Adds the next frame. `statistics` holds its pixels. `self.block_sums`
    /// must hold its block sums. Places the frame the detector has decided
    /// on
    fn add_frame(&mut self, statistics: FrameStatistics, eotf: &PqEotf) -> Result<(), Failure> {
        self.undecided.push_back(statistics);
        match self.shot_cuts.add_frame(&mut self.block_sums) {
            Some(opens_scene) => self.place_oldest(opens_scene, eotf),
            None => Ok(()),
        }
    }

    /// `add_frame` of the frame that the GPU kernel counted into `counts`
    fn add_counted_frame(&mut self, counts: &GpuCounts<'_>, eotf: &PqEotf) -> Result<(), Failure> {
        let mut statistics = self.next_statistics();
        counts.count_into(&mut statistics);
        self.block_sums.clear();
        self.block_sums.extend_from_slice(counts.block_sums());

        self.add_frame(statistics, eotf)
    }

    /// Places the frames the detector left undecided and ends the last
    /// scene. Returns every scene
    fn finish(mut self, eotf: &PqEotf) -> Result<Vec<EndedScene>, Failure> {
        for opens_scene in self.shot_cuts.finish() {
            self.place_oldest(opens_scene, eotf)?;
        }

        self.end_scene(eotf)?;

        Ok(self.ended)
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

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::atomic::AtomicBool;

    use hdr10plus::metadata_json::{Hdr10PlusJsonMetadata, MetadataJsonRoot};

    use super::command_line_measure_tests::measure_on_command_line;
    use super::*;
    use crate::backends::ffmpeg::measured_leading_frames_warning;
    use crate::raw_frames;
    use crate::testing::{self, lossless_hevc, open_gop_cut_at_cra};
    use crate::tools::DecodeOn;

    const NAME: &str = "video #0";

    /// The width and height of the test frames
    const SIZE: (usize, usize) = (64, 48);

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
            codec: VideoCodec::Hevc,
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
        let mut measuring =
            MeasuringLoop::new(size, PlaneLayout::Planar, NAME, source.picture, None).unwrap();
        for frame in frames {
            measuring.add_packed_frame(frame).unwrap();
        }

        measuring.finish().unwrap().scenes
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
    fn a_lossless_source_measures_to_the_values_of_its_codes_on_the_cpu_and_the_gpu() {
        let ffmpeg = testing::ffmpeg();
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

        // the GPU that measures a software decode, on a machine with one
        let measuring = measuring_gpu(None, &DecodeOn::Default);
        for gpu in std::iter::once(None).chain(measuring.as_ref().map(Some)) {
            let not_cancelled = AtomicBool::new(false);
            let measured =
                measure_on_command_line(&source, &ffmpeg, None, gpu, &|_| {}, &not_cancelled)
                    .unwrap();
            let on = gpu.map_or("the CPU", |gpu| &gpu.name);
            assert_eq!(measured.warnings, Vec::<String>::new(), "{on}");

            // the first grey is just below 100 cd/m²
            let grey = vec![1_000, 1_000, 100, 1_000, 1_000, 1_000, 1_000, 1_000, 1_000];
            let halves = vec![
                1_000, 16_251, 50, 1_000, 1_000, 16_251, 16_251, 16_251, 16_251,
            ];
            let frame = |index: usize| match index {
                0..6 => (999, vec![1_000; 3], grey.clone(), 0),
                _ => (8_625, vec![16_251; 3], halves.clone(), 1),
            };
            let expected: Vec<_> = (0..12).map(frame).collect();
            assert_eq!(json_frames(&output), expected, "{on}");

            // a block of the 64-wide picture is one pixel. Code 509 is E'
            // 0.508, 769 is 0.805. A grey's largest of L', M' and S' is its E'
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
            assert_eq!(measured, expected, "{on}");
        }
    }

    #[test]
    fn the_frames_a_decode_leaves_out_take_the_first_scenes_values() {
        let ffmpeg = testing::ffmpeg();
        let dir = tempfile::tempdir().unwrap();
        let (input, output) = (dir.path().join("cut.hevc"), dir.path().join("out.json"));
        open_gop_cut_at_cra(&ffmpeg, &input);
        let not_cancelled = AtomicBool::new(false);
        let track = DecodedTrack {
            input: &input,
            format: StreamFormat::Raw,
            codec: VideoCodec::Hevc,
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
        let measured =
            measure_on_command_line(&source, &ffmpeg, None, None, &|_| {}, &not_cancelled).unwrap();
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
}
