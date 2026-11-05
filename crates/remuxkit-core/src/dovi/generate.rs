use std::collections::HashSet;
use std::fmt::Display;
use std::fs::File;
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering::Relaxed;

use dolby_vision::rpu::dovi_rpu::DoviRpu;
use dolby_vision::rpu::extension_metadata::blocks::{
    ExtMetadataBlock, ExtMetadataBlockLevel1, ExtMetadataBlockLevel6,
};
use dolby_vision::rpu::generate::GenerateConfig;
use dolby_vision::rpu::vdr_dm_data::CmVersion;
use dolby_vision::utils::nits_to_pq_12_bit;
use hdr10plus::metadata::{Hdr10PlusMetadata, PeakBrightnessSource, VariablePeakBrightness};

use super::extract::hdr10plus_metadata;
use super::files::{MeasuredLevel1, read_hdr10plus_json, read_measured_level1, scenes};
use super::writer::START_CODE;
use super::{CHUNK, Failure, NalBuf, Payload, Progress};
use crate::probe::Level6;
use crate::spec::{self, PeakSource};

/// An RPU file made from a track's HDR10+ metadata. The RPUs are profile
/// 8.1, with one shot per HDR10+ scene
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Generate {
    pub(crate) path: PathBuf,
    pub(crate) peak: ShotPeakSource,
    /// The file of a measurement's `MeasuredLevel1`s, one per scene. Each
    /// shot takes its average from it. `None` when the HDR10+ was not
    /// measured
    pub(crate) measured_level1: Option<PathBuf>,
    pub(crate) level6: Level6,
    pub(crate) cm_version: CmVersion,
}

/// What gives a generated shot its maximum brightness
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum ShotPeakSource {
    /// A value of the shot's HDR10+ metadata
    Hdr10Plus(PeakBrightnessSource),
    /// The brightest block of the measurement's `MeasuredLevel1`
    BrightestBlock,
}

impl ShotPeakSource {
    /// The spec's `peak`, with the library's names for the HDR10+ values
    pub(crate) fn new(peak: PeakSource) -> ShotPeakSource {
        let hdr10plus = ShotPeakSource::Hdr10Plus;
        match peak {
            PeakSource::Histogram => hdr10plus(PeakBrightnessSource::Histogram),
            PeakSource::Histogram99 => hdr10plus(PeakBrightnessSource::Histogram99),
            PeakSource::MaxScl => hdr10plus(PeakBrightnessSource::MaxScl),
            PeakSource::MaxSclLuminance => hdr10plus(PeakBrightnessSource::MaxSclLuminance),
            PeakSource::BrightestBlock => ShotPeakSource::BrightestBlock,
        }
    }
}

/// Frames in a row that share their metadata
struct Shot {
    frames: usize,
    level1: ExtMetadataBlockLevel1,
}

impl Generate {
    /// The RPU file at `path`. The RPUs are CM v4.0 unless `cm_version` asks
    /// for v2.9. `measured_level1` is the file of a measurement's L1 values.
    /// Validate refuses the `brightest-block` peak without one, and a write
    /// fails without it
    pub(crate) fn new(
        path: PathBuf,
        peak: ShotPeakSource,
        measured_level1: Option<PathBuf>,
        level6: Level6,
        cm_version: Option<spec::CmVersion>,
    ) -> Generate {
        Generate {
            path,
            peak,
            measured_level1,
            level6,
            cm_version: match cm_version {
                Some(spec::CmVersion::V29) => CmVersion::V29,
                None => CmVersion::V40,
            },
        }
    }

    /// Writes the RPU file for `frames`, the HDR10+ payload of each frame in
    /// display order
    pub(super) fn write(&self, frames: &[Payload]) -> Result<(), Failure> {
        self.write_shots(&self.shots(frames)?)
    }

    /// Writes the RPU file for the HDR10+ JSON at `json`. Each scene of the file's
    /// summary is a shot, with the L1 block of the scene's first frame. A
    /// measurement's average replaces the frame's. With the
    /// `brightest-block` peak, the measurement's block peak replaces the
    /// frame's peak. `cancel` is read once per chunk
    pub(crate) fn write_from_json(
        &self,
        json: &Path,
        progress: &mut dyn FnMut(f32),
        cancel: &AtomicBool,
    ) -> Result<(), Failure> {
        let file = File::open(json)?;
        let len = file.metadata()?.len();
        let watched = Watched {
            inner: file,
            read: 0,
            progress: Progress::new(len, progress),
            cancel,
        };
        let hdr10plus_source = match (self.peak, &self.measured_level1) {
            (ShotPeakSource::Hdr10Plus(source), _) => Some(source),
            (ShotPeakSource::BrightestBlock, Some(_)) => None,
            (ShotPeakSource::BrightestBlock, None) => {
                return Err(failed("the brightest-block peak needs a measurement"));
            }
        };
        let mut frames = Vec::new();
        let read = read_hdr10plus_json(watched, |_, frame| {
            frames.push(Level1Stats {
                average: frame.luminance_parameters.average_rgb,
                peak: hdr10plus_source.and_then(|source| frame.peak_brightness_nits(source)),
            });
            Ok(())
        });
        if cancel.load(Relaxed) {
            return Err(Failure::Cancelled);
        }
        let summary = read.map_err(|e| failed(format!("the HDR10+ file cannot be read: {e}")))?;

        if frames.is_empty() {
            return Err(failed("the HDR10+ file holds no frames"));
        }
        let Some(scenes) = scenes(&summary, frames.len()) else {
            return Err(failed(
                "the HDR10+ file's scene summary does not cover its frames in order",
            ));
        };

        let measured_scenes = (self.measured_level1.as_deref())
            .map(|path| scene_level1(path, &scenes))
            .transpose()?;
        let shots = scenes
            .iter()
            .enumerate()
            .map(|(scene, &(first, length))| {
                let level1 = measured_scenes.as_ref().map(|scenes| scenes[scene]);
                let max_pq = match (self.peak, level1) {
                    (ShotPeakSource::BrightestBlock, Some(level1)) => level1.max_pq,
                    _ => hdr10plus_max_pq(frames[first].peak, first)?,
                };
                let avg_pq = match level1 {
                    Some(level1) => level1.avg_pq,
                    None => hdr10plus_avg_pq(frames[first].average),
                };
                Ok(Shot {
                    frames: length,
                    level1: self.level1(avg_pq, max_pq),
                })
            })
            .collect::<Result<Vec<Shot>, Failure>>()?;
        self.write_shots(&shots)
    }

    /// Writes the RPU file, shot by shot
    fn write_shots(&self, shots: &[Shot]) -> Result<(), Failure> {
        let l6 = self.level6;
        let config = GenerateConfig {
            cm_version: self.cm_version,
            length: shots.iter().map(|shot| shot.frames).sum(),
            l1_avg_pq_cm_version: Some(self.cm_version),
            level6: Some(ExtMetadataBlockLevel6 {
                max_display_mastering_luminance: l6.max_display_mastering_luminance,
                min_display_mastering_luminance: l6.min_display_mastering_luminance,
                max_content_light_level: l6.max_content_light_level,
                max_frame_average_light_level: l6.max_frame_average_light_level,
            }),
            ..GenerateConfig::default()
        };
        let base = DoviRpu::profile81_config(&config).map_err(failed)?;

        let mut out = BufWriter::with_capacity(CHUNK, File::create(&self.path)?);
        for shot in shots {
            // a shot's frames differ only in the first one's scene cut
            let first = encode(&base, &shot.level1, true)?;
            let rest = encode(&base, &shot.level1, false)?;
            for frame in 0..shot.frames {
                let nal = if frame == 0 { &first } else { &rest };
                // the file carries each RPU without its NAL header
                out.write_all(&START_CODE)?;
                out.write_all(&nal[2..])?;
            }
        }
        out.flush()?;

        Ok(())
    }

    /// One shot per HDR10+ scene, with the L1 block of its first frame. A
    /// scene ends where the metadata differs from the frame before
    fn shots(&self, frames: &[Payload]) -> Result<Vec<Shot>, Failure> {
        let ShotPeakSource::Hdr10Plus(source) = self.peak else {
            unreachable!("a measured peak comes with a measurement's HDR10+ file");
        };
        let mut profiles = HashSet::new();
        for (display, payload) in frames.iter().enumerate() {
            profiles.insert(hdr10plus_metadata(payload, display)?.profile);
        }

        // the crate writes a mix of profiles as profile B. A profile A frame
        // has no curve for that
        if profiles.len() > 1 && profiles.contains("A") {
            return Err(failed(
                "the HDR10+ metadata mixes profile A frames with others",
            ));
        }

        let curves = profiles.len() == 1 && profiles.contains("B");
        let mut shots: Vec<Shot> = Vec::new();
        let mut before: Option<Hdr10PlusMetadata> = None;
        for (display, payload) in frames.iter().enumerate() {
            let frame = hdr10plus_metadata(payload, display)?;
            match (&before, shots.last_mut()) {
                (Some(before), Some(shot)) if same_scene(before, &frame, curves) => {
                    shot.frames += 1;
                }
                _ => {
                    let max_pq = hdr10plus_max_pq(frame.peak_brightness_nits(source), display)?;
                    shots.push(Shot {
                        frames: 1,
                        level1: self.level1(hdr10plus_avg_pq(frame.average_maxrgb), max_pq),
                    });
                }
            }

            before = Some(frame);
        }

        Ok(shots)
    }

    /// A shot's L1 block. `avg_pq` and `max_pq` are the L1 average and
    /// maximum as 12-bit PQ codes. The minimum is 0
    fn level1(&self, avg_pq: u16, max_pq: u16) -> ExtMetadataBlockLevel1 {
        ExtMetadataBlockLevel1::from_stats_cm_version(0, max_pq, avg_pq, self.cm_version)
    }
}

/// The L1 average, as a 12-bit PQ code, of a frame whose HDR10+ maxRGB
/// average is `average` tenths of a nit. The average is rounded to whole
/// nits, as dovi_tool does
fn hdr10plus_avg_pq(average: u32) -> u16 {
    nits_to_pq_12_bit((f64::from(average) / 10.0).round())
}

/// The L1 maximum, as a 12-bit PQ code, of a frame whose HDR10+ peak is
/// `peak` nits. The peak is rounded to whole nits, as dovi_tool does.
/// `display` numbers the frame in the error when `peak` is `None`
fn hdr10plus_max_pq(peak: Option<f64>, display: usize) -> Result<u16, Failure> {
    let peak = peak.ok_or_else(|| {
        failed(format!(
            "frame {display}: the HDR10+ metadata has no brightness distribution"
        ))
    })?;

    Ok(nits_to_pq_12_bit(peak.round()))
}

/// The L1 values a measurement wrote to `path`. They must give the lengths
/// of `scenes`, in order
fn scene_level1(path: &Path, scenes: &[(usize, usize)]) -> Result<Vec<MeasuredLevel1>, Failure> {
    let level1 = read_measured_level1(path)
        .map_err(|e| failed(format!("the measured L1 values cannot be read: {e}")))?;
    let lengths = level1.iter().map(|scene| scene.frames);
    if !lengths.eq(scenes.iter().map(|&(_, length)| length)) {
        return Err(failed(
            "the measured L1 values do not match the measured scenes",
        ));
    }

    Ok(level1)
}

/// What a frame's L1 block is made from
#[derive(Clone, Copy)]
struct Level1Stats {
    /// The average maxRGB in tenths of a nit
    average: u32,
    /// In nits, by the HDR10+ peak source. `None` when the frame has no
    /// value for it. Always `None` when the shot's peak comes from the
    /// measurement
    peak: Option<f64>,
}

/// A file reader that reports how far it has read, and fails once `cancel`
/// is set
struct Watched<'a, R> {
    inner: R,
    read: u64,
    progress: Progress<'a>,
    cancel: &'a AtomicBool,
}

impl<R: Read> Read for Watched<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.cancel.load(Relaxed) {
            return Err(io::Error::other("cancelled"));
        }
        let n = self.inner.read(buf)?;
        self.read += n as u64;
        self.progress.at(self.read);

        Ok(n)
    }
}

/// Whether `frame` continues the scene of the frame before. The crate
/// compares the brightness values, the window count and the target display.
/// It compares the Bezier curves only when every frame is profile B
fn same_scene(before: &Hdr10PlusMetadata, frame: &Hdr10PlusMetadata, curves: bool) -> bool {
    before.average_maxrgb == frame.average_maxrgb
        && before.distribution_maxrgb == frame.distribution_maxrgb
        && before.maxscl == frame.maxscl
        && before.num_windows == frame.num_windows
        && before.targeted_system_display_maximum_luminance
            == frame.targeted_system_display_maximum_luminance
        && (!curves || before.bezier_curve == frame.bezier_curve)
}

/// The RPU of a frame in a shot, as a NAL. `cut` marks the shot's first
/// frame
fn encode(base: &DoviRpu, level1: &ExtMetadataBlockLevel1, cut: bool) -> Result<NalBuf, Failure> {
    let mut rpu = base.clone();
    if let Some(dm) = rpu.vdr_dm_data.as_mut() {
        if cut {
            dm.set_scene_cut(true);
        }

        dm.replace_metadata_block(ExtMetadataBlock::Level1(level1.clone()))
            .map_err(failed)?;
    }

    rpu.write_hevc_unspec62_nalu().map_err(failed)
}

fn failed(error: impl Display) -> Failure {
    Failure::Stream(error.to_string())
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::process::{Command, Stdio};
    use std::sync::atomic::AtomicBool;

    use super::super::{Conversion, StreamFormat, convert, rpu_info};
    use super::*;
    use crate::matroska::MappingEdits;
    use crate::testing::{
        Nal, Unit, hdr10plus_frame, hdr10plus_nal, hdr10plus_sei, matroska_hevc_timed, nals,
    };

    const AUD: Nal = &[0x46, 0x01, 0x50];
    const IDR: Nal = &[0x26, 0x01, 0xAF];
    const TRAIL: Nal = &[0x02, 0x01, 0xD0];

    const LEVEL6: Level6 = Level6 {
        max_display_mastering_luminance: 1000,
        min_display_mastering_luminance: 1,
        max_content_light_level: 900,
        max_frame_average_light_level: 300,
    };

    /// A read of the Matroska file `input` that writes no stream
    fn reading(input: PathBuf) -> Conversion {
        Conversion {
            input,
            format: StreamFormat::Matroska,
            track: None,
            moved_nanos: 0,
            name: "video #0".to_owned(),
            output: None,
            output_format: StreamFormat::Raw,
            mappings: MappingEdits::default(),
            frame_rate: None,
            picture: None,
            muxed_ivf: None,
            timestamps: None,
            extraction: None,
            dolby_vision: None,
            hdr10plus: None,
            rpu_in: None,
            hdr10plus_in: None,
            rpu_out: None,
            hdr10plus_out: None,
            generate: None,
            injects: false,
        }
    }

    fn run(conversion: &Conversion) -> Result<(), Failure> {
        convert(conversion, &mut |_| {}, &AtomicBool::new(false)).map(|_| ())
    }

    fn generating(input: &Path, generate: &Generate) -> Result<(), Failure> {
        let mut conversion = reading(input.to_owned());
        conversion.generate = Some(generate.clone());
        run(&conversion)
    }

    /// Each RPU of an RPU file as a NAL unit
    fn rpus(path: &Path) -> Vec<NalBuf> {
        let bytes = std::fs::read(path).unwrap();
        nals(&bytes)
            .iter()
            .map(|rpu| [&[0x7C, 0x01][..], rpu].concat())
            .collect()
    }

    /// Whether an RPU cuts to a new shot, and its L1 maximum and average
    fn shot(nal: Nal) -> (bool, u16, u16) {
        let rpu = DoviRpu::parse_unspec62_nalu(nal).unwrap();
        let dm = rpu.vdr_dm_data.unwrap();
        let Some(ExtMetadataBlock::Level1(l1)) = dm.get_block(1) else {
            panic!("the RPU has no L1 block");
        };

        (dm.scene_refresh_flag == 1, l1.max_pq, l1.avg_pq)
    }

    #[test]
    fn each_hdr10plus_scene_becomes_a_shot_with_the_l1_of_its_first_frame() {
        let dir = tempfile::tempdir().unwrap();
        let (dark, bright) = (hdr10plus_sei(100), hdr10plus_sei(300));
        let input = dir.path().join("in.mkv");
        // shown dark, dark, bright, bright, dark
        let blocks: &[(i16, Unit)] = &[
            (0, &[AUD, &dark, IDR]),
            (80, &[AUD, &bright, TRAIL]),
            (40, &[AUD, &dark, TRAIL]),
            (120, &[AUD, &bright, TRAIL]),
            (160, &[AUD, &dark, TRAIL]),
        ];
        std::fs::write(&input, matroska_hevc_timed(&[], blocks)).unwrap();
        let mut generate = Generate {
            path: dir.path().join("out.bin"),
            peak: ShotPeakSource::Hdr10Plus(PeakBrightnessSource::Histogram),
            measured_level1: None,
            level6: LEVEL6,
            cm_version: CmVersion::V40,
        };

        generating(&input, &generate).unwrap();
        let written = rpus(&generate.path);
        let shots: Vec<_> = written.iter().map(|nal| shot(nal)).collect();
        let cuts: Vec<bool> = shots.iter().map(|s| s.0).collect();
        assert_eq!(cuts, [true, false, true, false, true]);
        assert_eq!(shots[0], shots[4], "both dark scenes get the same L1");
        assert!(
            shots[2].2 > shots[0].2,
            "the bright scene's average is higher"
        );
        let info = rpu_info(&written[0]).unwrap();
        assert_eq!(
            (info.profile, info.dm_version, info.level6, info.mapped),
            (8, 2, Some(LEVEL6), false)
        );

        // the brightest MaxSCL component is brighter than the histogram
        generate.peak = ShotPeakSource::Hdr10Plus(PeakBrightnessSource::MaxScl);
        generate.cm_version = CmVersion::V29;
        generating(&input, &generate).unwrap();
        let written = rpus(&generate.path);
        assert!(shot(&written[0]).1 > shots[0].1);
        assert_eq!(rpu_info(&written[0]).unwrap().dm_version, 1);
    }

    #[test]
    fn a_profile_b_scene_also_ends_where_the_curve_changes() {
        let dir = tempfile::tempdir().unwrap();
        let curved = |knee: u16| {
            let curve = format!(
                r#""BezierCurveData": {{"Anchors": [100, 200, 300], "KneePointX": {knee}, "KneePointY": {knee}}},"#
            );
            let frame = hdr10plus_frame(100)
                .replace("Luminance\": 0", "Luminance\": 400")
                .replace(
                    "\"NumberOfWindows\"",
                    &format!("{curve} \"NumberOfWindows\""),
                );
            hdr10plus_nal(&frame)
        };
        let (low, high) = (curved(100), curved(200));
        let input = dir.path().join("in.mkv");
        let blocks: &[(i16, Unit)] = &[
            (0, &[AUD, &low, IDR]),
            (40, &[AUD, &low, TRAIL]),
            (80, &[AUD, &high, TRAIL]),
        ];
        std::fs::write(&input, matroska_hevc_timed(&[], blocks)).unwrap();
        let generate = Generate {
            path: dir.path().join("out.bin"),
            peak: ShotPeakSource::Hdr10Plus(PeakBrightnessSource::Histogram),
            measured_level1: None,
            level6: LEVEL6,
            cm_version: CmVersion::V40,
        };

        generating(&input, &generate).unwrap();
        let cuts: Vec<bool> = rpus(&generate.path).iter().map(|nal| shot(nal).0).collect();
        assert_eq!(cuts, [true, false, true]);

        // a profile A frame among them makes a list the crate cannot write
        let flat = hdr10plus_sei(100);
        let blocks: &[(i16, Unit)] = &[(0, &[AUD, &low, IDR]), (40, &[AUD, &flat, TRAIL])];
        std::fs::write(&input, matroska_hevc_timed(&[], blocks)).unwrap();
        let mixed = generating(&input, &generate);
        assert!(
            matches!(mixed, Err(Failure::Stream(ref m)) if m.contains("profile A")),
            "got: {mixed:?}"
        );
    }

    /// hdr10plus_tool's JSON of frames with these averages. Every frame says
    /// it opens a scene. The summary names the scenes `firsts`, `lengths`
    /// long
    fn scenes_json(averages: &[u32], firsts: &[usize], lengths: &[usize]) -> String {
        let frames: Vec<String> = averages.iter().map(|&a| hdr10plus_frame(a)).collect();
        let summary = serde_json::json!({
            "SceneFirstFrameIndex": firsts,
            "SceneFrameNumbers": lengths,
        });

        format!(
            r#"{{
                "JSONInfo": {{"HDR10plusProfile": "A", "Version": "1.0"}},
                "SceneInfo": [{}],
                "SceneInfoSummary": {summary},
                "ToolInfo": {{"Tool": "test", "Version": "0"}}
            }}"#,
            frames.join(", ")
        )
    }

    #[test]
    fn a_json_is_generated_by_the_scenes_its_summary_names() {
        let dir = tempfile::tempdir().unwrap();
        let json = dir.path().join("scenes.json");
        let generate = Generate::new(
            dir.path().join("out.bin"),
            ShotPeakSource::new(PeakSource::Histogram),
            None,
            LEVEL6,
            None,
        );
        let write = |text: String| {
            std::fs::write(&json, text).unwrap();
            generate.write_from_json(&json, &mut |_| {}, &AtomicBool::new(false))
        };

        // the summary alone makes the scenes: the second frame differs from
        // the first, and both say they open a scene
        let averages = [100, 300, 300];
        write(scenes_json(&averages, &[0, 2], &[2, 1])).unwrap();
        let shots: Vec<_> = rpus(&generate.path).iter().map(|nal| shot(nal)).collect();
        let cuts: Vec<bool> = shots.iter().map(|s| s.0).collect();
        assert_eq!(cuts, [true, false, true]);
        let level1 = |shot: (bool, u16, u16)| (shot.1, shot.2);
        assert_eq!(
            level1(shots[0]),
            level1(shots[1]),
            "a shot takes its first frame's L1"
        );
        assert!(shots[2].2 > shots[0].2);

        // dovi_tool counts the summary from its first frame
        write(scenes_json(&averages, &[10, 12], &[2, 1])).unwrap();
        assert_eq!(rpus(&generate.path).len(), 3);

        let broken = [
            // the scenes end past the last frame
            scenes_json(&averages, &[0, 2], &[2, 2]),
            // the first scene ends before the second starts
            scenes_json(&averages, &[0, 2], &[1, 1]),
            // out of order
            scenes_json(&averages, &[2, 0], &[1, 2]),
            scenes_json(&averages, &[], &[]),
        ];
        for text in broken {
            let failed = write(text);
            assert!(
                matches!(failed, Err(Failure::Stream(ref m)) if m.contains("scene summary")),
                "got: {failed:?}"
            );
        }
    }

    #[test]
    fn a_measurements_l1_values_give_its_shots_their_average_and_maximum() {
        let dir = tempfile::tempdir().unwrap();
        let json = dir.path().join("scenes.json");
        let level1 = dir.path().join("level1.json");
        std::fs::write(&json, scenes_json(&[100, 100, 300], &[0, 2], &[2, 1])).unwrap();
        let generate_with = |peak: PeakSource| {
            Generate::new(
                dir.path().join("out.bin"),
                ShotPeakSource::new(peak),
                Some(level1.clone()),
                LEVEL6,
                None,
            )
        };
        // each scene's frames, maximum and average
        let write = |generate: &Generate, scenes: &[(usize, u16, u16)]| {
            let scenes: Vec<MeasuredLevel1> = scenes
                .iter()
                .map(|&(frames, max_pq, avg_pq)| MeasuredLevel1 {
                    frames,
                    max_pq,
                    avg_pq,
                })
                .collect();
            std::fs::write(&level1, serde_json::to_string(&scenes).unwrap()).unwrap();
            generate.write_from_json(&json, &mut |_| {}, &AtomicBool::new(false))
        };
        let level1_of_shots = |generate: &Generate| -> Vec<(u16, u16)> {
            let shots = rpus(&generate.path).into_iter().map(|nal| shot(&nal));
            shots.map(|(_, max_pq, avg_pq)| (max_pq, avg_pq)).collect()
        };
        let scenes = [(2, 3_000, 1_500), (1, 2_500, 1_300)];

        let brightest = generate_with(PeakSource::BrightestBlock);
        write(&brightest, &scenes).unwrap();
        let expected = [(3_000, 1_500), (3_000, 1_500), (2_500, 1_300)];
        assert_eq!(level1_of_shots(&brightest), expected);

        // another peak comes from the JSON, and the average from the
        // measurement
        let histogram = generate_with(PeakSource::Histogram);
        write(&histogram, &scenes).unwrap();
        let shots = level1_of_shots(&histogram);
        let averages: Vec<u16> = shots.iter().map(|&(_, avg_pq)| avg_pq).collect();
        assert_eq!(averages, [1_500, 1_500, 1_300]);
        let (first_max, _) = shots[0];
        assert_ne!(first_max, 3_000);

        let failed = write(&brightest, &[(1, 3_000, 1_500), (2, 2_500, 1_300)]);
        assert!(
            matches!(failed, Err(Failure::Stream(ref m)) if m.contains("do not match")),
            "got: {failed:?}"
        );
    }

    /// Set `REMUXKIT_DV_HDR10PLUS_CLIP` to a Matroska file with HDR10+ to
    /// compare the RPU files with the ones `dovi_tool generate` in `tools/`
    /// makes from the JSON the pass extracts, for each peak source. The JSON
    /// is also generated from as a picked file
    #[test]
    fn the_rpu_files_are_the_bytes_dovi_tool_generate_writes() {
        let Ok(clip) = std::env::var("REMUXKIT_DV_HDR10PLUS_CLIP") else {
            return;
        };
        let tool = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tools")
            .join(format!("dovi_tool{}", std::env::consts::EXE_SUFFIX));
        if !tool.is_file() {
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        let clip = PathBuf::from(clip);
        let json = path("metadata.json");
        let mut extraction = reading(clip.clone());
        extraction.hdr10plus_out = Some(json.clone());
        run(&extraction).unwrap();

        let sources = [
            (PeakBrightnessSource::Histogram, "histogram", CmVersion::V40),
            (
                PeakBrightnessSource::Histogram99,
                "histogram99",
                CmVersion::V29,
            ),
            (PeakBrightnessSource::MaxScl, "max-scl", CmVersion::V40),
            (
                PeakBrightnessSource::MaxSclLuminance,
                "max-scl-luminance",
                CmVersion::V29,
            ),
        ];
        for (peak, name, cm_version) in sources {
            let config = path("config.json");
            let level6 = serde_json::json!({
                "max_display_mastering_luminance": LEVEL6.max_display_mastering_luminance,
                "min_display_mastering_luminance": LEVEL6.min_display_mastering_luminance,
                "max_content_light_level": LEVEL6.max_content_light_level,
                "max_frame_average_light_level": LEVEL6.max_frame_average_light_level,
            });
            let version = format!("{cm_version:?}");
            let settings = serde_json::json!({ "cm_version": version, "level6": level6 });
            std::fs::write(&config, settings.to_string()).unwrap();

            let theirs = path("theirs.bin");
            let status = Command::new(&tool)
                .arg("generate")
                .arg("-j")
                .arg(&config)
                .arg("--hdr10plus-json")
                .arg(&json)
                .arg("--hdr10plus-peak-source")
                .arg(name)
                .arg("-o")
                .arg(&theirs)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .unwrap();
            assert!(status.success(), "dovi_tool failed with {name}");

            let generate = Generate {
                path: path("ours.bin"),
                peak: ShotPeakSource::Hdr10Plus(peak),
                measured_level1: None,
                level6: LEVEL6,
                cm_version,
            };
            generating(&clip, &generate).unwrap();
            let ours = std::fs::read(&generate.path).unwrap();
            let theirs = std::fs::read(&theirs).unwrap();
            assert_eq!(
                ours.len(),
                theirs.len(),
                "{name} {version}: the lengths differ"
            );
            assert!(ours == theirs, "{name} {version}: the bytes differ");

            let picked = Generate {
                path: path("picked.bin"),
                ..generate
            };
            picked
                .write_from_json(&json, &mut |_| {}, &AtomicBool::new(false))
                .unwrap();
            let ours = std::fs::read(&picked.path).unwrap();
            assert!(
                ours == theirs,
                "{name} {version}: the bytes from the JSON differ"
            );
        }
    }
}
