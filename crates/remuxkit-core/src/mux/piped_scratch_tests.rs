//! A transport stream with AAC in ADTS, which ffmpeg writes to a scratch
//! Matroska file that the muxer reads. The AAC track's blocks, times and
//! entry are held against the stream the test wrote and against what
//! mkvmerge writes of it, and the other track against what the pipe gives

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use muxkit::ebml::{children, read_float, write_element, write_uint};
use muxkit::{TrackEntry, id};

use super::piped_cancel_tests::{cancelled_midway, read_as_it_plays};
use super::piped_scratch::{aac_entry_as_mkvmerge_writes_it, scratch_of_read};
use super::piped_tests::{AC3_FRAME, ac3_frames, ac3_stream, of_track, piped_job, spanning};
use super::tests::{output, run};
use super::{Mux, MuxError, Source, mux};
use crate::spec::TrackSync;
use crate::testing::{
    self, TS_ADTS_AAC, TS_AUDIO_STREAM, TS_TICKS_PER_SECOND, TsStream, TsUnit, ffmpeg_to_file,
    mpeg_ts,
};

/// The ticks of 90 kHz that a frame of AAC at 48 kHz lasts: 1024 samples
const AAC_FRAME_TICKS: u64 = 1920;

/// The ADTS frames of a second of a stereo tone at 48 kHz that the bundle's
/// ffmpeg encodes, each split off by the aac_frame_length of its header
/// (ISO/IEC 13818-7, 6.2)
fn adts_frames(dir: &Path) -> Vec<Vec<u8>> {
    let tone = "sine=frequency=440:sample_rate=48000:duration=1";
    let file = ffmpeg_to_file(
        dir,
        "tone.aac",
        &[
            "-f", "lavfi", "-i", tone, "-ac", "2", "-c:a", "aac", "-f", "adts",
        ],
    );
    let bytes = std::fs::read(file).unwrap();
    let mut frames = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let length = usize::from(bytes[at + 3] & 0x03) << 11
            | usize::from(bytes[at + 4]) << 3
            | usize::from(bytes[at + 5]) >> 5;
        frames.push(bytes[at..at + length].to_vec());
        at += length;
    }

    frames
}

/// A stream of AAC in ADTS on `pid` whose frames start at `start`, in ticks
/// of 90 kHz
fn aac_stream(pid: u16, start: u64, frames: &[Vec<u8>]) -> TsStream {
    let timed = frames.iter().enumerate();

    TsStream {
        pid,
        stream_type: TS_ADTS_AAC,
        stream_id: TS_AUDIO_STREAM,
        language: None,
        units: timed
            .map(|(n, frame)| TsUnit::at(start + n as u64 * AAC_FRAME_TICKS, frame.clone()))
            .collect(),
    }
}

/// `job`, whose input ffmpeg writes to `scratch` for the muxer
fn through(mut job: Mux, scratch: &Path) -> Mux {
    let Source::Remuxed(remuxing) = &mut job.sources[0] else {
        panic!("{:?}", job.sources[0]);
    };
    remuxing.scratch = Some(scratch.to_owned());

    job
}

/// A transport stream of AC-3 and AAC, both from 10 s into the stream's
/// clock. The frames of each
fn ac3_and_aac(dir: &Path) -> (PathBuf, Vec<Vec<u8>>, Vec<Vec<u8>>) {
    let ac3 = ac3_frames(dir);
    let aac = adts_frames(dir);
    let start = 10 * TS_TICKS_PER_SECOND;
    let path = dir.join("in.ts");
    std::fs::write(
        &path,
        mpeg_ts(&[
            ac3_stream(0x100, start, &ac3),
            aac_stream(0x101, start, &aac),
        ]),
    )
    .unwrap();

    (path, ac3, aac)
}

#[test]
fn a_transport_streams_aac_goes_through_a_scratch_file_at_its_times() {
    let dir = tempfile::tempdir().unwrap();
    let (path, ac3, aac) = ac3_and_aac(dir.path());
    let scratch = dir.path().join("scratch.mkv");
    let job = through(piped_job(path, -10_000_000_000, &[0, 1]), &scratch);

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    // each frame without its header, at its 1024 samples to the
    // millisecond that ffmpeg's stream counts in
    let at_its_samples: Vec<(Duration, Vec<u8>)> = (aac.iter().enumerate())
        .map(|(n, frame)| {
            let millis = (n as u64 * 1024 * 1000 * 2 + 48_000) / (2 * 48_000);
            (Duration::from_millis(millis), frame[7..].to_vec())
        })
        .collect();
    assert_eq!(of_track(&job, 2), at_its_samples);
    // the other track as the pipe gives it
    let at_32_ms: Vec<(Duration, Vec<u8>)> = (ac3.iter().enumerate())
        .map(|(n, frame)| (AC3_FRAME * n as u32, frame.clone()))
        .collect();
    assert_eq!(of_track(&job, 1), at_32_ms);
    assert!(!scratch.exists());
}

/// What mkvmerge writes of the stream's AAC [measured]: the
/// AudioSpecificConfig of AAC LC at 48 kHz in stereo, a DefaultDuration of
/// 1024 samples, and no OutputSamplingFrequency
#[test]
fn a_transport_streams_aac_has_the_entry_mkvmerge_writes() {
    let dir = tempfile::tempdir().unwrap();
    let (path, _, _) = ac3_and_aac(dir.path());
    let job = through(
        piped_job(path, -10_000_000_000, &[1]),
        &dir.path().join("scratch.mkv"),
    );

    run(&job).unwrap();

    let file = output(&job);
    let [entry] = file.tracks() else {
        panic!("{} tracks", file.tracks().len());
    };
    assert_eq!(entry.child(id::CODEC_ID), Some(&b"A_AAC"[..]));
    // 00010 0011 0010 000: AAC LC, 48 kHz, two channels
    assert_eq!(entry.codec_private(), Some(&[0x11, 0x90][..]));
    assert_eq!(
        entry.default_duration(),
        Some(Duration::from_nanos(21_333_333))
    );
    let audio = children(entry.child(id::AUDIO).unwrap()).unwrap();
    let ids: Vec<id::Id> = audio.iter().map(|field| field.header.id).collect();
    assert!(ids.contains(&id::SAMPLING_FREQUENCY));
    assert!(!ids.contains(&id::OUTPUT_SAMPLING_FREQUENCY));
    assert!(!ids.contains(&id::BIT_DEPTH));
    // ffmpeg keeps room for the CodecPrivate in a Void of the entry
    let fields = children(entry.data()).unwrap();
    assert!(fields.iter().all(|field| field.header.id != id::VOID));
}

/// The write of the scratch file counts for the file once, and the read of
/// it once more. The write tells its share first, and ends at half
#[test]
fn the_progress_covers_ffmpegs_write_and_the_muxers_read() {
    let dir = tempfile::tempdir().unwrap();
    let (path, ac3, _) = ac3_and_aac(dir.path());
    let starts = Duration::from_secs(10);
    let ends = starts + AC3_FRAME * ac3.len() as u32;
    let job = piped_job(path, -10_000_000_000, &[0, 1]);
    let job = spanning(through(job, &dir.path().join("scratch.mkv")), starts, ends);
    let mut told = Vec::new();

    mux(
        &job,
        &testing::ffmpeg(),
        &mut |share| told.push(share),
        &AtomicBool::new(false),
    )
    .unwrap();

    assert!(told.is_sorted(), "{told:?}");
    assert!(told.contains(&0.5), "{told:?}");
    assert!(
        told.iter().any(|share| *share > 0.5 && *share < 1.0),
        "{told:?}"
    );
    assert_eq!(told.last(), Some(&1.0));
}

/// A packet 14 hours after the one before it fails the job, as it fails a
/// read of the pipe. The scratch file is written whole by then
#[test]
fn a_scratch_file_is_removed_after_a_failure_and_after_a_cancel() {
    let dir = tempfile::tempdir().unwrap();
    let aac = adts_frames(dir.path());
    // 14 hours after its first frame
    let mut stepped = aac_stream(0x100, 10 * TS_TICKS_PER_SECOND, &aac[..10]);
    stepped.units[9].pts = stepped.units[9]
        .pts
        .map(|pts| pts + 14 * 3600 * TS_TICKS_PER_SECOND);
    let path = dir.path().join("stepped.ts");
    std::fs::write(&path, mpeg_ts(&[stepped])).unwrap();
    let scratch = dir.path().join("scratch.mkv");
    let job = through(piped_job(path, -10_000_000_000, &[0]), &scratch);

    assert!(matches!(run(&job), Err(MuxError::Failed(_))));
    assert!(!scratch.exists());

    // ffmpeg reads the file as it plays, and writes the scratch file for
    // half a minute
    let mut long = aac_stream(0x101, 10 * TS_TICKS_PER_SECOND, &aac);
    long.units
        .push(TsUnit::at(40 * TS_TICKS_PER_SECOND, aac[0].clone()));
    let path = dir.path().join("long.ts");
    std::fs::write(&path, mpeg_ts(&[long])).unwrap();
    let job = read_as_it_plays(through(piped_job(path, -10_000_000_000, &[0]), &scratch));

    let (ended, _) = cancelled_midway(job);

    assert!(matches!(ended, Err(MuxError::Cancelled)), "{ended:?}");
    assert!(!scratch.exists());
}

/// Each read of a file writes a scratch file of its own, as each read of
/// the pipe starts an ffmpeg of its own
#[test]
fn a_second_read_of_a_file_writes_a_scratch_file_of_its_own() {
    let scratch = Path::new("out.mkv.remuxkit-tmp.0.0.mkv");

    assert_eq!(scratch_of_read(scratch, 0), scratch);
    assert_eq!(
        scratch_of_read(scratch, 1),
        Path::new("out.mkv.remuxkit-tmp.0.0.1.mkv")
    );
    assert_eq!(
        scratch_of_read(scratch, 2),
        Path::new("out.mkv.remuxkit-tmp.0.0.2.mkv")
    );
}

/// A synced track that a read of its own reads beside the one read of its
/// file: two ffmpegs write the file's tracks, each to a scratch file of its
/// own, at once. The AC-3 runs eight seconds, more than the first read
/// holds of its scratch file when the second ffmpeg writes
#[test]
fn two_reads_of_a_file_through_scratch_files_at_once_give_each_track_whole() {
    let dir = tempfile::tempdir().unwrap();
    let ac3: Vec<Vec<u8>> = ac3_frames(dir.path())
        .into_iter()
        .cycle()
        .take(250)
        .collect();
    let aac = adts_frames(dir.path());
    let start = 10 * TS_TICKS_PER_SECOND;
    let path = dir.path().join("in.ts");
    let streams = [
        ac3_stream(0x100, start, &ac3),
        aac_stream(0x101, start, &aac),
    ];
    std::fs::write(&path, mpeg_ts(&streams)).unwrap();
    let scratch = dir.path().join("scratch.mkv");
    let mut job = through(piped_job(path, -10_000_000_000, &[0, 1]), &scratch);
    job.tracks[1].sync = Some(TrackSync {
        shift_ms: 200,
        stretch: None,
    });
    job.tracks[1].alone = true;

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    let at_32_ms: Vec<(Duration, Vec<u8>)> = (ac3.iter().enumerate())
        .map(|(n, frame)| (AC3_FRAME * n as u32, frame.clone()))
        .collect();
    assert_eq!(of_track(&job, 1), at_32_ms);
    let shifted = of_track(&job, 2);
    let bytes: Vec<&[u8]> = shifted.iter().map(|(_, bytes)| &bytes[..]).collect();
    let without_headers: Vec<&[u8]> = aac.iter().map(|frame| &frame[7..]).collect();
    assert_eq!(bytes, without_headers);
    assert_eq!(shifted[0].0, Duration::from_millis(200));
    let left = std::fs::read_dir(dir.path()).unwrap();
    let left: Vec<String> = (left.map(|entry| entry.unwrap().file_name()))
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| name.starts_with("scratch"))
        .collect();
    assert_eq!(left, Vec::<String>::new());
}

/// An audio entry of `codec_id` as ffmpeg writes one of a transport stream:
/// the CodecPrivate, and the SamplingFrequency and OutputSamplingFrequency
/// of `rates`
fn written_entry(codec_id: &str, codec_private: &[u8], rates: [f64; 2]) -> TrackEntry {
    let mut audio = Vec::new();
    write_element(&mut audio, id::SAMPLING_FREQUENCY, &rates[0].to_be_bytes());
    write_element(
        &mut audio,
        id::OUTPUT_SAMPLING_FREQUENCY,
        &rates[1].to_be_bytes(),
    );
    write_uint(&mut audio, id::CHANNELS, 2);
    let mut data = Vec::new();
    write_uint(&mut data, id::TRACK_NUMBER, 1);
    write_element(&mut data, id::CODEC_ID, codec_id.as_bytes());
    write_element(&mut data, id::CODEC_PRIVATE, codec_private);
    write_element(&mut data, id::AUDIO, &audio);

    TrackEntry::from_source(&data).unwrap()
}

fn output_rate(entry: &TrackEntry) -> Option<f64> {
    let audio = children(entry.child(id::AUDIO).unwrap()).unwrap();
    let field = audio
        .iter()
        .find(|field| field.header.id == id::OUTPUT_SAMPLING_FREQUENCY)?;

    Some(read_float(field.data).unwrap())
}

/// A frame of AAC lasts 1024 samples at the rate the AudioSpecificConfig
/// states first, the core's: an HE-AAC config's SBR doubles the rate a
/// decoder puts out, and not the samples a frame codes (ISO/IEC 14496-3,
/// 1.6.2.1). An OutputSamplingFrequency that differs from the
/// SamplingFrequency stays
#[test]
fn an_aac_entrys_frame_lasts_1024_samples_of_its_configs_first_rate() {
    // 00010 0100 0010 000: 44.1 kHz
    let mut entry = written_entry("A_AAC", &[0x12, 0x10], [44100.0, 44100.0]);
    aac_entry_as_mkvmerge_writes_it(&mut entry).unwrap();
    assert_eq!(
        entry.default_duration(),
        Some(Duration::from_nanos(23_219_954))
    );
    assert_eq!(output_rate(&entry), None);

    // 00010 0110 0010 000 at 24 kHz, then the SBR extension of 48 kHz
    let config = [0x13, 0x10, 0x56, 0xE5, 0x98];
    let mut entry = written_entry("A_AAC", &config, [24000.0, 48000.0]);
    aac_entry_as_mkvmerge_writes_it(&mut entry).unwrap();
    assert_eq!(
        entry.default_duration(),
        Some(Duration::from_nanos(42_666_666))
    );
    assert_eq!(output_rate(&entry), Some(48000.0));

    // object type 31 escapes to 32 and 6 more bits: 11111 000000, then
    // 0011 of 48 kHz, 0010 and 000
    let mut entry = written_entry("A_AAC", &[0xF8, 0x06, 0x40], [48000.0, 48000.0]);
    aac_entry_as_mkvmerge_writes_it(&mut entry).unwrap();
    assert_eq!(
        entry.default_duration(),
        Some(Duration::from_nanos(21_333_333))
    );

    // index 15 escapes to a rate of 24 bits: 00010 1111, then 32000 as
    // 0x007D00, 0010 and 000
    let escaped = [0x17, 0x80, 0x3E, 0x80, 0x10];
    let mut entry = written_entry("A_AAC", &escaped, [32000.0, 32000.0]);
    aac_entry_as_mkvmerge_writes_it(&mut entry).unwrap();
    assert_eq!(
        entry.default_duration(),
        Some(Duration::from_nanos(32_000_000))
    );

    // another codec's entry stays as ffmpeg wrote it
    let mut ac3 = written_entry("A_AC3", &[], [48000.0, 48000.0]);
    aac_entry_as_mkvmerge_writes_it(&mut ac3).unwrap();
    assert_eq!(ac3.default_duration(), None);
    assert_eq!(output_rate(&ac3), Some(48000.0));
}
