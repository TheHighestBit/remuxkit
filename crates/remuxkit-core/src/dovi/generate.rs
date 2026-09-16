use std::collections::HashSet;
use std::fmt::Display;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::PathBuf;

use dolby_vision::rpu::dovi_rpu::DoviRpu;
use dolby_vision::rpu::extension_metadata::blocks::{
    ExtMetadataBlock, ExtMetadataBlockLevel1, ExtMetadataBlockLevel6,
};
use dolby_vision::rpu::generate::GenerateConfig;
use dolby_vision::rpu::vdr_dm_data::CmVersion;
use dolby_vision::utils::nits_to_pq_12_bit;
use hdr10plus::metadata::{Hdr10PlusMetadata, PeakBrightnessSource, VariablePeakBrightness};

use super::convert::START_CODE;
use super::extract::hdr10plus_metadata;
use super::{CHUNK, Failure, NalBuf, Payload};
use crate::probe::Level6;

/// An RPU file made from a track's HDR10+ metadata, as dovi_tool's
/// `generate --hdr10plus-json` makes it. The RPUs are profile 8.1, with one
/// shot per HDR10+ scene
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Generate {
    pub(crate) path: PathBuf,
    /// Which HDR10+ value gives a shot's maximum brightness
    pub(crate) peak: PeakBrightnessSource,
    pub(crate) level6: Level6,
    pub(crate) cm_version: CmVersion,
}

/// Frames in a row that share their metadata
struct Shot {
    frames: usize,
    level1: ExtMetadataBlockLevel1,
}

impl Generate {
    /// Writes the RPU file for `frames`, the HDR10+ payload of each frame in
    /// display order
    pub(super) fn write(&self, frames: &[Payload]) -> Result<(), Failure> {
        let shots = self.shots(frames)?;
        let l6 = self.level6;
        let config = GenerateConfig {
            cm_version: self.cm_version,
            length: frames.len(),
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
        for shot in &shots {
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
                _ => shots.push(Shot {
                    frames: 1,
                    level1: self.level1(&frame, display)?,
                }),
            }

            before = Some(frame);
        }

        Ok(shots)
    }

    /// A shot's L1 block from its first frame, as dovi_tool reads it: the
    /// average and the peak in whole nits, the minimum 0
    fn level1(
        &self,
        frame: &Hdr10PlusMetadata,
        display: usize,
    ) -> Result<ExtMetadataBlockLevel1, Failure> {
        let peak = frame.peak_brightness_nits(self.peak).ok_or_else(|| {
            failed(format!(
                "frame {display}: the HDR10+ metadata has no brightness distribution"
            ))
        })?;
        let average = f64::from(frame.average_maxrgb) / 10.0;

        Ok(ExtMetadataBlockLevel1::from_stats_cm_version(
            0,
            nits_to_pq_12_bit(peak.round()),
            nits_to_pq_12_bit(average.round()),
            self.cm_version,
        ))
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
            output: None,
            dolby_vision: None,
            hdr10plus: None,
            rpu_in: None,
            hdr10plus_in: None,
            rpu_out: None,
            hdr10plus_out: None,
            generate: None,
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
            peak: PeakBrightnessSource::Histogram,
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
        generate.peak = PeakBrightnessSource::MaxScl;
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
            peak: PeakBrightnessSource::Histogram,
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

    /// Set `REMUXKIT_DV_HDR10PLUS_CLIP` to a Matroska file with HDR10+ to
    /// compare the RPU files with the ones `dovi_tool generate` in `tools/`
    /// makes from the JSON the pass extracts, for each peak source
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
                peak,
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
        }
    }
}
