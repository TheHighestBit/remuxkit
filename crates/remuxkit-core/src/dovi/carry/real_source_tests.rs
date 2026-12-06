//! The real source of the carry's tests: x265's frames, with an RPU and an
//! HDR10+ message written into each, and the read of a file's metadata

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use muxkit::MappingEdits;

use super::super::{Conversion, Nal, NalBuf, StreamFormat, convert};
use super::carry_tests::rpu;
use crate::testing::{annex_b, hdr10plus_frame, hdr10plus_json, hevc_source, plain_remux_by_a_job};
use crate::tools::ToolProgram;

/// A pass over the HEVC track of the Matroska file `input`, which
/// writes nothing
pub(super) fn reading_pass(input: PathBuf) -> Conversion {
    reading_pass_of(input, StreamFormat::Matroska)
}

/// A pass over the HEVC track of `input`, a file of `format`, which writes
/// nothing
fn reading_pass_of(input: PathBuf, format: StreamFormat) -> Conversion {
    Conversion {
        input,
        format,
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

/// Writes the RPUs and the HDR10+ metadata of the Matroska file `input`
/// of `dir` into `dir`, as `<name>.rpu.bin` and `<name>.json`
pub(crate) fn extract_metadata(dir: &Path, input: &str, name: &str) {
    let conversion = Conversion {
        rpu_out: Some(dir.join(format!("{name}.rpu.bin"))),
        hdr10plus_out: Some(dir.join(format!("{name}.json"))),
        ..reading_pass(dir.join(input))
    };
    convert(&conversion, &mut |_| {}, &AtomicBool::new(false)).unwrap();
}

/// Writes `source.mkv` into `dir` with ffmpeg and a job of remuxkit's. Its
/// 48 frames have B-frames, and each holds an RPU and an HDR10+ message of
/// its own. `picture_filters` run on the picture before it is encoded.
/// The track has the Dolby Vision record a job gives a bare stream of
/// profile 8 RPUs. The stream is also written bare as `source.hevc`, and
/// without the metadata as `plain.hevc`. The metadata is also written as
/// `source.rpu.bin` and `source.json`
pub(crate) fn write_real_source(ffmpeg: &ToolProgram, dir: &Path, picture_filters: &[&str]) {
    write_real_source_by(ffmpeg, dir, picture_filters, &[]);
}

/// `write_real_source` of no filter, with a keyframe every `gop_frames`
/// frames
pub(crate) fn write_real_source_in_gops_of(ffmpeg: &ToolProgram, dir: &Path, gop_frames: u32) {
    let x265 = format!("keyint={gop_frames}:min-keyint={gop_frames}:log-level=error");
    write_real_source_by(ffmpeg, dir, &[], &["-x265-params", &x265]);
}

/// `write_real_source`, with `x265_options` given to x265 ahead of the
/// stream's format
fn write_real_source_by(
    ffmpeg: &ToolProgram,
    dir: &Path,
    picture_filters: &[&str],
    x265_options: &[&str],
) {
    let at = |name: &str| dir.join(name);

    let options = [x265_options, &["-f", "hevc"]].concat();
    hevc_source(ffmpeg, picture_filters, &options, &at("plain.hevc"));
    let rpus: Vec<NalBuf> = (0..48).map(|frame| rpu(frame, 0)).collect();
    let entries: Vec<Nal> = rpus.iter().map(|rpu| &rpu[2..]).collect();
    fs::write(at("in.rpu.bin"), annex_b(&entries)).unwrap();
    let frames: Vec<String> = (0..48).map(hdr10plus_frame).collect();
    fs::write(at("in.json"), hdr10plus_json(&frames)).unwrap();
    let inject = Conversion {
        output: Some(at("source.hevc")),
        rpu_in: Some(at("in.rpu.bin")),
        hdr10plus_in: Some(at("in.json")),
        ..reading_pass_of(at("plain.hevc"), StreamFormat::Raw)
    };
    convert(&inject, &mut |_| {}, &AtomicBool::new(false)).unwrap();
    plain_remux_by_a_job(&at("source.hevc"), &at("source.mkv"));
    extract_metadata(dir, "source.mkv", "source");
}
