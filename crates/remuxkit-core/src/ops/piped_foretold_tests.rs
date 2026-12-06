//! Files whose read through ffmpeg's pipe would fail during a job, which
//! the probe foretells from the file's first bytes or from ffprobe's
//! values. The muxer takes none of them, and each is refused by what it
//! is: an AVI's picture that the read does not take, a sound whose sample
//! rate ffprobe gives as 0, and a FLAC file whose STREAMINFO states a rate
//! of 0

use std::path::Path;

use super::mux::{muxes, not_for_the_muxer};
use super::{
    AviPictureRefusal, FileRefusal, NotForTheMuxer, PipedFileRefusal, PipedTrackRefusal,
    TrackRefusal,
};
use crate::dovi::NalBuf;
use crate::probe::{AviH264Start, AviStreamFacts, MediaInfo, Track};
use crate::spec::{RemuxSpec, TrackRef};
use crate::testing::{
    AviChunk, AviStream, DVD_AC3, H264_I_SLICE, H264OrderCount, H264Slice, H264Sps,
    PS_PRIVATE_STREAM_1, PsStream, TS_AC3, TS_PRIVATE_STREAM_1, TS_TICKS_PER_SECOND, TsStream,
    TsUnit, annex_b, audio, avi, bitmap_info_header, ffmpeg_to_file, h264_pps, info, mpeg_ps,
    mpeg_ts, probed, video,
};

/// The spec of a job that keeps `tracks` of `film`, by their places
fn keeping(film: &MediaInfo, tracks: &[usize]) -> RemuxSpec {
    let mut spec = RemuxSpec::keeping_all(film, "in", "out.mkv");
    let all = std::mem::take(&mut spec.tracks);
    spec.tracks = tracks.iter().map(|place| all[*place].clone()).collect();

    spec
}

/// Whether the muxer writes the output that keeps `tracks` of `film`
fn taken(film: &MediaInfo, tracks: &[usize]) -> bool {
    muxes(&keeping(film, tracks), std::slice::from_ref(film))
}

/// What keeps the job that keeps `tracks` of `film` from the muxer
fn refused(film: &MediaInfo, tracks: &[usize]) -> Option<NotForTheMuxer> {
    not_for_the_muxer(&keeping(film, tracks), std::slice::from_ref(film))
}

/// The refusal of track `place` of the input for `refusal`, a track of a
/// file that ffmpeg's pipe carries
fn track_refused(place: u64, refusal: PipedTrackRefusal) -> Option<NotForTheMuxer> {
    Some(NotForTheMuxer::Track {
        track: TrackRef::input(place),
        refusal: TrackRefusal::Piped(refusal),
    })
}

/// The refusal of a picture of an AVI file, track 0 of the input
fn avi_picture_refused(refusal: AviPictureRefusal) -> Option<NotForTheMuxer> {
    track_refused(0, PipedTrackRefusal::AviPicture(refusal))
}

/// A file of `format`, ffprobe's name of its kind, of a picture of
/// `picture` and a sound of `sound` at 48 kHz
fn film(format: &str, picture: &str, sound: &str) -> MediaInfo {
    let mut film = info(vec![video(0), audio(1)]);
    film.container.format = Some(format.to_owned());
    for (track, codec) in film.tracks.iter_mut().zip([picture, sound]) {
        track.common_mut().unwrap().codec = codec.to_owned();
    }
    if let Track::Audio(sound) = &mut film.tracks[1] {
        sound.sample_rate = Some(48_000);
    }

    film
}

/// What the probe reads of an AVI's picture that the read takes: a picture
/// at a frame rate, whose format is a BITMAPINFOHEADER, and whose H.264
/// starts with an SPS of type 0 and a frame
fn read_picture(h264: bool) -> AviStreamFacts {
    AviStreamFacts {
        picture: true,
        frame_rate: true,
        format_bytes: 40,
        h264: h264.then_some(AviH264Start {
            pic_order_cnt_type: Some(0),
            first_picture_a_field: false,
        }),
    }
}

/// What the probe reads of an AVI's sound
fn read_sound() -> AviStreamFacts {
    AviStreamFacts {
        picture: false,
        frame_rate: true,
        format_bytes: 18,
        h264: None,
    }
}

/// An AVI file of a picture of `picture` and of AC-3, whose header list
/// the probe read as `streams`. `None` is a header list that does not read
fn avi_film(picture: &str, streams: Option<Vec<AviStreamFacts>>) -> MediaInfo {
    let mut film = film("avi", picture, "ac3");
    film.container.avi_streams = streams;

    film
}

/// The read takes an AVI's picture where the header list reads and states
/// the stream as a picture, with a frame rate. MPEG-4 part 2 and DivX 3
/// need a stream format of a BITMAPINFOHEADER at the least, of which the
/// entry of Video for Windows is made. Each such picture is refused by
/// what the header lacks, and the AVI's sound alone goes to the muxer
#[test]
fn an_avis_picture_that_the_header_does_not_state_whole_is_refused() {
    let short = AviStreamFacts {
        format_bytes: 39,
        ..read_picture(false)
    };
    let no_picture = AviStreamFacts {
        picture: false,
        ..read_picture(false)
    };
    let no_rate = AviStreamFacts {
        frame_rate: false,
        ..read_picture(false)
    };
    let cases = [
        (AviPictureRefusal::HeaderListUnread, None),
        (AviPictureRefusal::NoStream, Some(vec![])),
        (
            AviPictureRefusal::NotAPicture,
            Some(vec![no_picture, read_sound()]),
        ),
        (
            AviPictureRefusal::NoFrameRate,
            Some(vec![no_rate, read_sound()]),
        ),
        (
            AviPictureRefusal::FormatShort { bytes: 39 },
            Some(vec![short.clone(), read_sound()]),
        ),
    ];
    for picture in ["mpeg4", "msmpeg4v3"] {
        for (refusal, streams) in cases.clone() {
            let film = avi_film(picture, streams);
            let case = format!("{picture}: {refusal:?}");
            assert_eq!(
                refused(&film, &[0, 1]),
                avi_picture_refused(refusal),
                "{case}"
            );
            assert!(taken(&film, &[1]), "{case}");
        }

        let whole = avi_film(picture, Some(vec![read_picture(false), read_sound()]));
        assert!(taken(&whole, &[0, 1]), "{picture}");
    }

    // the read of H.264 makes its entry of ffmpeg's, not of the format
    let h264_short = AviStreamFacts {
        h264: read_picture(true).h264,
        ..short
    };
    assert!(taken(
        &avi_film("h264", Some(vec![h264_short, read_sound()])),
        &[0, 1]
    ));
}

/// remuxkit's framer reads no SPS of picture order count type 1, and no
/// picture coded as a field. An AVI's H.264 whose first SPS is of type 1,
/// or whose first picture is a field, is refused. An SPS that allows
/// fields, of a first picture that is a frame, is not. Nor is a stream
/// whose start the probe did not come to
#[test]
fn an_avis_h264_of_order_count_type_1_or_a_first_field_is_refused() {
    let of_start = |pic_order_cnt_type, first_picture_a_field| {
        let h264 = AviH264Start {
            pic_order_cnt_type,
            first_picture_a_field,
        };
        let picture = AviStreamFacts {
            h264: Some(h264),
            ..read_picture(true)
        };
        avi_film("h264", Some(vec![picture, read_sound()]))
    };

    let type_1 = avi_picture_refused(AviPictureRefusal::H264PictureOrderType1);
    let a_field = avi_picture_refused(AviPictureRefusal::H264FirstPictureAField);
    assert_eq!(refused(&of_start(Some(1), false), &[0, 1]), type_1);
    assert_eq!(refused(&of_start(Some(0), true), &[0, 1]), a_field);
    assert_eq!(refused(&of_start(Some(2), true), &[0, 1]), a_field);
    assert!(taken(&of_start(Some(1), false), &[1]));
    for pic_order_cnt_type in [Some(0), Some(2), None] {
        let film = of_start(pic_order_cnt_type, false);
        assert!(taken(&film, &[0, 1]), "{pic_order_cnt_type:?}");
    }
}

/// ffmpeg's Matroska muxer refuses a sound track whose sample rate it does
/// not know, before the first packet: "sample rate not set" [measured,
/// ffmpeg n8.1]. ffprobe gives such a track a rate of 0. It is refused, in
/// a program stream and in a transport stream. A job that drops it goes to
/// the muxer
#[test]
fn a_sound_whose_rate_ffprobe_gives_as_0_is_refused() {
    for format in ["mpeg", "mpegts"] {
        let picture = match format {
            "mpeg" => "mpeg2video",
            _ => "h264",
        };
        let mut film = film(format, picture, "ac3");
        assert!(taken(&film, &[0, 1]), "{format}");
        if let Track::Audio(sound) = &mut film.tracks[1] {
            sound.sample_rate = Some(0);
        }

        let unknown = track_refused(1, PipedTrackRefusal::SampleRateUnknown);
        assert_eq!(refused(&film, &[0, 1]), unknown, "{format}");
        assert!(taken(&film, &[0]), "{format}");
    }
}

/// ffmpeg's Matroska muxer refuses a picture track whose size it does not
/// know, before the first packet: "dimensions not set" [measured, ffmpeg
/// n8.1]. ffprobe gives such a track a width and a height of 0. It is
/// refused. A job that drops it goes to the muxer
#[test]
fn a_picture_whose_size_ffprobe_gives_as_0_is_refused() {
    for (width, height) in [(0, 0), (0, 480), (720, 0)] {
        let mut film = film("mpegts", "mpeg2video", "ac3");
        if let Track::Video(picture) = &mut film.tracks[0] {
            (picture.width, picture.height) = (width, height);
        }

        let unknown = track_refused(0, PipedTrackRefusal::PictureSizeUnknown);
        assert_eq!(refused(&film, &[0, 1]), unknown, "{width}x{height}");
        assert!(taken(&film, &[1]), "{width}x{height}");
    }
}

/// ffmpeg times the frames of a FLAC file whose STREAMINFO states a rate
/// of 0 in ticks of 90 kHz [measured]. Such a file is refused
#[test]
fn a_flac_file_whose_streaminfo_states_a_rate_of_0_is_refused() {
    let mut flac = info(vec![audio(0)]);
    flac.container.format = Some("flac".to_owned());
    flac.tracks[0].common_mut().unwrap().codec = "flac".to_owned();
    assert!(taken(&flac, &[0]));

    flac.container.flac_rate_unstated = true;

    let unstated = FileRefusal::Piped(PipedFileRefusal::FlacRateUnstated);
    assert!(matches!(
        refused(&flac, &[0]),
        Some(NotForTheMuxer::File { refusal, .. }) if refusal == unstated
    ));
}

/// An IDR picture of one slice, with its SPS of `sps` and a PPS, as the
/// units of one chunk
fn idr_chunk(sps: &H264Sps, slice: H264Slice) -> Vec<u8> {
    let units: [NalBuf; 3] = [sps.nal(), h264_pps(0, 0, false), slice.nal(sps, false)];
    let units: Vec<&[u8]> = units.iter().map(Vec::as_slice).collect();

    annex_b(&units)
}

/// An AVI file in `dir` of H.264 at 25 frames a second under the code
/// `H264`, of 25 chunks of `chunk`
fn h264_avi(dir: &Path, name: &str, chunk: &[u8]) -> MediaInfo {
    let stream = AviStream {
        kind: *b"vids",
        handler: *b"H264",
        scale: 1,
        rate: 25,
        start: 0,
        sample_size: 0,
        format: bitmap_info_header(64, 48, *b"H264", &[]),
        chunks: vec![
            AviChunk {
                bytes: chunk.to_vec(),
                keyframe: true,
            };
            25
        ],
    };
    let path = dir.join(name);
    std::fs::write(&path, avi(&[stream], true)).unwrap();

    probed(&path)
}

/// The probe reads an AVI's H.264 up to its first picture. A first SPS of
/// type 1 and a first picture coded as a field keep the job from the
/// muxer, which refuses it. A stream of frames whose SPS is of type 0 goes
/// to it
#[test]
fn the_probe_reads_an_avis_h264_up_to_its_first_picture() {
    let dir = tempfile::tempdir().unwrap();
    let idr = H264Slice {
        idr: Some(0),
        slice_type: H264_I_SLICE,
        ..H264Slice::default()
    };
    let of_type_1 = H264Sps {
        order_count: H264OrderCount::One,
        ..H264Sps::default()
    };
    let allowing_fields = H264Sps {
        frames_alone: false,
        ..H264Sps::default()
    };
    let field = H264Slice {
        field: Some(false),
        ..idr
    };
    let cases = [
        ("type-1.avi", idr_chunk(&of_type_1, idr), Some(1), false),
        (
            "field.avi",
            idr_chunk(&allowing_fields, field),
            Some(0),
            true,
        ),
        (
            "frames.avi",
            idr_chunk(&allowing_fields, idr),
            Some(0),
            false,
        ),
    ];

    for (name, chunk, pic_order_cnt_type, first_picture_a_field) in cases {
        let film = h264_avi(dir.path(), name, &chunk);

        let streams = film.container.avi_streams.clone().unwrap();
        let start = AviH264Start {
            pic_order_cnt_type,
            first_picture_a_field,
        };
        assert_eq!(streams[0].h264, Some(start), "{name}");
        let taken_whole = pic_order_cnt_type == Some(0) && !first_picture_a_field;
        assert_eq!(taken(&film, &[0]), taken_whole, "{name}");
    }
}

/// The probe reads the rate a FLAC file's STREAMINFO states. ffprobe gives
/// the file the rate of its frames' headers. The STREAMINFO's rate takes the
/// 20 bits after its block and frame sizes, behind the marker and the
/// block's header (the FLAC format, STREAMINFO)
#[test]
fn the_probe_reads_a_flac_files_stated_rate() {
    let dir = tempfile::tempdir().unwrap();
    let tone = "sine=frequency=440:sample_rate=44100:duration=1";
    let path = ffmpeg_to_file(
        dir.path(),
        "tone.flac",
        &["-f", "lavfi", "-i", tone, "-c:a", "flac"],
    );
    let stated = probed(&path);
    assert!(!stated.container.flac_rate_unstated);
    assert!(taken(&stated, &[0]));

    let mut file = std::fs::read(&path).unwrap();
    file[18] = 0;
    file[19] = 0;
    file[20] &= 0x0F;
    std::fs::write(&path, file).unwrap();
    let unstated = probed(&path);

    assert!(unstated.container.flac_rate_unstated);
    assert!(!taken(&unstated, &[0]));
}

/// The frames of 2 s of AC-3 of one channel at 48 kHz and 64 kb/s, 256
/// bytes each, as the bundle's encoder writes them
fn ac3_frames(dir: &Path) -> Vec<Vec<u8>> {
    let tone = "sine=frequency=440:sample_rate=48000:duration=2";
    let args = [
        "-f", "lavfi", "-i", tone, "-ac", "1", "-c:a", "ac3", "-b:a", "64k", "-f", "ac3",
    ];
    let bytes = std::fs::read(ffmpeg_to_file(dir, "tone.ac3", &args)).unwrap();
    let frames: Vec<Vec<u8>> = bytes.chunks(256).map(<[u8]>::to_vec).collect();
    // each frame starts with the syncword (ATSC A/52, 5.4.1.1)
    assert!(frames.iter().all(|frame| frame.starts_with(&[0x0B, 0x77])));

    frames
}

/// `frames` of AC-3 from `start` ticks of 90 kHz on, one frame of 1536
/// samples at 48 kHz after another, in as many rounds as `rounds`
fn ac3_units(frames: &[Vec<u8>], start: u64, rounds: usize) -> Vec<TsUnit> {
    let all = frames.iter().cycle().take(frames.len() * rounds);
    let timed = all
        .enumerate()
        .map(|(n, frame)| TsUnit::at(start + n as u64 * 2880, frame.clone()));

    timed.collect()
}

/// A program stream of 10 s of AC-3, and of 2 s of AC-3 that starts 8 s
/// into it, as a DVD's first and second tracks. ffprobe finds the second
/// track at the file's end, past the 5 s it reads to find the tracks, and
/// gives it a rate of 0 [measured, ffmpeg n8.1]. So does a transport
/// stream whose program table names a track that has no packet
#[test]
fn the_probe_gives_a_rate_of_0_to_a_late_sound_and_to_a_sound_of_no_packet() {
    let dir = tempfile::tempdir().unwrap();
    let frames = ac3_frames(dir.path());
    let first = PsStream {
        stream_id: PS_PRIVATE_STREAM_1,
        sub_stream: Some(DVD_AC3),
        units: ac3_units(&frames, TS_TICKS_PER_SECOND, 5),
    };
    let late = PsStream {
        stream_id: PS_PRIVATE_STREAM_1,
        sub_stream: Some(DVD_AC3 + 1),
        units: ac3_units(&frames, 9 * TS_TICKS_PER_SECOND, 1),
    };
    let path = dir.path().join("late.vob");
    std::fs::write(&path, mpeg_ps(&[first, late])).unwrap();
    let program_stream = probed(&path);

    let sounding = TsStream {
        pid: 0x1100,
        stream_type: TS_AC3,
        stream_id: TS_PRIVATE_STREAM_1,
        language: None,
        units: ac3_units(&frames, TS_TICKS_PER_SECOND, 1),
    };
    let silent = TsStream {
        pid: 0x1101,
        stream_type: TS_AC3,
        stream_id: TS_PRIVATE_STREAM_1,
        language: None,
        units: Vec::new(),
    };
    let path = dir.path().join("silent.ts");
    std::fs::write(&path, mpeg_ts(&[sounding, silent])).unwrap();
    let transport_stream = probed(&path);

    for film in [program_stream, transport_stream] {
        let rates: Vec<Option<u32>> = (film.tracks.iter())
            .map(|track| match track {
                Track::Audio(sound) => sound.sample_rate,
                _ => None,
            })
            .collect();
        assert_eq!(rates, [Some(48_000), Some(0)]);
        assert!(!taken(&film, &[0, 1]));
        assert!(taken(&film, &[0]));
    }
}
