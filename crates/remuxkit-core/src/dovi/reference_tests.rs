//! What the passes write, held byte for byte to what dovi_tool and
//! hdr10plus_tool write of the same clip. The clips and the tools' files are
//! in `tests/fixtures/dolby-vision`, described in the fixtures' README

use std::fs::{self, File};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;

use dolby_vision::rpu::vdr_dm_data::CmVersion;
use hdr10plus::metadata::PeakBrightnessSource;
use hdr10plus::metadata_json::MetadataJsonRoot;
use tempfile::TempDir;

use super::generate::{Generate, ShotPeakSource};
use super::{CHUNK, Conversion, Nal, StreamFormat, convert};
use crate::probe::Level6;
use crate::spec::{DolbyVision, DvTarget};
use crate::testing::{annex_b, dev_tool, dolby_vision_fixture, nals, reading_pass};

const P7_CLIP: &str = "p7-fel.mkv";
const HDR10PLUS_CLIP: &str = "p81-hdr10plus.mkv";

/// The variable that names a Matroska film of profile 7 to test on in place
/// of `P7_CLIP`. The tools in `tools/` then run on the film
const P7_FILM: &str = "REMUXKIT_DV_CLIP";

/// The variable that names a Matroska film to test on in place of
/// `HDR10PLUS_CLIP`. The film has HDR10+, and Dolby Vision in one layer: the
/// pass drops an enhancement layer beside new RPUs, and dovi_tool keeps it
const HDR10PLUS_FILM: &str = "REMUXKIT_DV_HDR10PLUS_CLIP";

/// Where a test gets the tools' answers from
#[derive(Clone, Copy, PartialEq)]
enum Expected {
    /// The committed files. No tool is needed
    Recorded,
    /// The tools, run on a film that has no committed files
    Run,
    /// The tools, run on a clip to write its committed files again
    RunAndRecord,
}

/// A clip, and what the tools write of it
struct Reference {
    clip: PathBuf,
    expected: Expected,
    dir: TempDir,
}

impl Reference {
    fn new(clip: PathBuf, expected: Expected) -> Reference {
        let dir = tempfile::tempdir().unwrap();
        Reference {
            clip,
            expected,
            dir,
        }
    }

    /// The film that `film_variable` names, or else the fixture `clip`
    fn film_or(film_variable: &str, clip: &str) -> Reference {
        match std::env::var_os(film_variable) {
            Some(film) => Reference::new(film.into(), Expected::Run),
            None => Reference::new(dolby_vision_fixture(clip), Expected::Recorded),
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// The file `tool` writes with the arguments `with_args` gives it. The
    /// fixtures hold it as `name`
    fn written_by(
        &self,
        tool: &str,
        name: &str,
        with_args: impl FnOnce(&mut Command) -> &mut Command,
    ) -> PathBuf {
        let fixture = dolby_vision_fixture(name);
        if self.expected == Expected::Recorded {
            return fixture;
        }

        let program = dev_tool(tool).unwrap_or_else(|| panic!("tools/ holds no {tool}"));
        let output = self.path(name);
        let ran = with_args(&mut Command::new(program))
            .arg("-o")
            .arg(&output)
            .output()
            .unwrap();
        assert!(
            ran.status.success(),
            "{tool} failed to write {name}: {}",
            String::from_utf8_lossy(&ran.stderr)
        );
        if self.expected == Expected::RunAndRecord {
            fs::copy(&output, fixture).unwrap();
        }

        output
    }
}

/// A film's files are too large to hold in memory
fn assert_same_bytes(ours: &Path, theirs: &Path, what: &str) {
    let open = |path: &Path| BufReader::with_capacity(CHUNK, File::open(path).unwrap());
    let (mut ours, mut theirs) = (open(ours), open(theirs));
    let mut at = 0;
    loop {
        let (a, b) = (ours.fill_buf().unwrap(), theirs.fill_buf().unwrap());
        let n = a.len().min(b.len());
        if n == 0 {
            assert!(
                a.is_empty() && b.is_empty(),
                "{what}: one file ends at byte {at}, the other goes on"
            );
            return;
        }

        if a[..n] != b[..n] {
            let same = a.iter().zip(b).take_while(|(a, b)| a == b).count();
            panic!("{what}: the files differ from byte {} on", at + same);
        }

        ours.consume(n);
        theirs.consume(n);
        at += n;
    }
}

fn run(conversion: &Conversion) {
    convert(conversion, &mut |_| {}, &AtomicBool::new(false)).unwrap();
}

fn to_81() -> Option<DolbyVision> {
    Some(DolbyVision {
        target: DvTarget::Profile81,
        ..DolbyVision::default()
    })
}

/// A pass over the Matroska file `input` that changes nothing and writes
/// nothing
fn matroska_pass(input: &Path) -> Conversion {
    reading_pass(input.to_owned(), StreamFormat::Matroska, None)
}

fn check_conversion_to_81(reference: &Reference) {
    let theirs = reference.written_by("dovi_tool", "p7-fel.p81.hevc", |tool| {
        tool.args(["-m", "2", "convert", "--discard", "-i"])
            .arg(&reference.clip)
    });

    let ours = reference.path("ours.hevc");
    run(&Conversion {
        output: Some(ours.clone()),
        dolby_vision: to_81(),
        ..matroska_pass(&reference.clip)
    });
    assert_same_bytes(&ours, &theirs, "the stream at 8.1");
}

/// The RPUs of the clip as they are, at 8.1, and as they are from the
/// clip's stream written bare
fn check_rpu_extraction(reference: &Reference) {
    let as_is = reference.written_by("dovi_tool", "p7-fel.rpu.bin", |tool| {
        tool.args(["extract-rpu", "-i"]).arg(&reference.clip)
    });
    let at_81 = reference.written_by("dovi_tool", "p7-fel.p81.rpu.bin", |tool| {
        tool.args(["-m", "2", "extract-rpu", "-i"])
            .arg(&reference.clip)
    });

    let bare = reference.path("bare.hevc");
    run(&Conversion {
        output: Some(bare.clone()),
        ..matroska_pass(&reference.clip)
    });
    let bare_pass = reading_pass(bare, StreamFormat::Raw, None);
    let cases = [
        (matroska_pass(&reference.clip), None, &as_is, "as they are"),
        (matroska_pass(&reference.clip), to_81(), &at_81, "at 8.1"),
        (bare_pass, None, &as_is, "of the bare stream"),
    ];
    for (pass, dolby_vision, theirs, what) in cases {
        let ours = reference.path("ours.bin");
        let extraction = Conversion {
            rpu_out: Some(ours.clone()),
            dolby_vision,
            ..pass
        };
        let (summary, _) = convert(&extraction, &mut |_| {}, &AtomicBool::new(false)).unwrap();

        // dovi_tool leaves out the frames that repeat the one before
        let written = fs::read(&ours).unwrap();
        let kept: Vec<Nal> = (nals(&written).into_iter().enumerate())
            .filter(|(display, _)| !summary.repeated.rpus.contains(&(*display as u64)))
            .map(|(_, rpu)| rpu)
            .collect();
        fs::write(&ours, annex_b(&kept)).unwrap();
        assert_same_bytes(&ours, theirs, &format!("the RPUs {what}"));
    }
}

/// The clip is written bare at 8.1 first, since dovi_tool keeps the
/// enhancement layer the pass drops. The RPUs go in reversed, so each frame
/// gets another's
fn check_rpu_injection(reference: &Reference) {
    let bare = reference.path("bare.hevc");
    let rpus = reference.path("rpus.bin");
    run(&Conversion {
        output: Some(bare.clone()),
        rpu_out: Some(rpus.clone()),
        dolby_vision: to_81(),
        ..matroska_pass(&reference.clip)
    });
    let reversed = reversed_rpus(reference, &rpus);
    let theirs = reference.written_by("dovi_tool", "p7-fel.rpus-reversed.hevc", |tool| {
        tool.args(["inject-rpu", "--no-add-aud", "-i"])
            .arg(&bare)
            .arg("--rpu-in")
            .arg(&reversed)
    });

    let bare_pass = reading_pass(bare.clone(), StreamFormat::Raw, None);
    for pass in [bare_pass, matroska_pass(&reference.clip)] {
        let ours = reference.path("ours.hevc");
        let what = format!("the {:?} stream with other RPUs", pass.format);
        run(&Conversion {
            output: Some(ours.clone()),
            rpu_in: Some(reversed.clone()),
            ..pass
        });
        assert_same_bytes(&ours, &theirs, &what);
    }
}

/// The RPU file `rpus` in reverse, as a file beside it
fn reversed_rpus(reference: &Reference, rpus: &Path) -> PathBuf {
    let written = fs::read(rpus).unwrap();
    let mut rpus = nals(&written);
    rpus.reverse();
    let reversed = reference.path("reversed.bin");
    fs::write(&reversed, annex_b(&rpus)).unwrap();

    reversed
}

/// The clip is written bare first, since the tools inject into bare streams
/// only. The metadata goes in reversed, so each frame gets another's. For
/// both files at once, dovi_tool runs on hdr10plus_tool's stream
fn check_injection_of_both(reference: &Reference) {
    let bare = reference.path("bare.hevc");
    let rpus = reference.path("rpus.bin");
    let json = reference.path("metadata.json");
    run(&Conversion {
        output: Some(bare.clone()),
        rpu_out: Some(rpus.clone()),
        hdr10plus_out: Some(json.clone()),
        ..matroska_pass(&reference.clip)
    });
    let rpus = reversed_rpus(reference, &rpus);
    let mut root = MetadataJsonRoot::from_file(&json).unwrap();
    root.scene_info.reverse();
    let json = reference.path("reversed.json");
    let mut out = BufWriter::new(File::create(&json).unwrap());
    serde_json::to_writer(&mut out, &root).unwrap();
    out.flush().unwrap();

    let name = "p81-hdr10plus.hdr10plus-reversed.hevc";
    let hdr10plus_alone = reference.written_by("hdr10plus_tool", name, |tool| {
        tool.args(["inject", "-i"]).arg(&bare).arg("-j").arg(&json)
    });
    let name = "p81-hdr10plus.both-reversed.hevc";
    let both = reference.written_by("dovi_tool", name, |tool| {
        tool.args(["inject-rpu", "--no-add-aud", "-i"])
            .arg(&hdr10plus_alone)
            .arg("--rpu-in")
            .arg(&rpus)
    });

    let bare_pass = reading_pass(bare, StreamFormat::Raw, None);
    for pass in [bare_pass, matroska_pass(&reference.clip)] {
        for (rpu_in, theirs) in [(None, &hdr10plus_alone), (Some(&rpus), &both)] {
            let ours = reference.path("ours.hevc");
            let what = match rpu_in {
                None => format!("the {:?} stream with other HDR10+", pass.format),
                Some(_) => format!("the {:?} stream with both others", pass.format),
            };
            run(&Conversion {
                output: Some(ours.clone()),
                rpu_in: rpu_in.cloned(),
                hdr10plus_in: Some(json.clone()),
                ..pass.clone()
            });
            assert_same_bytes(&ours, theirs, &what);
        }
    }
}

/// The RPUs generated from the clip's HDR10+, for each peak source: from the
/// track, and from its JSON as a picked file
fn check_generation(reference: &Reference) {
    let level6 = Level6 {
        max_display_mastering_luminance: 1000,
        min_display_mastering_luminance: 1,
        max_content_light_level: 900,
        max_frame_average_light_level: 300,
    };
    let json = reference.path("metadata.json");
    run(&Conversion {
        hdr10plus_out: Some(json.clone()),
        ..matroska_pass(&reference.clip)
    });

    use PeakBrightnessSource::{Histogram, Histogram99, MaxScl, MaxSclLuminance};
    let sources = [
        (Histogram, "histogram", CmVersion::V40),
        (Histogram99, "histogram99", CmVersion::V29),
        (MaxScl, "max-scl", CmVersion::V40),
        (MaxSclLuminance, "max-scl-luminance", CmVersion::V29),
    ];
    for (peak, peak_name, cm_version) in sources {
        let settings = serde_json::json!({
            "cm_version": format!("{cm_version:?}"),
            "level6": {
                "max_display_mastering_luminance": level6.max_display_mastering_luminance,
                "min_display_mastering_luminance": level6.min_display_mastering_luminance,
                "max_content_light_level": level6.max_content_light_level,
                "max_frame_average_light_level": level6.max_frame_average_light_level,
            },
        });
        let config = reference.path("config.json");
        fs::write(&config, settings.to_string()).unwrap();
        let name = format!("p81-hdr10plus.{peak_name}.rpu.bin");
        let theirs = reference.written_by("dovi_tool", &name, |tool| {
            tool.args(["generate", "--hdr10plus-peak-source", peak_name, "-j"])
                .arg(&config)
                .arg("--hdr10plus-json")
                .arg(&json)
        });

        let generate = Generate {
            path: reference.path("ours.bin"),
            peak: ShotPeakSource::Hdr10Plus(peak),
            measured_level1: None,
            level6,
            cm_version,
        };
        run(&Conversion {
            generate: Some(generate.clone()),
            ..matroska_pass(&reference.clip)
        });
        let what = format!("the RPUs of {peak_name} from the track");
        assert_same_bytes(&generate.path, &theirs, &what);

        generate
            .write_from_json(&json, &mut |_| {}, &AtomicBool::new(false))
            .unwrap();
        let what = format!("the RPUs of {peak_name} from the JSON");
        assert_same_bytes(&generate.path, &theirs, &what);
    }
}

#[test]
fn the_stream_at_81_is_the_one_dovi_tool_writes() {
    check_conversion_to_81(&Reference::film_or(P7_FILM, P7_CLIP));
}

#[test]
fn the_rpu_files_are_the_ones_dovi_tool_extracts() {
    check_rpu_extraction(&Reference::film_or(P7_FILM, P7_CLIP));
}

#[test]
fn the_stream_with_other_rpus_is_the_one_dovi_tool_writes() {
    check_rpu_injection(&Reference::film_or(P7_FILM, P7_CLIP));
}

#[test]
fn the_streams_with_other_metadata_are_the_ones_the_tools_write() {
    check_injection_of_both(&Reference::film_or(HDR10PLUS_FILM, HDR10PLUS_CLIP));
}

#[test]
fn the_rpu_files_are_the_ones_dovi_tool_generates() {
    check_generation(&Reference::film_or(HDR10PLUS_FILM, HDR10PLUS_CLIP));
}

/// Writes the tools' files into the fixtures with the dev `tools/`
#[test]
#[ignore = "records the goldens with dovi_tool and hdr10plus_tool"]
fn record_the_goldens_with_dovi_tool_and_hdr10plus_tool() {
    let recording = |clip| Reference::new(dolby_vision_fixture(clip), Expected::RunAndRecord);
    check_conversion_to_81(&recording(P7_CLIP));
    check_rpu_extraction(&recording(P7_CLIP));
    check_rpu_injection(&recording(P7_CLIP));
    check_injection_of_both(&recording(HDR10PLUS_CLIP));
    check_generation(&recording(HDR10PLUS_CLIP));
}
