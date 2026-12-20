//! A converted track whose reader leaves frames of its file out. A pass
//! that writes a metadata file into the frames gives each frame the
//! file's entry of the frame's place in display order. The file counts
//! every frame the source holds. A pass that writes a metadata file out of
//! the frames goes on where frames are left out, and its file holds the
//! frames of the output. The entries a test expects are worked out by hand
//! from the pictures' order counts

use muxkit::id;

use crate::dovi::{Conversion, NalBuf, StreamFormat, TemporalUnitBuf};
use crate::spec::{DolbyVision, DvTarget, Hdr10Plus, VideoCodec};
use crate::testing::av1::{
    DynamicHdrAv1Source, DynamicMetadataObu, IVF_HEADER, av1_units, matroska_av1_codec_private,
    rpu_level1_average, rpu_of_more_than_512_bytes, shown_frame_metadata,
};
use crate::testing::{
    self, Element, block, cluster, hdr10plus_frame, hdr10plus_json, hdr10plus_json_averages,
    hdr10plus_sei, hevc_frame, matroska, nals, reading_pass, rpu_file_of, rpu_nal, simple_block,
    track_entry,
};

use super::conversion_tests::{
    AUD, EL, RPU_TYPE, TRAIL, converted_at, p7_film_of, p7_mp4, removing_dolby_vision,
    run_converting, units_of, writing_rpus, written,
};
use super::hevc_access_units_tests::{bare_hevc_job, sets};
use super::hevc_syntax_tests::{
    B_SLICE, CRA_NUT, I_SLICE, IDR_N_LP, P_SLICE, RASL_N, RASL_R, TRAIL_N, TRAIL_R, slice,
};
use super::tests::{annex_b, film, kept, run};
use super::{Mux, MuxError, MuxedTrack, Source};

/// The NAL unit type of an SEI prefix
const SEI_PREFIX_TYPE: u8 = 39;

/// The RPUs of `count` frames, each of its own L1 average
fn rpus(count: usize) -> Vec<NalBuf> {
    (0..count).map(rpu_of_more_than_512_bytes).collect()
}

/// The place in `rpus` of the RPU of each of the output's frames, in the
/// output's order
fn entries_written(job: &Mux, rpus: &[NalBuf]) -> Vec<usize> {
    let frames = written(&job.output).into_iter().map(|packet| packet.frame);
    let rpu_of = |frame: Vec<u8>| {
        let units = units_of(&frame);
        let rpu = units.into_iter().find(|unit| unit[0] >> 1 == RPU_TYPE);
        let rpu = rpu.expect("each frame holds an RPU");
        rpus.iter()
            .position(|entry| *entry == rpu)
            .expect("an RPU of the file")
    };

    frames.map(rpu_of).collect()
}

/// The job that converts the bare HEVC stream of `units`, written into
/// `dir`, by an RPU file of `rpus`, with the conversion
fn bare_stream_writing(
    dir: &std::path::Path,
    units: &[Vec<NalBuf>],
    rpus: &[NalBuf],
) -> (Mux, Conversion) {
    let path = dir.join("in.hevc");
    std::fs::write(&path, annex_b(&units.concat())).unwrap();
    let rpu_file = dir.join("in.bin");
    std::fs::write(&rpu_file, rpu_file_of(rpus)).unwrap();

    (
        bare_hevc_job(path.clone(), 1 << 30),
        writing_rpus(&path, &rpu_file),
    )
}

/// A bare stream that starts at a CRA picture leaves out its RASL pictures,
/// and one cut ahead of its first keyframe leaves out the pictures ahead of
/// it too. Every one of them is shown ahead of every picture kept. The
/// pass passes over their entries: each kept frame takes the entry of its
/// place among all the stream's pictures, as the pass over the whole
/// stream gives it
#[test]
fn the_entries_of_the_frames_left_out_at_a_streams_start_are_passed_over() {
    let dir = tempfile::tempdir().unwrap();
    // shown in the order of their counts 1 to 8: entries 1, 0, 4, 3, 2, 6
    // and 5 in the stream's order
    let cut_ahead_of_its_keyframe = vec![
        sets(),
        vec![slice(TRAIL_R, P_SLICE, 2, 0)],
        vec![slice(TRAIL_N, B_SLICE, 1, 1)],
        vec![slice(CRA_NUT, I_SLICE, 6, 2)],
        vec![slice(RASL_N, B_SLICE, 4, 3)],
        vec![slice(RASL_N, B_SLICE, 3, 4)],
        vec![slice(TRAIL_R, P_SLICE, 8, 5)],
        vec![slice(TRAIL_N, B_SLICE, 7, 6)],
    ];
    let cases = [
        (starting_at_a_cra(), 10, vec![3, 5, 4, 9, 7, 6, 8]),
        (cut_ahead_of_its_keyframe, 7, vec![4, 6, 5]),
    ];

    for (units, pictures, kept) in cases {
        let rpus = rpus(pictures);
        let (job, conversion) = bare_stream_writing(dir.path(), &units, &rpus);
        run_converting(&job, &converted_at(0, conversion)).unwrap();

        assert_eq!(entries_written(&job, &rpus), kept);

        // a file of another count names its count and the stream's
        let (job, conversion) = bare_stream_writing(dir.path(), &units, &self::rpus(pictures + 1));
        let expected = format!("{} RPUs, the stream has {pictures} frames", pictures + 1);
        match run_converting(&job, &converted_at(0, conversion)) {
            Err(MuxError::Failed(reason)) => assert!(reason.contains(&expected), "{reason}"),
            other => panic!("{other:?}"),
        }
    }
}

/// A bare stream that starts at a CRA picture, with three RASL pictures
/// that the framer leaves out, then six pictures it keeps. Its pictures
/// are shown in the order of their counts 5 to 14: entries 3, 1, 0, 2, 5,
/// 4, 9, 7, 6 and 8 in the stream's order
fn starting_at_a_cra() -> Vec<Vec<NalBuf>> {
    vec![
        sets(),
        vec![slice(CRA_NUT, I_SLICE, 8, 0)],
        vec![slice(RASL_R, B_SLICE, 6, 1)],
        vec![slice(RASL_N, B_SLICE, 5, 2)],
        vec![slice(RASL_N, B_SLICE, 7, 3)],
        vec![slice(TRAIL_R, P_SLICE, 10, 4)],
        vec![slice(TRAIL_N, B_SLICE, 9, 5)],
        vec![slice(CRA_NUT, I_SLICE, 14, 6)],
        vec![slice(RASL_N, B_SLICE, 12, 7)],
        vec![slice(RASL_N, B_SLICE, 11, 8)],
        vec![slice(TRAIL_R, P_SLICE, 13, 9)],
    ]
}

/// The job that converts the bare HEVC stream of `units`, written into
/// `dir`, by an HDR10+ file of an entry for each of `averages`, and the
/// conversion
fn bare_stream_writing_hdr10plus(
    dir: &std::path::Path,
    units: &[Vec<NalBuf>],
    averages: &[u32],
) -> (Mux, Conversion) {
    let path = dir.join("in.hevc");
    std::fs::write(&path, annex_b(&units.concat())).unwrap();
    let json = dir.join("in.json");
    let frames: Vec<String> = averages.iter().copied().map(hdr10plus_frame).collect();
    std::fs::write(&json, hdr10plus_json(&frames)).unwrap();
    let conversion = Conversion {
        hdr10plus_in: Some(json),
        ..reading_pass(path.clone(), StreamFormat::Raw, None)
    };

    (bare_hevc_job(path, 1 << 30), conversion)
}

/// The entries of an HDR10+ file of the frames a bare stream leaves out at
/// its start are passed over, as an RPU file's are. Each kept frame holds
/// the HDR10+ metadata of its place among all the stream's pictures, ahead
/// of its slice
#[test]
fn an_hdr10plus_files_entries_of_the_frames_left_out_at_a_streams_start_are_passed_over() {
    let dir = tempfile::tempdir().unwrap();
    let averages: Vec<u32> = (1..=10).map(|n| 100 * n).collect();
    let (job, conversion) =
        bare_stream_writing_hdr10plus(dir.path(), &starting_at_a_cra(), &averages);
    run_converting(&job, &converted_at(0, conversion)).unwrap();

    let frames = written(&job.output).into_iter().map(|packet| packet.frame);
    let entries: Vec<usize> = frames
        .map(|frame| {
            let units = units_of(&frame);
            let sei = units
                .into_iter()
                .find(|unit| unit[0] >> 1 == SEI_PREFIX_TYPE);
            let sei = sei.expect("each frame holds HDR10+ metadata");
            let of_entry = |average: &u32| hdr10plus_sei(*average) == sei;
            averages
                .iter()
                .position(of_entry)
                .expect("an entry of the file")
        })
        .collect();
    assert_eq!(entries, [3, 5, 4, 9, 7, 6, 8]);
}

/// A metadata file of fewer entries than the frames a bare stream leaves
/// out at its start runs out ahead of the first frame kept. The failure
/// states the entries the file holds
#[test]
fn a_file_of_fewer_entries_than_the_frames_left_out_states_its_own_count() {
    let dir = tempfile::tempdir().unwrap();
    let units = starting_at_a_cra();
    let failure_of = |(job, conversion): (Mux, Conversion)| match run_converting(
        &job,
        &converted_at(0, conversion),
    ) {
        Err(MuxError::Failed(reason)) => reason,
        other => panic!("{other:?}"),
    };

    for (count, held) in [(1, "1 RPU"), (2, "2 RPUs")] {
        let failure = failure_of(bare_stream_writing(dir.path(), &units, &rpus(count)));
        let expected = format!("the RPU file has {held}, the stream has more frames");
        assert!(failure.contains(&expected), "{failure}");
    }
    for (count, held) in [(1, "1 entry"), (2, "2 entries")] {
        let averages = &[100, 200][..count];
        let writing = bare_stream_writing_hdr10plus(dir.path(), &units, averages);
        let failure = failure_of(writing);
        let expected = format!("the HDR10+ file has {held}, the stream has more frames");
        assert!(failure.contains(&expected), "{failure}");
    }
}

/// What the read of a bare stream met reaches the job's warnings where the
/// stage looked at the read for frames left out, as it does without a
/// conversion: the pictures left out at the stream's start
#[test]
fn what_the_read_met_reaches_the_jobs_warnings_through_the_stage() {
    let dir = tempfile::tempdir().unwrap();
    let (job, conversion) = bare_stream_writing(dir.path(), &starting_at_a_cra(), &rpus(10));
    let plain = run(&job).unwrap();
    assert!(!plain.is_empty(), "the read of the plain mux warns");

    let converted = run_converting(&job, &converted_at(0, conversion)).unwrap();
    for warning in plain {
        assert!(converted.contains(&warning), "{warning} in {converted:?}");
    }
}

/// An MP4 track's reader leaves out no frame of a pass that writes an RPU
/// file into the frames. Each of the five frames, shown as 0, 3, 1, 2 and
/// 4, holds the file's entry of its place
#[test]
fn an_mp4_track_through_a_pass_that_writes_an_rpu_file_gives_each_frame_its_entry() {
    let dir = tempfile::tempdir().unwrap();
    let path = p7_mp4(dir.path());
    let job = Mux {
        sources: vec![Source::Mp4(path.clone())],
        tracks: vec![MuxedTrack {
            named: None,
            ..kept(1, 1001)
        }],
        ..super::tests::job(dir.path(), &film(Vec::new()))
    };
    let rpus = rpus(5);
    let rpu_file = dir.path().join("in.bin");
    std::fs::write(&rpu_file, rpu_file_of(&rpus)).unwrap();
    let conversion = Conversion {
        format: StreamFormat::Mp4,
        ..writing_rpus(&path, &rpu_file)
    };
    run_converting(&job, &converted_at(0, conversion)).unwrap();

    assert_eq!(entries_written(&job, &rpus), [0, 3, 1, 2, 4]);
}

/// A bare stream that ends inside the header of its last picture's slice
/// leaves that picture out. It may be shown ahead of others. So a pass
/// that writes a metadata file into the frames fails the job by name, also
/// with a file of as many entries as the frames kept. A pass that writes
/// no such file converts the frames
#[test]
fn a_bare_stream_cut_inside_a_picture_fails_a_pass_that_writes_files_into_the_frames() {
    let dir = tempfile::tempdir().unwrap();
    let mut units = vec![
        sets(),
        vec![slice(IDR_N_LP, I_SLICE, 0, 0)],
        vec![slice(TRAIL_R, P_SLICE, 3, 1)],
        vec![slice(TRAIL_N, B_SLICE, 1, 2)],
        vec![slice(TRAIL_N, B_SLICE, 2, 3)],
    ];
    // the last slice's header and one byte of its fields
    let last = units.last_mut().unwrap();
    last[0].truncate(3);

    for count in [4, 3] {
        let (job, conversion) = bare_stream_writing(dir.path(), &units, &rpus(count));
        match run_converting(&job, &converted_at(0, conversion)) {
            Err(MuxError::Failed(reason)) => {
                assert!(reason.contains("cut short or damaged"), "{reason}");
                assert!(reason.contains("track 0"), "{reason}");
            }
            other => panic!("{other:?}"),
        }
    }

    let (job, _) = bare_stream_writing(dir.path(), &units, &rpus(3));
    let dropping = Conversion {
        hdr10plus: Some(Hdr10Plus::Drop),
        ..reading_pass(job.input().to_owned(), StreamFormat::Raw, None)
    };
    run_converting(&job, &converted_at(0, dropping)).unwrap();
    assert_eq!(written(&job.output).len(), 3);
}

/// A Matroska file cut short, and one damaged inside a block, whose read
/// goes on at the next cluster, leave frames out. A pass that writes a
/// metadata file into the frames fails the job by name. A pass that writes
/// no such file converts the frames the read gives
#[test]
fn a_matroska_file_cut_short_or_damaged_fails_a_pass_that_writes_files_into_the_frames() {
    let dir = tempfile::tempdir().unwrap();
    let rpus = rpus(12);
    let film = p7_film_of(3, &|n| vec![rpus[n].clone()]);
    let cut = film[..film.len() - 3].to_vec();
    // the third frame of the first group, a SimpleBlock at 40 ms, whose
    // size of two bytes becomes one that runs past the file's end
    let frame = hevc_frame(&[AUD, TRAIL, &rpus[2], EL]);
    let body = block(1, 40, 0, &frame);
    let at = film.windows(body.len()).position(|w| w == body).unwrap();
    assert_eq!((film[at - 3], film[at - 2] & 0xC0), (0xA3, 0x40));
    let mut damaged = film.clone();
    damaged[at - 2..at].copy_from_slice(&[0x7F, 0xFE]);

    for file in [cut, damaged] {
        let mut job = super::tests::job(dir.path(), &file);
        job.tracks = vec![kept(1, 201), kept(2, 202)];
        let rpu_file = dir.path().join("in.bin");
        std::fs::write(&rpu_file, rpu_file_of(&rpus)).unwrap();
        let conversion = writing_rpus(job.input(), &rpu_file);
        match run_converting(&job, &converted_at(0, conversion)) {
            Err(MuxError::Failed(reason)) => {
                assert!(reason.contains("cut short or damaged"), "{reason}");
                let named = format!("track {}", job.tracks[0].label);
                assert!(reason.contains(&named), "{reason}");
            }
            other => panic!("{other:?}"),
        }
        // the frames written ahead of the failure, each shown 40 ms after
        // the one before, hold the entries of their places
        let video = written(&job.output)
            .into_iter()
            .filter(|packet| packet.track == 1);
        for packet in video {
            let units = units_of(&packet.frame);
            let rpu = units.into_iter().find(|unit| unit[0] >> 1 == RPU_TYPE);
            let entry = rpus.iter().position(|entry| Some(entry) == rpu.as_ref());
            let place = (packet.time.as_millis() / 40) as usize;
            assert_eq!(entry, Some(place), "the frame at {:?}", packet.time);
        }

        let removing = removing_dolby_vision(job.input(), StreamFormat::Matroska, Some(1));
        let warnings = run_converting(&job, &converted_at(0, removing)).unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
    }
}

/// The conversion of track 1 of `input` to profile 8.1, which writes the
/// RPU file `rpu_out` or the HDR10+ JSON `hdr10plus_out` out of the frames
fn to_81_writing_out(
    input: &std::path::Path,
    rpu_out: Option<std::path::PathBuf>,
    hdr10plus_out: Option<std::path::PathBuf>,
) -> Conversion {
    Conversion {
        dolby_vision: Some(DolbyVision {
            target: DvTarget::Profile81,
            ..DolbyVision::default()
        }),
        rpu_out,
        hdr10plus_out,
        ..reading_pass(input.to_owned(), StreamFormat::Matroska, Some(1))
    }
}

/// A Matroska file cut inside the sound block behind its last frame leaves
/// no frame out. One whose second cluster's ID is zeroed leaves out the four
/// frames of that cluster. A pass that changes the frames and writes an RPU
/// file or an HDR10+ JSON out of them goes on past each. The job warns of
/// what the read met. The file holds an entry for each frame of the output,
/// in display order, as it does of the whole file
#[test]
fn a_pass_that_changes_frames_and_writes_files_out_warns_where_frames_are_left_out() {
    let dir = tempfile::tempdir().unwrap();
    let rpu = rpu_nal("transformers");
    let film = p7_film_of(3, &|n| vec![hdr10plus_sei(100 + n as u32), rpu.clone()]);
    let cut = film[..film.len() - 3].to_vec();
    let cluster_id = id::CLUSTER.to_be_bytes();
    let clusters = film
        .windows(4)
        .enumerate()
        .filter(|(_, w)| *w == cluster_id);
    let (second, _) = clusters.clone().nth(1).unwrap();
    assert_eq!(clusters.count(), 3);
    let mut damaged = film.clone();
    damaged[second..second + 4].fill(0);
    // the AverageRGBs of the frames of `groups` in display order: a
    // group's frames are shown as 0, 2, 3, 1
    let shown = |groups: &[u32]| -> Vec<u32> {
        let averages = |group: &u32| [0, 2, 3, 1].map(|frame| 100 + group * 4 + frame);

        groups.iter().flat_map(averages).collect()
    };
    let files = [
        (&film, shown(&[0, 1, 2]), 0),
        (&cut, shown(&[0, 1, 2]), 1),
        (&damaged, shown(&[0, 2]), 1),
    ];
    let files_out = [
        (Some(dir.path().join("out.bin")), None),
        (None, Some(dir.path().join("out.json"))),
    ];

    for (rpu_out, hdr10plus_out) in files_out {
        for (file, averages, warned) in &files {
            let mut job = super::tests::job(dir.path(), file);
            job.tracks = vec![kept(1, 201), kept(2, 202)];
            let conversion = to_81_writing_out(job.input(), rpu_out.clone(), hdr10plus_out.clone());
            let warnings = run_converting(&job, &converted_at(0, conversion)).unwrap();
            assert_eq!(warnings.len(), *warned, "{warnings:?}");

            let frames = written(&job.output).into_iter();
            let frames = frames.filter(|packet| packet.track == 1).count();
            assert_eq!(frames, averages.len());
            if let Some(path) = &rpu_out {
                let file = std::fs::read(path).unwrap();
                assert_eq!(nals(&file).len(), frames, "{}", path.display());
            }
            if let Some(path) = &hdr10plus_out {
                assert_eq!(&hdr10plus_json_averages(path), averages);
            }
        }
    }
}

/// A Cluster that starts inside a cluster of a damaged size is read with
/// every block, and the read says that it leaves nothing out. A pass that
/// writes an RPU file out of the frames then writes every entry, as it
/// does from the whole file, and the job warns of the size
#[test]
fn a_cluster_inside_a_cluster_of_a_damaged_size_leaves_no_entry_out_of_the_files_read_out() {
    let dir = tempfile::tempdir().unwrap();
    let rpu = rpu_nal("transformers");
    let film = p7_film_of(3, &|n| vec![hdr10plus_sei(100 + n as u32), rpu.clone()]);
    let cluster_id = id::CLUSTER.to_be_bytes();
    let first = film.windows(4).position(|w| w == cluster_id).unwrap();
    // the first cluster's size reaches 4 bytes into the second cluster
    let header = muxkit::ebml::Header::parse(&film[first..]).unwrap();
    let grown = muxkit::ebml::Header {
        size: header.size.map(|size| size + 4),
        ..header
    };
    let mut resized = Vec::new();
    grown.write(&mut resized);
    let mut damaged = film.clone();
    damaged[first..first + resized.len()].copy_from_slice(&resized);

    let mut read_out = Vec::new();
    for (n, file) in [&film, &damaged].into_iter().enumerate() {
        let mut job = super::tests::job(dir.path(), file);
        job.tracks = vec![kept(1, 201), kept(2, 202)];
        let rpu_out = dir.path().join(format!("out-{n}.bin"));
        let conversion = to_81_writing_out(job.input(), Some(rpu_out.clone()), None);
        let warnings = run_converting(&job, &converted_at(0, conversion)).unwrap();
        read_out.push((warnings, std::fs::read(&rpu_out).unwrap()));
    }

    let [(whole_warnings, whole), (warnings, entries)] = &read_out[..] else {
        unreachable!("two jobs");
    };
    assert_eq!(entries, whole);
    assert_eq!(warnings.len(), whole_warnings.len() + 1, "{warnings:?}");
}

/// A Matroska file of an AV1 track of `units` in two clusters, a frame a
/// millisecond
fn av1_film(av1c: &[u8], units: &[TemporalUnitBuf]) -> Vec<u8> {
    let picture = vec![
        Element::uint(id::PIXEL_WIDTH, IVF_HEADER.width.into()),
        Element::uint(id::PIXEL_HEIGHT, IVF_HEADER.height.into()),
    ];
    let fields = vec![
        Element::uint(id::TRACK_TYPE, 1),
        Element::Data(id::CODEC_ID, VideoCodec::Av1.codec_id().as_bytes().to_vec()),
        Element::Data(id::CODEC_PRIVATE, av1c.to_vec()),
        Element::Master(id::VIDEO, picture),
    ];
    let info = vec![Element::uint(id::TIMESTAMP_SCALE, 1_000_000)];
    let half = units.len() / 2;
    let blocks = |from: usize, to: usize| {
        let of = |n: usize| simple_block(1, (n - from) as i16, &units[n]);
        (from..to).map(of).collect()
    };

    matroska(vec![
        Element::Master(id::INFO, info),
        Element::Master(id::TRACKS, vec![track_entry(1, 101, fields)]),
        cluster(0, blocks(0, half)),
        cluster(half as u64, blocks(half, units.len())),
    ])
}

/// `av1_film` whose `damaged` frame of the first cluster has a size that
/// does not read. The read goes on at the second cluster
fn damaged_av1_film(av1c: &[u8], units: &[TemporalUnitBuf], damaged: usize) -> Vec<u8> {
    let film = av1_film(av1c, units);
    // a size whose first byte names no length
    let body = block(1, damaged as i16, 0x80, &units[damaged]);
    let at = film.windows(body.len()).position(|w| w == body).unwrap();
    let size_at = (1..=8).find(|back| film[at - back - 1] == 0xA3).unwrap();
    let mut damaged = film;
    damaged[at - size_at] = 0;

    damaged
}

/// An AV1 pass gives each frame the entry of its place as it takes it. A
/// Matroska file damaged inside a block, whose read goes on at the next
/// cluster, leaves frames out, so a pass that writes an RPU file into the
/// frames fails the job by name. No frame written ahead of the failure
/// holds the entry of another place, also with a file of as many entries
/// as the frames read
#[test]
fn a_damaged_matroska_file_fails_an_av1_pass_that_writes_files_into_the_frames() {
    let dir = tempfile::tempdir().unwrap();
    let source = DynamicHdrAv1Source::write(&testing::ffmpeg(), dir.path());
    let units = av1_units(&source.matroska);
    let av1c = matroska_av1_codec_private(&source.matroska);
    let mut job = super::tests::job(dir.path(), &damaged_av1_film(&av1c, &units, 2));
    job.tracks = vec![kept(1, 101)];

    for count in [units.len(), units.len() - 3] {
        let rpu_file = dir.path().join("in.bin");
        std::fs::write(&rpu_file, rpu_file_of(&source.rpus[..count])).unwrap();
        let conversion = writing_rpus(job.input(), &rpu_file);
        match run_converting(&job, &converted_at(0, conversion)) {
            Err(MuxError::Failed(reason)) => {
                assert!(reason.contains("cut short or damaged"), "{reason}");
            }
            other => panic!("{other:?}"),
        }

        let written = written(&job.output).into_iter().map(|packet| packet.frame);
        let metadata = shown_frame_metadata(&written.collect::<Vec<_>>());
        for (place, of_frame) in metadata.iter().enumerate() {
            let rpus = of_frame.iter().filter_map(|metadata| match metadata {
                DynamicMetadataObu::Rpu(rpu) => Some(rpu_level1_average(rpu)),
                DynamicMetadataObu::Hdr10Plus(_) => None,
            });
            let averages: Vec<u16> = rpus.collect();
            let own = DynamicHdrAv1Source::level1_average(place);
            assert_eq!(averages, [own], "the frame at {place}");
        }
    }
}

/// The RPU of each frame of `frames`, an AV1 track's temporal units, by its
/// L1 average
fn rpu_averages(frames: &[Vec<u8>]) -> Vec<Vec<u16>> {
    let metadata = shown_frame_metadata(frames);
    let of_frame = |metadata: &Vec<DynamicMetadataObu>| {
        let rpus = metadata.iter().filter_map(|metadata| match metadata {
            DynamicMetadataObu::Rpu(rpu) => Some(rpu_level1_average(rpu)),
            DynamicMetadataObu::Hdr10Plus(_) => None,
        });
        rpus.collect()
    };

    metadata.iter().map(of_frame).collect()
}

/// A Matroska file of AV1 that ends inside its last block leaves its last
/// frame out. An AV1 pass gives each frame the entry of its place as it
/// takes it, so that frame shifts no other frame's entry. With an RPU file
/// of an entry for each frame kept, the job writes those frames, each with
/// its own entry, and warns of the cut
#[test]
fn an_av1_file_that_ends_inside_its_last_block_keeps_each_frames_entry() {
    let dir = tempfile::tempdir().unwrap();
    let source = DynamicHdrAv1Source::write(&testing::ffmpeg(), dir.path());
    let units = av1_units(&source.matroska);
    let av1c = matroska_av1_codec_private(&source.matroska);
    let film = av1_film(&av1c, &units);
    let mut job = super::tests::job(dir.path(), &film[..film.len() - 3]);
    job.tracks = vec![kept(1, 101)];
    let kept_frames = units.len() - 1;
    let rpu_file = dir.path().join("in.bin");
    std::fs::write(&rpu_file, rpu_file_of(&source.rpus[..kept_frames])).unwrap();

    let conversion = writing_rpus(job.input(), &rpu_file);
    let warnings = run_converting(&job, &converted_at(0, conversion)).unwrap();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    let written: Vec<Vec<u8>> = (written(&job.output).into_iter())
        .map(|packet| packet.frame)
        .collect();
    let own: Vec<Vec<u16>> = (0..kept_frames)
        .map(|place| vec![DynamicHdrAv1Source::level1_average(place)])
        .collect();
    assert_eq!(rpu_averages(&written), own);
}
