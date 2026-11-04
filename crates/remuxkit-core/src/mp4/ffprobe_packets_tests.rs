use std::fs::File;
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::movie::Movie;
use crate::testing::{self, run_tool};

const SUBTITLES: &str = "1\n00:00:00,200 --> 00:00:00,900\nOne\n\n\
    2\n00:00:01,100 --> 00:00:01,600\nTwo\n";

/// An MP4 or MOV file the linked ffmpeg writes into `dir` as `name`: 48
/// frames of HEVC with B-frames, AAC and timed text, with `options` ahead
/// of the file's name
fn ffmpeg_file(dir: &Path, name: &str, options: &[&str]) -> PathBuf {
    let subtitles = dir.join("in.srt");
    std::fs::write(&subtitles, SUBTITLES).unwrap();
    let subtitles = subtitles.to_string_lossy().into_owned();
    let out = dir.join(name);
    let out_text = out.to_string_lossy().into_owned();
    let inputs = [
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=128x72:rate=24000/1001",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=440:sample_rate=48000:duration=2",
        "-i",
        &subtitles,
    ];
    let codecs = [
        "-map",
        "0:v",
        "-map",
        "1:a",
        "-map",
        "2:s",
        "-frames:v",
        "48",
        "-c:v",
        "libx265",
        "-preset",
        "ultrafast",
        "-x265-params",
        "log-level=error:keyint=12:min-keyint=12",
        "-c:a",
        "aac",
        "-c:s",
        "mov_text",
    ];
    let args = [
        &["-v", "error", "-y"][..],
        &inputs,
        &codecs,
        options,
        &[&out_text],
    ]
    .concat();
    run_tool(&testing::ffmpeg(), &args);

    out
}

/// A number ffprobe prints as a number or as text
fn number(value: &Value) -> i64 {
    match value {
        Value::String(text) => text.parse().unwrap(),
        value => value.as_i64().unwrap(),
    }
}

/// The reader's samples of each track of `file` against ffprobe's packets,
/// read without the edit lists. ffprobe moves every decode time of a
/// stream back by the stream's most negative composition offset
fn assert_samples_are_ffprobes_packets(file: &Path) {
    let text = file.to_string_lossy().into_owned();
    let entries = "stream=index,id:packet=stream_index,pts,dts,size,pos,flags";
    let args = [
        "-v",
        "error",
        "-ignore_editlist",
        "1",
        "-show_entries",
        entries,
    ];
    let (json, _) = run_tool(
        &testing::ffprobe(),
        &[&args[..], &["-of", "json", &text]].concat(),
    );
    let probed: Value = serde_json::from_str(&json).unwrap();

    let movie = Movie::read(&mut File::open(file).unwrap()).unwrap();
    let streams = probed["streams"].as_array().unwrap();
    assert_eq!(streams.len(), movie.tracks.len());
    for stream in streams {
        let index = number(&stream["index"]);
        let id = stream["id"].as_str().unwrap().trim_start_matches("0x");
        let track = movie.track(u32::from_str_radix(id, 16).unwrap()).unwrap();
        let packets: Vec<&Value> = (probed["packets"].as_array().unwrap().iter())
            .filter(|packet| number(&packet["stream_index"]) == index)
            .collect();
        let samples: Vec<_> = track.tables.samples().collect();
        assert_eq!(samples.len(), packets.len(), "stream {index}");

        let shift = samples[0].decode_time as i64 - number(&packets[0]["dts"]);
        for (sample, packet) in samples.iter().zip(&packets) {
            let at = format!("stream {index}, {packet}");
            assert_eq!(sample.offset as i64, number(&packet["pos"]), "{at}");
            assert_eq!(i64::from(sample.size), number(&packet["size"]), "{at}");
            let key = packet["flags"].as_str().unwrap().starts_with('K');
            assert_eq!(sample.sync, key, "{at}");
            let decode_time = sample.decode_time as i64;
            assert_eq!(decode_time - shift, number(&packet["dts"]), "{at}");
            let presented = decode_time + i64::from(sample.composition_offset);
            assert_eq!(presented, number(&packet["pts"]), "{at}");
        }

        let lowest = samples.iter().map(|s| s.composition_offset).min().unwrap();
        assert_eq!(shift, i64::from(lowest.min(0)).abs(), "stream {index}");
    }

    let audio = (movie.tracks.iter())
        .find(|track| &track.handler.0 == b"soun")
        .unwrap();
    let entry = &audio.entry;
    let kinds: Vec<_> = entry.children().map(|child| child.kind).collect();
    assert!(
        entry.child(b"esds").is_some() || entry.child(b"wave").is_some(),
        "{kinds:?}"
    );
}

#[test]
fn the_samples_of_an_mp4_with_its_moov_last_are_ffprobes_packets() {
    let dir = tempfile::tempdir().unwrap();
    let file = ffmpeg_file(dir.path(), "in.mp4", &[]);

    assert_samples_are_ffprobes_packets(&file);
}

#[test]
fn the_samples_of_an_mp4_with_its_moov_first_are_ffprobes_packets() {
    let dir = tempfile::tempdir().unwrap();
    let file = ffmpeg_file(dir.path(), "in.mp4", &["-movflags", "+faststart"]);

    assert_samples_are_ffprobes_packets(&file);
}

#[test]
fn the_samples_of_a_quicktime_file_are_ffprobes_packets() {
    let dir = tempfile::tempdir().unwrap();
    let file = ffmpeg_file(dir.path(), "in.mov", &["-f", "mov"]);

    assert_samples_are_ffprobes_packets(&file);
}
