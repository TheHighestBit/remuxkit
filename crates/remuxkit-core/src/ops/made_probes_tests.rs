//! The probes of every kind of file that the tests of what writes a job
//! take, made, or recorded and changed

use std::path::PathBuf;

use crate::probe::{
    AviStreamFacts, CodedHeaders, DvProfile, FirstFrame, FragmentedTrack, H264FirstSps, HdrFormat,
    IvfFramesUntimed, MediaInfo, Mp4Answer, Mp4Refusal, OggFacts, Track, TrackCommon, Uncarried,
    Unnumbered,
};
use crate::testing::{
    as_av1_track, audio, fixture, info, matroska_info, mp4_bake_facts, mp4_extraction_facts,
    read_as_mp4, subtitle, video,
};

fn sound(index: u32, codec: &str) -> Track {
    let mut track = audio(index);
    if let Track::Audio(sound) = &mut track {
        sound.common.codec = codec.to_owned();
        sound.common.start_secs = Some(0.0);
        sound.channels = Some(2);
        sound.channel_layout = Some("stereo".to_owned());
        sound.sample_rate = Some(48_000);
        sound.first_frame = Some(FirstFrame {
            samples: 1536,
            rate: 48_000,
            source_bits: None,
        });
        sound.starts_with_a_frame = Some(true);
    }

    track
}

fn picture(index: u32, codec: &str) -> Track {
    let mut track = video(index);
    if let Track::Video(picture) = &mut track {
        picture.common.codec = codec.to_owned();
        picture.common.start_secs = Some(0.0);
        picture.pix_fmt = Some("yuv420p".to_owned());
        picture.bit_depth = Some(8);
    }

    track
}

fn text(index: u32, codec: &str) -> Track {
    let mut track = subtitle(index);
    let common = track.common_mut().unwrap();
    common.codec = codec.to_owned();
    common.start_secs = Some(0.0);

    track
}

/// The probe of a file of `format`, of ffprobe's long name `long_name`,
/// that holds `tracks`
fn file(format: &str, long_name: &str, tracks: Vec<Track>) -> MediaInfo {
    let mut probe = info(tracks);
    probe.container.format = Some(format.to_owned());
    probe.container.format_long_name = Some(long_name.to_owned());
    probe.container.start_secs = Some(0.0);
    probe.container.duration_secs = Some(60.0);

    probe
}

/// `common` without a number, for `why`
fn unnumber(common: &mut TrackCommon, why: u8) {
    common.unnumbered = Some(match why {
        0 => Unnumbered::NoEntry,
        1 => Unnumbered::NoNumber,
        2 => Unnumbered::NumberRepeated { number: 1 },
        _ => Unnumbered::CodecDisagrees {
            codec_id: "A_AC3".to_owned(),
        },
    });
}

/// `film` as an MP4 file the reader reads. The video is served for every
/// feature
fn in_mp4(film: &MediaInfo) -> MediaInfo {
    let mut mp4 = film.clone();
    for common in mp4.tracks.iter_mut().filter_map(Track::common_mut) {
        common.number = Some(u64::from(common.index) + 1);
        common.uid = None;
    }
    read_as_mp4(&mut mp4);
    if let Some(Track::Video(picture)) = mp4.tracks.first_mut() {
        picture.common.mp4 = Some(mp4_bake_facts());
    }
    mp4.attachments.clear();

    mp4
}

fn fragmented(probe: &MediaInfo) -> MediaInfo {
    let mut fragmented = probe.clone();
    fragmented.container.mp4_fragmented = true;
    for track in &mut fragmented.tracks {
        let common = track.common_mut().unwrap();
        let track_id = common.number.take().unwrap() as u32;
        let facts = common.mp4.take().unwrap();
        common.fragmented = Some(FragmentedTrack {
            track_id,
            codec_id: None,
            facts,
        });
    }

    fragmented
}

/// The recorded probes of Matroska films, each assembled as the probe
/// assembles one
fn recorded_films() -> Vec<MediaInfo> {
    let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let mut names: Vec<String> = (std::fs::read_dir(fixtures).unwrap().flatten())
        .filter(|entry| entry.path().join("identify.json").is_file())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect();
    names.sort();

    names.iter().map(|name| fixture(name)).collect()
}

/// Every kind of file, by a short name
pub(super) fn kinds() -> Vec<(String, MediaInfo)> {
    let mut kinds: Vec<(String, MediaInfo)> = Vec::new();
    let mut add = |name: &str, probe: MediaInfo| kinds.push((name.to_owned(), probe));

    // Matroska, numbered
    let films = recorded_films();
    for (n, film) in films.iter().enumerate() {
        add(&format!("mkv-recorded-{n}"), film.clone());
    }
    // the shortest recorded film with Dolby Vision
    let with_rpus =
        |probe: &&MediaInfo| matches!(&probe.tracks[0], Track::Video(v) if v.rpu.is_some());
    let film = (films.iter().filter(with_rpus))
        .min_by_key(|probe| probe.tracks.len())
        .unwrap()
        .clone();
    // its video as AV1 of profile 10
    let mut av1 = film.clone();
    if let Track::Video(picture) = &mut av1.tracks[0] {
        as_av1_track(picture);
        picture.hdr = HdrFormat::DolbyVision(DvProfile::P10 { compat_id: 1 });
        if let Some(record) = &mut picture.dovi {
            record.profile = 10;
        }
    }
    add("mkv-av1-dolby-vision", av1.clone());
    // Matroska with one track unnumbered, each cause
    for why in 0..4u8 {
        let mut probe = film.clone();
        let last = probe.tracks.len() - 1;
        let common = probe.tracks[last].common_mut().unwrap();
        (common.number, common.uid) = (None, None);
        unnumber(common, why);
        add(&format!("mkv-last-unnumbered-{why}"), probe);

        let mut probe = film.clone();
        let common = probe.tracks[0].common_mut().unwrap();
        (common.number, common.uid) = (None, None);
        unnumber(common, why);
        add(&format!("mkv-video-unnumbered-{why}"), probe);

        let mut probe = film.clone();
        let common = probe.tracks[1].common_mut().unwrap();
        (common.number, common.uid) = (None, None);
        unnumber(common, why);
        add(&format!("mkv-sound-unnumbered-{why}"), probe);
    }
    // an unnumbered track that keeps its UID
    let mut probe = film.clone();
    let last = probe.tracks.len() - 1;
    let common = probe.tracks[last].common_mut().unwrap();
    common.number = None;
    unnumber(common, 1);
    add("mkv-last-unnumbered-with-uid", probe);
    // a track without a UID
    let mut probe = film.clone();
    probe.tracks[1].common_mut().unwrap().uid = None;
    add("mkv-sound-without-uid", probe);
    // Matroska whose header does not read to its end, as the probe reads
    // one: no entry, so no number and no UID
    let mut probe = film.clone();
    for common in probe.tracks.iter_mut().filter_map(Track::common_mut) {
        (common.number, common.uid) = (None, None);
        unnumber(common, 0);
    }
    probe.container.matroska_entries_unread = true;
    add("mkv-entries-unread", probe);
    // the same file with the numbers and the UIDs of its entries. The probe
    // makes no such probe, since the numbers come from the entries
    let mut probe = film.clone();
    probe.container.matroska_entries_unread = true;
    add("mkv-entries-unread-numbered", probe);
    let mut probe = av1.clone();
    probe.container.matroska_entries_unread = true;
    add("mkv-av1-entries-unread-numbered", probe);
    // a header that reads to its end, with no entry that reads
    let mut probe = film.clone();
    for common in probe.tracks.iter_mut().filter_map(Track::common_mut) {
        (common.number, common.uid) = (None, None);
        unnumber(common, 0);
    }
    add("mkv-no-entry-reads", probe);
    // the first two tracks have no entry that reads
    let mut probe = film.clone();
    let first_two = probe.tracks.iter_mut().take(2);
    for common in first_two.filter_map(Track::common_mut) {
        (common.number, common.uid) = (None, None);
        unnumber(common, 0);
    }
    add("mkv-first-two-unnumbered", probe);
    // two tracks with one UID, a UID of 0, and no UID at all
    let mut probe = film.clone();
    let first = probe.tracks[0].common().unwrap().uid;
    probe.tracks[1].common_mut().unwrap().uid = first;
    add("mkv-two-share-a-uid", probe);
    let mut probe = film.clone();
    probe.tracks[0].common_mut().unwrap().uid = Some(0);
    add("mkv-uid-of-0", probe);
    for (name, numbered) in [("mkv-no-uids", &film), ("mkv-av1-no-uids", &av1)] {
        let mut probe = numbered.clone();
        for common in probe.tracks.iter_mut().filter_map(Track::common_mut) {
            common.uid = None;
        }
        add(name, probe);
    }
    // a WebM file, one whose sound has no UID, and one whose video has no
    // entry that reads
    let mut webm = matroska_info(vec![picture(0, "vp9"), sound(1, "opus")]);
    webm.tracks[0].common_mut().unwrap().codec_id = Some("V_VP9".to_owned());
    webm.tracks[1].common_mut().unwrap().codec_id = Some("A_OPUS".to_owned());
    add("webm", webm.clone());
    let mut probe = webm.clone();
    probe.tracks[1].common_mut().unwrap().uid = None;
    add("webm-sound-without-uid", probe);
    let mut probe = webm;
    let common = probe.tracks[0].common_mut().unwrap();
    (common.number, common.uid) = (None, None);
    unnumber(common, 0);
    add("webm-video-unnumbered", probe);
    // a plain made Matroska film
    let mut plain = matroska_info(vec![
        picture(0, "h264"),
        sound(1, "ac3"),
        sound(2, "aac"),
        text(3, "subrip"),
    ]);
    plain.container.start_secs = Some(0.0);
    add("mkv-plain", plain);

    add("mkv-bake-film", super::bake_tests::film());
    add("mp4-bake-film", super::mp4_bake_tests::film_in_mp4(0, 0));

    // MP4
    let mp4 = in_mp4(&film);
    add("mp4", mp4.clone());
    add("mp4-recorded", in_mp4(&films[0]));
    let last = mp4.tracks.len() - 1;
    let mut probe = mp4.clone();
    probe.tracks[last].common_mut().unwrap().mp4 = Some(mp4_extraction_facts(Mp4Answer::Refused(
        Mp4Refusal::NoTrack,
    )));
    add("mp4-last-extraction-refused", probe);
    let mut probe = mp4.clone();
    probe.tracks[last].common_mut().unwrap().mp4 = None;
    add("mp4-last-no-facts", probe);
    let mut probe = mp4.clone();
    probe.tracks[1].common_mut().unwrap().mp4 = None;
    add("mp4-sound-no-facts", probe);
    let mut probe = mp4.clone();
    let facts = probe.tracks[1].common_mut().unwrap().mp4.as_mut().unwrap();
    (facts.start_nanos, facts.first_block_nanos, facts.end_nanos) = (None, None, None);
    add("mp4-sound-no-samples", probe);
    let mut probe = mp4.clone();
    let facts = probe.tracks[last]
        .common_mut()
        .unwrap()
        .mp4
        .as_mut()
        .unwrap();
    facts.uncarried = Some(Uncarried::WebVtt);
    facts.extraction = Mp4Answer::Refused(Mp4Refusal::NoTrack);
    add("mp4-last-uncarried", probe);
    let mut probe = mp4.clone();
    probe.container.mp4_reader_failure = Some("the file has no moov box".to_owned());
    for common in probe.tracks.iter_mut().filter_map(Track::common_mut) {
        common.mp4 = None;
        common.number = None;
    }
    add("mp4-reader-fails", probe);
    add("mp4-fragmented", fragmented(&mp4));

    // one-track readers
    add("adts", file("aac", "raw ADTS AAC", vec![sound(0, "aac")]));
    for (name, sps) in [
        ("h264", Some((0, true))),
        ("h264-poc2", Some((2, true))),
        ("h264-poc1", Some((1, true))),
        ("h264-fields", Some((0, false))),
        ("h264-no-sps", None),
    ] {
        let mut probe = file("h264", "raw H.264 video", vec![picture(0, "h264")]);
        probe.container.h264_first_sps = sps.map(|(order, frames)| H264FirstSps {
            pic_order_cnt_type: order,
            frames_alone: frames,
        });
        add(name, probe);
    }
    for profile in [None, Some(5), Some(7), Some(8), Some(4)] {
        let mut bare = film.tracks[0].clone();
        let common = bare.common_mut().unwrap();
        (common.number, common.uid, common.codec_id) = (None, None, None);
        if let Track::Video(picture) = &mut bare {
            (picture.dovi, picture.header) = (None, None);
            match profile {
                Some(profile) => picture.rpu.as_mut().unwrap().profile = profile,
                None => picture.rpu = None,
            }
        }
        let name = match profile {
            Some(profile) => format!("hevc-p{profile}"),
            None => "hevc".to_owned(),
        };
        add(&name, file("hevc", "raw HEVC video", vec![bare]));
    }
    let mut bare_av1 = av1.tracks[0].clone();
    let common = bare_av1.common_mut().unwrap();
    (common.number, common.uid, common.codec_id) = (None, None, None);
    if let Track::Video(picture) = &mut bare_av1 {
        (picture.dovi, picture.header) = (None, None);
    }
    let ivf = file("ivf", "On2 IVF", vec![bare_av1]);
    add("ivf-no-sequence-header", ivf.clone());
    let mut ivf = ivf;
    if let Track::Video(picture) = &mut ivf.tracks[0] {
        picture.coded = Some(CodedHeaders::default());
    }
    add("ivf", ivf.clone());
    let mut probe = ivf.clone();
    probe.container.ivf_frames_untimed = Some(IvfFramesUntimed::NoFrameRate);
    add("ivf-untimed", probe);
    let mut probe = ivf.clone();
    probe.container.ivf_frame_out_of_order = Some(3);
    add("ivf-out-of-order", probe);
    let mut probe = file("ivf", "On2 IVF", vec![picture(0, "vp9")]);
    add("ivf-vp9", probe.clone());
    probe.container.ivf_size_unstated = true;
    add("ivf-vp9-size-unstated", probe);
    add("ivf-h264", file("ivf", "On2 IVF", vec![picture(0, "h264")]));
    let mut probe = ivf.clone();
    probe.container.format = Some("obu".to_owned());
    probe.container.format_long_name = Some("AV1 low overhead OBU".to_owned());
    add("obu", probe);

    // the kinds ffmpeg's pipe carries, one track each
    for (format, codec, kind) in [
        ("sup", "hdmv_pgs_subtitle", 's'),
        ("ac3", "ac3", 'a'),
        ("eac3", "eac3", 'a'),
        ("dts", "dts", 'a'),
        ("truehd", "truehd", 'a'),
        ("mlp", "mlp", 'a'),
        ("flac", "flac", 'a'),
        ("mp3", "mp3", 'a'),
        ("tta", "tta", 'a'),
        ("caf", "alac", 'a'),
        ("wv", "wavpack", 'a'),
        ("wav", "pcm_s16le", 'a'),
        ("srt", "subrip", 's'),
        ("ass", "ass", 's'),
        ("vobsub", "dvd_subtitle", 's'),
        ("mpegvideo", "mpeg2video", 'v'),
        // a codec the kind does not carry
        ("wav", "pcm_mulaw", 'a'),
        ("caf", "pcm_s16be", 'a'),
        ("mp3", "cook", 'a'),
    ] {
        let track = match kind {
            's' => text(0, codec),
            'a' => sound(0, codec),
            _ => picture(0, codec),
        };
        let mut probe = file(format, format, vec![track]);
        probe.container.mpeg_video_starts_at_an_i_picture = format == "mpegvideo";
        add(&format!("{format}-{codec}"), probe);
    }
    let mut probe = file(
        "mpegvideo",
        "raw MPEG video",
        vec![picture(0, "mpeg2video")],
    );
    probe.container.mpeg_video_starts_at_an_i_picture = false;
    add("mpegvideo-not-at-i", probe);
    let whole = OggFacts {
        streams: 1,
        missing_page: false,
        chapter_comments: false,
        opus_rate_unspecified: false,
        packets: 100,
    };
    let mut ogg = file("ogg", "Ogg", vec![sound(0, "opus")]);
    ogg.container.ogg = Some(whole);
    add("ogg", ogg.clone());
    let mut probe = ogg.clone();
    probe.container.start_secs = Some(0.5);
    add("ogg-late", probe);
    let mut probe = ogg.clone();
    probe.container.ogg = None;
    add("ogg-unread", probe);
    let mut probe = ogg.clone();
    probe.container.attached_pictures = true;
    add("ogg-cover", probe);
    let mut probe = ogg.clone();
    probe.tracks.push(sound(1, "vorbis"));
    add("ogg-two", probe);

    // transport streams
    let ts = |tracks: Vec<Track>| file("mpegts", "MPEG-TS (MPEG-2 Transport Stream)", tracks);
    let film_ts = ts(vec![
        picture(0, "h264"),
        sound(1, "ac3"),
        sound(2, "eac3"),
        text(3, "hdmv_pgs_subtitle"),
    ]);
    add("ts", film_ts.clone());
    add("ts-sound", ts(vec![sound(0, "ac3")]));
    add("ts-adts", ts(vec![picture(0, "h264"), sound(1, "aac")]));
    add(
        "ts-latm",
        ts(vec![
            picture(0, "h264"),
            sound(1, "ac3"),
            sound(2, "aac_latm"),
        ]),
    );
    add(
        "ts-uncarried-first",
        ts(vec![picture(0, "cavs"), sound(1, "ac3")]),
    );
    let mut probe = film_ts.clone();
    probe.container.start_secs = Some(-0.5);
    add("ts-before-0", probe);
    let mut probe = film_ts.clone();
    probe.tracks[1].common_mut().unwrap().start_secs = Some(-0.12);
    add("ts-track-before-0", probe);
    let mut probe = film_ts.clone();
    if let Track::Audio(sound) = &mut probe.tracks[1] {
        sound.sample_rate = Some(0);
    }
    add("ts-rate-0", probe);
    let mut probe = film_ts.clone();
    if let Track::Video(picture) = &mut probe.tracks[0] {
        (picture.width, picture.height) = (0, 0);
    }
    add("ts-size-0", probe);
    let mut probe = film_ts.clone();
    if let Track::Audio(sound) = &mut probe.tracks[1] {
        sound.starts_with_a_frame = Some(false);
        sound.first_frame = None;
    }
    add("ts-sound-uncounted", probe);
    // a UHD Blu-ray's two layers
    let mut base = film.tracks[0].clone();
    let common = base.common_mut().unwrap();
    (common.number, common.uid, common.codec_id) = (None, None, None);
    common.start_secs = Some(0.0);
    let mut layer = base.clone();
    layer.common_mut().unwrap().index = 1;
    add(
        "ts-two-layers",
        ts(vec![base.clone(), layer, sound(2, "truehd")]),
    );
    add("ts-dolby-vision", ts(vec![base, sound(1, "truehd")]));

    // program streams
    let ps = |tracks: Vec<Track>| file("mpeg", "MPEG-PS (MPEG-2 Program Stream)", tracks);
    add("ps", ps(vec![picture(0, "mpeg2video"), sound(1, "ac3")]));
    add(
        "ps-dvd",
        ps(vec![
            picture(0, "mpeg2video"),
            sound(1, "ac3"),
            sound(2, "pcm_dvd"),
            text(3, "dvd_subtitle"),
        ]),
    );
    add("ps-sound", ps(vec![sound(0, "mp2")]));

    // AVI and FLV
    let stream = |picture: bool| AviStreamFacts {
        picture,
        frame_rate: true,
        format_bytes: 40,
        h264: None,
    };
    let mut avi = file(
        "avi",
        "AVI (Audio Video Interleaved)",
        vec![picture(0, "mpeg4"), sound(1, "mp3")],
    );
    avi.container.avi_streams = Some(vec![stream(true), stream(false)]);
    add("avi", avi.clone());
    let mut probe = avi.clone();
    probe.container.avi_streams = None;
    add("avi-headers-unread", probe);
    let mut probe = avi.clone();
    probe.tracks[0].common_mut().unwrap().codec = "mjpeg".to_owned();
    add("avi-mjpeg", probe);
    add(
        "flv",
        file(
            "flv",
            "FLV (Flash Video)",
            vec![picture(0, "h264"), sound(1, "aac")],
        ),
    );

    // no reader
    add(
        "rm",
        file(
            "rm",
            "RealMedia",
            vec![picture(0, "rv40"), sound(1, "cook")],
        ),
    );
    add(
        "webvtt",
        file("webvtt", "WebVTT subtitle", vec![text(0, "webvtt")]),
    );
    add("vc1", file("vc1", "raw VC-1", vec![picture(0, "vc1")]));
    add(
        "w64",
        file("w64", "Sony Wave64", vec![sound(0, "pcm_s16le")]),
    );
    let mut probe = file("x", "x", vec![sound(0, "pcm_s16le")]);
    probe.container.format = None;
    add("no-format", probe);

    kinds
}
