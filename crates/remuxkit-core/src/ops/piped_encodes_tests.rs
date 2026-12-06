//! Encodes of the sound of files that ffmpeg's pipe carries, and of a bare
//! ADTS file, held to the plain remux of the same file. The mux feeds a
//! track to its encode as the reader of its file reads it. So the encode
//! holds what the track's plain remux holds, at the plain remux's times: a
//! decode of the encode gives the samples a decode of the plain remux's
//! track gives, from where the plain remux has its first block. ffmpeg's
//! stream of an encode counts in milliseconds. The files are written by
//! hand or by the bundle's ffmpeg

use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use muxkit::MatroskaFile;

use super::graph::anchor;
use super::piped_cut_start_tests::{
    AAC_FRAME_TICKS, AC3_FRAME_TICKS, DTS_FRAME_TICKS, LPCM_PACKET_TICKS, START, TS_DTS,
    ac3_frame_bytes, adts_frame_bytes, cut_into_pes, dts_frames, encoded_frames, whole_frames,
};
use super::piped_steps_back_tests::{cell, fixture};
use super::{Step, compile, mux, remux};
use crate::job::Divergence;
use crate::mux::Mux;
use crate::plan::PlanContext;
use crate::probe::{MediaInfo, TrackKind};
use crate::spec::{
    AudioCodec, AudioEncode, AudioIntents, Extraction, Intents, RemuxSpec, TrackRef, TrackTransform,
};
use crate::testing::{
    self, LPCM_5_1, TS_AC3, TS_ADTS_AAC, TS_AUDIO_STREAM, TS_LPCM, TS_PRIVATE_STREAM_1, TsStream,
    TsUnit, bluray_lpcm_payload, ffmpeg_to_file, hdmv_mpeg_ts, plan_context, probed, run_tool,
};

/// How far an encoded block may lie from the block of the plain remux it
/// is made of. ffmpeg's stream of an encode counts in whole milliseconds
const ENCODE_ROUNDS_BY: Duration = Duration::from_millis(1);

/// The encode of track `track` to FLAC
fn flac_of(track: TrackRef) -> TrackTransform {
    TrackTransform {
        track,
        intents: Intents::Audio(AudioIntents {
            sync: None,
            encode: Some(AudioEncode {
                codec: AudioCodec::Flac,
                bitrate_kbps: None,
                downmix: None,
            }),
        }),
    }
}

/// Runs the job of `spec` on the files that `probes` are the probes of, the
/// input's first. The job is one step of the mux. Returns its mux, and what
/// verify finds of its output and of its extractions
fn ran(spec: &RemuxSpec, probes: &[MediaInfo]) -> (Mux, Vec<Divergence>) {
    let context = PlanContext {
        sources: probes.to_vec(),
        ..plan_context(&probes[0])
    };
    let graph = compile(spec, &context, anchor(spec)).unwrap();
    let steps: Vec<&Step> = (graph.order().unwrap().into_iter())
        .map(|ix| &graph[ix].step)
        .collect();
    let [Step::Mux(planned)] = &steps[..] else {
        panic!("one step of the mux:\n{graph}");
    };
    crate::mux::mux(
        planned,
        &testing::ffmpeg(),
        &mut |_| {},
        &AtomicBool::new(false),
    )
    .unwrap();
    let uids = mux::planned_uids(steps.iter().copied(), &planned.output);
    let mut diverged = remux::verify(spec, &context, &probed(&planned.output), &uids);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let tools = testing::dev_tools();
    let extracted = super::extract::verify(&tools, spec, &context);
    diverged.extend(runtime.block_on(extracted).1);

    (planned.as_ref().clone(), diverged)
}

/// The samples a decode of the track at `place` among the tracks of the
/// Matroska file `file` gives, each held to its top 24 bits, which FLAC
/// keeps of a lossy source. The decode leaves the dynamic range of AC-3
/// as it is, as the encode does
fn decoded(file: &Path, place: usize) -> Vec<i32> {
    let raw = file.with_extension("raw");
    let text = |path: &Path| path.to_string_lossy().into_owned();
    let args = [
        "-v",
        "error",
        "-y",
        "-drc_scale",
        "0",
        "-i",
        &text(file),
        "-map",
        &format!("0:{place}"),
        "-f",
        "s32le",
        &text(&raw),
    ];
    run_tool(&testing::ffmpeg(), &args);
    let bytes = std::fs::read(&raw).unwrap();
    std::fs::remove_file(&raw).unwrap();

    (bytes.as_chunks::<4>().0.iter())
        .map(|sample| i32::from_le_bytes(*sample) >> 8)
        .collect()
}

/// The time of the first block of track `number` of the Matroska file
/// `file`
fn first_block(file: &Path, number: u64) -> Duration {
    let mut read = MatroskaFile::open(std::fs::File::open(file).unwrap()).unwrap();
    while let Some((of, packet)) = read.next_packet().unwrap() {
        if of == number {
            return packet.time;
        }
    }

    panic!("{} has no block of track {number}", file.display())
}

/// Asserts that the track at `place` of the output of `encoded` decodes to
/// the samples of the track at `place` of the output of `plain`, from
/// within a millisecond of the plain remux's first block
fn assert_holds_its_plain_remux(plain: &Mux, encoded: &Mux, place: usize, case: &str) {
    let number = place as u64 + 1;
    let (plain_first, encoded_first) = (
        first_block(&plain.output, number),
        first_block(&encoded.output, number),
    );
    assert!(
        plain_first.abs_diff(encoded_first) < ENCODE_ROUNDS_BY,
        "{case}: {encoded_first:?} for {plain_first:?}"
    );
    let (plain, encoded) = (
        decoded(&plain.output, place),
        decoded(&encoded.output, place),
    );
    assert_eq!(plain.len(), encoded.len(), "{case}");
    assert!(plain == encoded, "{case}: the samples");
}

/// The plain remux of the file of `probe` at `input` that keeps every
/// track, and the job that keeps them and encodes the track at `place` to
/// FLAC. Each writes beside the file, named after it and `place`
fn plain_and_encoded(probe: &MediaInfo, input: &Path, place: usize) -> (Mux, Mux) {
    let stem = input.file_stem().unwrap_or_default().to_string_lossy();
    let named = |name: &str| input.with_file_name(format!("{stem}-{name}-{place}.mkv"));
    let plain = RemuxSpec::keeping_all(probe, input, named("plain"));
    let mut encoded = RemuxSpec::keeping_all(probe, input, named("flac"));
    encoded.transforms = vec![flac_of(TrackRef::input(place as u64))];
    let (plain, plain_diverged) = ran(&plain, std::slice::from_ref(probe));
    assert_eq!(plain_diverged, [], "the plain remux");
    let (encoded, diverged) = ran(&encoded, std::slice::from_ref(probe));
    assert_eq!(diverged, [], "the encode of track {place}");

    (plain, encoded)
}

/// A transport stream of whole AC-3, AC-3 cut 300 bytes into its first
/// frame, AAC cut halfway into its first frame, DTS cut 300 bytes into its
/// first frame, and a Blu-ray's LPCM of 24 bits. The plain remux leaves out
/// the parts of frames that the sound starts with. The FLAC encode of each
/// track holds the samples of the track's plain remux, from its first
/// block, and verify finds nothing
#[test]
fn each_sound_of_a_transport_stream_encodes_to_the_samples_of_its_plain_remux() {
    let dir = tempfile::tempdir().unwrap();
    let ac3 = encoded_frames(
        dir.path(),
        &["-c:a", "ac3", "-b:a", "192k"],
        "ac3",
        ac3_frame_bytes,
    );
    let aac = encoded_frames(dir.path(), &["-c:a", "aac"], "adts", adts_frame_bytes);
    let dts = dts_frames();
    let lpcm = (0..200).map(|n| {
        let samples = (n * 240, 240);
        let payload = bluray_lpcm_payload(LPCM_5_1, 24, samples, |channel, n| {
            (((n * 7 + channel * 1000) % 4096) as i32 - 2048) << 12
        });
        TsUnit::at(START + n as u64 * LPCM_PACKET_TICKS, payload)
    });
    let stream = |pid, stream_type, stream_id, units| TsStream {
        pid,
        stream_type,
        stream_id,
        language: None,
        units,
    };
    let streams = [
        stream(
            0x1100,
            TS_AC3,
            TS_PRIVATE_STREAM_1,
            whole_frames(&ac3, AC3_FRAME_TICKS),
        ),
        stream(
            0x1101,
            TS_AC3,
            TS_PRIVATE_STREAM_1,
            cut_into_pes(&ac3, AC3_FRAME_TICKS, (300, 2000)),
        ),
        stream(
            0x1102,
            TS_ADTS_AAC,
            TS_AUDIO_STREAM,
            cut_into_pes(&aac, AAC_FRAME_TICKS, (aac[0].len() / 2, 2000)),
        ),
        stream(
            0x1103,
            TS_DTS,
            TS_PRIVATE_STREAM_1,
            cut_into_pes(&dts, DTS_FRAME_TICKS, (300, 2000)),
        ),
        stream(0x1104, TS_LPCM, TS_PRIVATE_STREAM_1, lpcm.collect()),
    ];
    let input = dir.path().join("in.m2ts");
    std::fs::write(&input, hdmv_mpeg_ts(&streams)).unwrap();
    let probe = probed(&input);

    for (place, case) in ["AC-3", "cut AC-3", "cut AAC", "cut DTS", "LPCM"]
        .into_iter()
        .enumerate()
    {
        let (plain, encoded) = plain_and_encoded(&probe, &input, place);
        assert_holds_its_plain_remux(&plain, &encoded, place, case);
    }
}

/// A program stream of the fixture's cell 3 s into the clock, then the
/// same cell 20 s into it: a jump ahead. And one of the cell 20 s into the
/// clock, then 3 s into it: a step back, of the clock references too. The
/// plain remux closes each, and each track goes straight on at the join.
/// The FLAC encode of the AC-3 and of the MP2 holds the samples of the
/// plain remux, so the sound after the join lies where the plain remux has
/// it. So does the FLAC file of an encode that is only extracted. The job
/// does not fail, and verify finds nothing
#[test]
fn a_program_streams_sound_encodes_across_a_jump_and_a_step_back_of_its_clock() {
    let dir = tempfile::tempdir().unwrap();
    let vob = fixture();
    let joins = [
        (
            "a jump ahead",
            [cell(&vob, 3000, false), cell(&vob, 20_000, false)],
        ),
        (
            "a step back",
            [cell(&vob, 20_000, false), cell(&vob, 3000, false)],
        ),
    ];
    for (n, (case, cells)) in joins.into_iter().enumerate() {
        let input = dir.path().join(format!("joined-{n}.vob"));
        std::fs::write(&input, cells.concat()).unwrap();
        let probe = probed(&input);
        let of_kind = |of: TrackKind| {
            let tracks = probe.selectable().filter(move |(kind, _)| *kind == of);
            tracks.map(|(_, common)| common.index as usize)
        };
        let picture = of_kind(TrackKind::Video).next().unwrap();
        for place in of_kind(TrackKind::Audio).collect::<Vec<usize>>() {
            let (plain, encoded) = plain_and_encoded(&probe, &input, place);
            assert_holds_its_plain_remux(&plain, &encoded, place, case);

            let track = TrackRef::input(place as u64);
            let flac = dir.path().join(format!("extracted-{n}-{place}.flac"));
            let output = dir.path().join(format!("picture-{n}-{place}.mkv"));
            let mut extracting = RemuxSpec::keeping_all(&probe, &input, output);
            extracting
                .select_tracks(&[TrackRef::input(picture as u64)])
                .unwrap();
            extracting.transforms = vec![flac_of(track)];
            extracting.extracts = vec![Extraction::track(track, &flac)];
            let (_, diverged) = ran(&extracting, std::slice::from_ref(&probe));
            assert_eq!(diverged, [], "{case}: the extraction of track {place}");
            let samples = decoded(&flac, 0) == decoded(&plain.output, place);
            assert!(samples, "{case}: the samples of track {place}'s extraction");
        }
    }
}

/// A bare ADTS file of AAC, as the input and as an extra beside a Matroska
/// input. The FLAC encode of its track holds the samples of the plain
/// remux's track, from its first block
#[test]
fn an_adts_files_sound_encodes_to_the_samples_of_its_plain_remux() {
    let dir = tempfile::tempdir().unwrap();
    let tone = "sine=frequency=440:sample_rate=48000:duration=2";
    let lavfi = ["-f", "lavfi", "-i", tone];
    let adts = ffmpeg_to_file(
        dir.path(),
        "tone.aac",
        &[&lavfi[..], &["-c:a", "aac", "-f", "adts"]].concat(),
    );
    let matroska = ffmpeg_to_file(
        dir.path(),
        "film.mka",
        &[&lavfi[..], &["-c:a", "ac3", "-f", "matroska"]].concat(),
    );
    let adts_probe = probed(&adts);
    let (plain, encoded) = plain_and_encoded(&adts_probe, &adts, 0);
    assert_holds_its_plain_remux(&plain, &encoded, 0, "the input");

    let film = probed(&matroska);
    let probes = [film.clone(), adts_probe.clone()];
    let beside = |output: &str| {
        let mut spec = RemuxSpec::keeping_all(&film, &matroska, dir.path().join(output));
        spec.add_extra(adts.clone(), &adts_probe).unwrap();
        spec
    };
    let (plain, plain_diverged) = ran(&beside("plain.mkv"), &probes);
    assert_eq!(plain_diverged, []);
    let mut encoding = beside("flac.mkv");
    encoding.transforms = vec![flac_of(TrackRef::new(1, 0))];
    let (encoded, diverged) = ran(&encoding, &probes);
    assert_eq!(diverged, []);
    assert_holds_its_plain_remux(&plain, &encoded, 1, "an extra");
}

/// A transport stream of AC-3 whose second track starts ten frames ahead
/// of its first. The job keeps the first track alone, and extracts the
/// FLAC and the Opus encode of the second. The read of the file starts the
/// first track at 0, and would leave out the second track's frames ahead
/// of it. Each extraction holds every frame of the second track: the FLAC
/// decodes to the samples of the plain remux of that track alone. A file
/// of its own starts at 0, so the Opus file starts there
#[test]
fn the_extraction_of_an_encode_of_a_track_ahead_of_the_kept_ones_holds_each_frame() {
    let dir = tempfile::tempdir().unwrap();
    let ac3 = encoded_frames(
        dir.path(),
        &["-c:a", "ac3", "-b:a", "192k"],
        "ac3",
        ac3_frame_bytes,
    );
    let ahead = START - 10 * AC3_FRAME_TICKS;
    let early = (ac3.iter().enumerate())
        .map(|(n, frame)| TsUnit::at(ahead + n as u64 * AC3_FRAME_TICKS, frame.clone()));
    let stream = |pid, units| TsStream {
        pid,
        stream_type: TS_AC3,
        stream_id: TS_PRIVATE_STREAM_1,
        language: None,
        units,
    };
    let streams = [
        stream(0x1100, whole_frames(&ac3, AC3_FRAME_TICKS)),
        stream(0x1101, early.collect()),
    ];
    let input = dir.path().join("in.ts");
    std::fs::write(&input, hdmv_mpeg_ts(&streams)).unwrap();
    let probe = probed(&input);
    let (first, second) = (TrackRef::input(0), TrackRef::input(1));
    let probes = std::slice::from_ref(&probe);

    let at = |name: &str| dir.path().join(name);
    let mut alone = RemuxSpec::keeping_all(&probe, &input, at("alone.mkv"));
    alone.select_tracks(&[second]).unwrap();
    let (alone, _) = ran(&alone, probes);

    let extracting = |transform: TrackTransform, file: &str| {
        let mut spec = RemuxSpec::keeping_all(&probe, &input, at(&format!("{file}.mkv")));
        spec.select_tracks(&[first]).unwrap();
        spec.transforms = vec![transform];
        spec.extracts = vec![Extraction::track(second, at(file))];
        let (_, diverged) = ran(&spec, probes);
        assert_eq!(diverged, [], "{file}");
    };
    extracting(flac_of(second), "second.flac");
    let mut opus = flac_of(second);
    opus.intents = opus.intents.with_audio_encode(Some(AudioEncode {
        codec: AudioCodec::Opus,
        bitrate_kbps: Some(192),
        downmix: None,
    }));
    extracting(opus, "second.opus");

    let flac = decoded(&at("second.flac"), 0);
    assert!(flac == decoded(&alone.output, 0), "the FLAC's samples");
    let opus = probed(&at("second.opus"));
    let opus_start = opus.tracks[0].common().unwrap().start_secs;
    assert!(
        opus_start.is_some_and(|start| (0.0..0.1).contains(&start)),
        "{opus_start:?}"
    );
}
