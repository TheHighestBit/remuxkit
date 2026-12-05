use std::io::Cursor;

use muxkit::SourceTrack;
use muxkit::{ebml, id, write_feed_frame, write_feed_start};

use super::clock::{Move, Packing, TrackClock};
use super::entry::{AudioFacts, Colour, EntryError, EntryRefusal, MatroskaEntry, MediaFacts};
use super::file_order::{FileOrderReader, TrackBlocks};
use super::movie::Movie;
use super::payload::PayloadChange;
use super::{FourCc, Mp4Error};
use crate::probe::{DoviInfo, ProjectionPose};
use crate::testing::{
    self, Mp4File, Mp4Sample, Mp4Track, alac_box, colr, dfla, dolby_vision_box, dops, enda, esds,
    ffmpeg_to_file, hevc_source, hvcc, lpcm_entry, mp4_box, mp4_full_box, pcm_sound_entry, pcmc,
    run_tool, sample_entry, sound_entry, timed_text_entry, visual_entry, wave,
};

/// The BlockAddIDType of a mapping of the box `kind`
fn id_type(kind: &[u8; 4]) -> u64 {
    u32::from_be_bytes(*kind).into()
}

/// The entry of the only track of a file of `track`
fn entry_of(track: Mp4Track) -> Result<MatroskaEntry, EntryError> {
    let bytes = Mp4File::new(vec![track]).bytes();
    let movie = Movie::read(&mut Cursor::new(&bytes)).unwrap();

    MatroskaEntry::read(&movie, &movie.tracks[0], &mut Cursor::new(&bytes))
}

fn refusal_of(track: Mp4Track) -> EntryRefusal {
    match entry_of(track) {
        Err(EntryError::Refused(refusal)) => refusal,
        other => panic!("{other:?}"),
    }
}

/// A track of `handler` and `entry`, with samples of `first` and of a few
/// bytes after it, each lasting `duration`
fn track(handler: &[u8; 4], entry: Vec<u8>, first: &[u8], duration: u32) -> Mp4Track {
    let samples = vec![
        Mp4Sample::new(first, duration),
        Mp4Sample::new(&[7; 4], duration),
    ];

    Mp4Track::new(1, handler, entry, 48000, samples)
}

fn video(entry: Vec<u8>) -> Mp4Track {
    track(b"vide", entry, &[1; 4], 1001)
}

fn audio(entry: Vec<u8>, first: &[u8]) -> Mp4Track {
    track(b"soun", entry, first, 1024)
}

/// A stereo sound entry of 16 bits at 48 kHz
fn stereo(fourcc: &[u8; 4], boxes: &[Vec<u8>]) -> Vec<u8> {
    sound_entry(fourcc, 0, 2, 16, 48000, boxes)
}

/// The start of an AC-3 syncframe of `acmod`, with the LFE when `lfe`
fn ac3_frame(acmod: u8, lfe: bool) -> Vec<u8> {
    // 48 kHz at 64 kbit/s, bsid 8. acmod 7 is followed by cmixlev and
    // surmixlev, two bits each
    let channels = acmod << 5 | u8::from(lfe);
    vec![0x0B, 0x77, 0, 0, 0x08, 0x40, channels, 0, 0, 0, 0, 0]
}

/// The start of an E-AC-3 syncframe of an independent substream of
/// `acmod`, with the LFE when `lfe`
fn eac3_frame(acmod: u8, lfe: bool) -> Vec<u8> {
    // 8 words, 48 kHz and six blocks, then bsid 16
    let channels = 0x30 | acmod << 1 | u8::from(lfe);
    vec![
        0x0B, 0x77, 0x00, 0x07, channels, 0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    ]
}

#[test]
fn each_video_entry_gives_its_codec_id_and_configuration() {
    let config = [9u8, 8, 7];
    for (fourcc, config_box, codec_id) in [
        (b"hvc1", b"hvcC", "V_MPEGH/ISO/HEVC"),
        (b"hev1", b"hvcC", "V_MPEGH/ISO/HEVC"),
        (b"dvh1", b"hvcC", "V_MPEGH/ISO/HEVC"),
        (b"dvhe", b"hvcC", "V_MPEGH/ISO/HEVC"),
        (b"avc1", b"avcC", "V_MPEG4/ISO/AVC"),
        (b"avc3", b"avcC", "V_MPEG4/ISO/AVC"),
        (b"dva1", b"avcC", "V_MPEG4/ISO/AVC"),
        (b"dvav", b"avcC", "V_MPEG4/ISO/AVC"),
        (b"av01", b"av1C", "V_AV1"),
        (b"dav1", b"av1C", "V_AV1"),
    ] {
        let entry = entry_of(video(visual_entry(
            fourcc,
            64,
            48,
            &[mp4_box(config_box, &config)],
        )));
        let entry = entry.unwrap();
        assert_eq!(entry.codec_id, codec_id, "{fourcc:?}");
        assert_eq!(
            entry.codec_private.as_deref(),
            Some(&config[..]),
            "{fourcc:?}"
        );
        assert_eq!(entry.payload, PayloadChange::Same);
        assert_eq!(entry.packing, Packing::Samples);

        let missing = refusal_of(video(visual_entry(fourcc, 64, 48, &[])));
        let expected = EntryRefusal::MissingBox {
            entry: FourCc(*fourcc),
            config: FourCc(*config_box),
        };
        assert_eq!(missing, expected);
    }

    let vp9 = entry_of(video(visual_entry(
        b"vp09",
        64,
        48,
        &[mp4_box(b"vpcC", &[1])],
    )));
    assert_eq!(vp9.unwrap().codec_private, None);
    let header = [0, 0, 1, 0xB3, 4, 3];
    let mpeg2 = entry_of(video(visual_entry(
        b"mp4v",
        64,
        48,
        &[esds(0x61, Some(&header))],
    )));
    let mpeg2 = mpeg2.unwrap();
    assert_eq!(
        (mpeg2.codec_id, mpeg2.codec_private),
        ("V_MPEG2", Some(header.to_vec()))
    );
    assert_eq!(
        entry_of(video(visual_entry(b"m2v1", 64, 48, &[])))
            .unwrap()
            .codec_id,
        "V_MPEG2"
    );
    let part_2 = refusal_of(video(visual_entry(b"mp4v", 64, 48, &[esds(0x20, None)])));
    assert_eq!(part_2, EntryRefusal::NoSpecificInfo);
    // AVC's object type, which the table does not read
    let avc = refusal_of(video(visual_entry(b"mp4v", 64, 48, &[esds(0x21, None)])));
    let expected = EntryRefusal::UnknownObjectType {
        entry: FourCc(*b"mp4v"),
        object_type: 0x21,
    };
    assert_eq!(avc, expected);
}

/// A visual entry of a name the table has no row for is written as
/// mkvmerge writes it: `V_QUICKTIME`, its whole description the
/// CodecPrivate. A sound entry of such a name is refused by it
#[test]
fn a_video_entry_of_no_row_is_a_quicktime_description_and_a_sound_one_is_refused() {
    let made_up = visual_entry(b"zqx7", 64, 48, &[mp4_box(b"zcfg", &[1, 2, 3])]);
    let entry = entry_of(video(made_up.clone())).unwrap();
    assert_eq!(entry.codec_id, "V_QUICKTIME");
    assert_eq!(entry.codec_private, Some(made_up));
    let MediaFacts::Video(facts) = entry.media else {
        panic!("video");
    };
    assert_eq!((facts.width, facts.height), (64, 48));

    let sound = refusal_of(audio(stereo(b"zqx7", &[]), &[0; 4]));
    assert_eq!(sound, EntryRefusal::UnknownEntry(FourCc(*b"zqx7")));
}

/// A visual entry of no row whose clean aperture crops its picture is
/// written with its whole picture, as mkvmerge writes it. So is one whose
/// clean aperture is the whole picture
#[test]
fn a_video_entry_of_no_row_that_crops_its_picture_is_written_with_its_whole_picture() {
    // the width over 1, the height over 1, and offsets of 0 over 1
    let clap = |width: u32, height: u32| {
        let fields = [width, 1, height, 1, 0, 1, 0, 1].map(u32::to_be_bytes);
        mp4_box(b"clap", fields.as_flattened())
    };
    for clean_width in [60, 64] {
        let description = visual_entry(b"zqx7", 64, 48, &[clap(clean_width, 48)]);
        let entry = entry_of(video(description.clone())).unwrap();
        assert_eq!(entry.codec_id, "V_QUICKTIME", "{clean_width}");
        assert_eq!(entry.codec_private, Some(description), "{clean_width}");
        let MediaFacts::Video(facts) = entry.media else {
            panic!("video");
        };
        assert_eq!((facts.width, facts.height), (64, 48), "{clean_width}");
    }
}

/// Sorenson Video 1 is written as mkvmerge writes it: under a Video for
/// Windows header of its size, 24 bits a pixel and `SVQ1`, in any case of
/// its type's letters
#[test]
fn sorenson_video_1_takes_a_bitmap_info_header() {
    let mut header = vec![40, 0, 0, 0, 64, 0, 0, 0, 48, 0, 0, 0, 1, 0, 24, 0];
    header.extend(b"SVQ1");
    // the image's bytes, 64 by 48 by 3
    header.extend([0x00, 0x24, 0, 0]);
    header.extend([0; 16]);
    for fourcc in [b"SVQ1", b"svq1", b"svqi"] {
        let entry = entry_of(video(visual_entry(fourcc, 64, 48, &[]))).unwrap();
        assert_eq!(entry.codec_id, "V_MS/VFW/FOURCC", "{fourcc:?}");
        assert_eq!(entry.codec_private.as_ref(), Some(&header), "{fourcc:?}");
    }
}

/// MPEG-1 video under `mp4v` is `V_MPEG1`, with its `esds`'s
/// decoder-specific info as the CodecPrivate
#[test]
fn mpeg_1_video_under_its_object_type_is_v_mpeg1() {
    let header = [0, 0, 1, 0xB3, 4, 3];
    let mpeg1 = entry_of(video(visual_entry(
        b"mp4v",
        64,
        48,
        &[esds(0x6A, Some(&header))],
    )));
    let mpeg1 = mpeg1.unwrap();
    assert_eq!(
        (mpeg1.codec_id, mpeg1.codec_private),
        ("V_MPEG1", Some(header.to_vec()))
    );
}

/// An entry mkvmerge writes under a CodecID of a codec it names stays
/// refused where the table has no row for it: MPEG-1 and MPEG-2, MPEG-4
/// part 2, AVC, HEVC, ProRes and VP8 by their other types, and any entry
/// whose `esds` names such a codec
#[test]
fn a_video_entry_mkvmerge_names_a_codec_of_stays_refused() {
    for fourcc in [
        b"mpg2", b"m1v1", b"mp1v", b"h262", b"XVID", b"divx", b"fmp4", b"h264", b"AVC1", b"x265",
        b"HEVC", b"APCH", b"vp80", b"VP90",
    ] {
        let refused = refusal_of(video(visual_entry(fourcc, 64, 48, &[])));
        assert_eq!(
            refused,
            EntryRefusal::UnknownEntry(FourCc(*fourcc)),
            "{fourcc:?}"
        );
    }

    let with_esds = visual_entry(b"zqx7", 64, 48, &[esds(0x20, Some(&[1, 2]))]);
    assert_eq!(
        refusal_of(video(with_esds)),
        EntryRefusal::UnknownEntry(FourCc(*b"zqx7"))
    );
}

#[test]
fn the_video_facts_come_from_the_entry_colr_the_matrices_and_stts() {
    let hevc = |boxes: &[Vec<u8>]| {
        let mut boxed = vec![mp4_box(b"hvcC", &hvcc(&[]))];
        boxed.extend_from_slice(boxes);
        visual_entry(b"hvc1", 3832, 1600, &boxed)
    };
    let facts = |track: Mp4Track| match entry_of(track).unwrap().media {
        MediaFacts::Video(facts) => facts,
        other => panic!("{other:?}"),
    };

    let mut turned = video(hevc(&[colr(9, 16, 9, false)]));
    // a turn of 90 degrees, as ffmpeg's `-display_rotation 90` writes it
    turned.matrix = [0, -0x1_0000, 0, 0x1_0000, 0, 0, 0, 0, 0x4000_0000];
    let read = facts(turned);
    assert_eq!((read.width, read.height), (3832, 1600));
    let colour = Colour {
        primaries: 9,
        transfer: 16,
        matrix: 9,
        full_range: Some(false),
    };
    assert_eq!(read.colour, Some(colour));
    assert_eq!(
        read.pose,
        Some(ProjectionPose {
            yaw: 0.0,
            roll: 90.0
        })
    );
    // 1001 ticks of 48000 a second
    assert_eq!(read.frame_duration, Some(20_854_167));

    let nclc = mp4_box(b"colr", &[&b"nclc"[..], &[0, 1, 0, 1, 0, 1]].concat());
    let mut flipped = video(hevc(&[nclc]));
    flipped.matrix = [-0x1_0000, 0, 0, 0, 0x1_0000, 0, 0, 0, 0x4000_0000];
    let read = facts(flipped);
    assert_eq!(read.colour.map(|colour| colour.full_range), Some(None));
    assert_eq!(
        read.pose,
        Some(ProjectionPose {
            yaw: 180.0,
            roll: 0.0
        })
    );

    // an ICC profile names no values, and a scaled picture is not turned
    let icc = mp4_box(b"colr", &[&b"prof"[..], &[0; 8]].concat());
    let mut scaled = video(hevc(&[icc]));
    scaled.matrix = [0x2_0000, 0, 0, 0, 0x2_0000, 0, 0, 0, 0x4000_0000];
    let read = facts(scaled);
    assert_eq!((read.colour, read.pose), (None, None));
    // a skew is no turn mkvmerge reads
    let mut skewed = video(hevc(&[]));
    skewed.matrix = [0x1_0000, 0x8000, 0, 0, 0x1_0000, 0, 0, 0, 0x4000_0000];
    assert_eq!(facts(skewed).pose, None);
}

#[test]
fn each_audio_entry_gives_its_codec_id_and_configuration() {
    let config = vec![0x11, 0x90];
    let aac = entry_of(audio(
        stereo(b"mp4a", &[esds(0x40, Some(&config))]),
        &[0; 4],
    ))
    .unwrap();
    assert_eq!(
        (aac.codec_id, aac.codec_private.as_deref()),
        ("A_AAC", Some(&config[..]))
    );
    // QuickTime puts the esds in a wave box
    let in_wave = stereo(b"mp4a", &[wave(&[esds(0x67, Some(&config))])]);
    assert_eq!(entry_of(audio(in_wave, &[0; 4])).unwrap().codec_id, "A_AAC");
    let without = refusal_of(audio(stereo(b"mp4a", &[esds(0x40, None)]), &[0; 4]));
    assert_eq!(without, EntryRefusal::NoSpecificInfo);

    // the layer comes from the first frame, whatever the object type says
    for (object_type, header, codec_id) in [
        (0x6B, [0xFF, 0xFB], "A_MPEG/L3"),
        (0x6B, [0xFF, 0xFD], "A_MPEG/L2"),
        (0x69, [0xFF, 0xF3], "A_MPEG/L3"),
        (0x69, [0xFF, 0xFF], "A_MPEG/L1"),
    ] {
        let first = [&header[..], &[0x90, 0x64]].concat();
        let entry = entry_of(audio(stereo(b"mp4a", &[esds(object_type, None)]), &first));
        assert_eq!(
            entry.unwrap().codec_id,
            codec_id,
            "{object_type:#x} {header:x?}"
        );
    }

    let mp3 = entry_of(audio(stereo(b".mp3", &[]), &[0xFF, 0xFB, 0x90, 0x64]));
    assert_eq!(mp3.unwrap().codec_id, "A_MPEG/L3");
    let no_header = refusal_of(audio(stereo(b".mp3", &[]), &[0x49, 0x44, 0x33, 4]));
    assert_eq!(no_header, EntryRefusal::NoFrameHeader("MPEG audio"));
    let dts = entry_of(audio(stereo(b"mp4a", &[esds(0xA9, None)]), &[0; 4]));
    assert_eq!(dts.unwrap().codec_id, "A_DTS");

    for (fourcc, codec_id) in [
        (b"mlpa", "A_TRUEHD"),
        (b"dtsc", "A_DTS"),
        (b"dtsh", "A_DTS"),
        (b"dtsl", "A_DTS"),
        (b"dtse", "A_DTS"),
    ] {
        let entry = entry_of(audio(stereo(fourcc, &[]), &[0; 4])).unwrap();
        assert_eq!((entry.codec_id, entry.codec_private), (codec_id, None));
    }

    let opus = entry_of(audio(stereo(b"Opus", &[dops(2, 312, 48000)]), &[0; 4])).unwrap();
    let head = opus.codec_private.unwrap();
    assert_eq!(
        (opus.codec_id, &head[..10]),
        ("A_OPUS", &b"OpusHead\x01\x02"[..])
    );
    assert_eq!(head[10..12], 312u16.to_le_bytes());

    let blocks = [0x80, 0, 0, 2, 0x12, 0x34];
    let flac = entry_of(audio(stereo(b"fLaC", &[dfla(&blocks)]), &[0; 4])).unwrap();
    assert_eq!(flac.codec_private, Some([&b"fLaC"[..], &blocks].concat()));

    let cookie: [u8; 24] = std::array::from_fn(|n| n as u8);
    for boxes in [vec![alac_box(&cookie)], vec![wave(&[alac_box(&cookie)])]] {
        let alac = entry_of(audio(stereo(b"alac", &boxes), &[0; 4])).unwrap();
        assert_eq!(alac.codec_private, Some(cookie.to_vec()));
    }

    let opus_without = refusal_of(audio(stereo(b"Opus", &[]), &[0; 4]));
    let expected = EntryRefusal::MissingBox {
        entry: FourCc(*b"Opus"),
        config: FourCc(*b"dOps"),
    };
    assert_eq!(opus_without, expected);
    let short = refusal_of(audio(stereo(b"fLaC", &[dfla(&[])]), &[0; 4]));
    assert_eq!(short, EntryRefusal::ShortBox(FourCc(*b"dfLa")));
}

#[test]
fn the_channels_of_ac3_and_eac3_come_from_the_first_frame() {
    let facts = |track: Mp4Track| match entry_of(track).unwrap().media {
        MediaFacts::Audio(facts) => facts,
        other => panic!("{other:?}"),
    };

    // the entry says 2, as the P7 clip's does
    let ac3 = facts(audio(stereo(b"ac-3", &[]), &ac3_frame(7, true)));
    let expected = AudioFacts {
        sampling_frequency: 48000.0,
        channels: 6,
        bit_depth: None,
        output_sampling_frequency: None,
    };
    assert_eq!(ac3, expected);
    assert_eq!(
        facts(audio(stereo(b"ec-3", &[]), &eac3_frame(7, true))).channels,
        6
    );
    assert_eq!(
        facts(audio(stereo(b"ec-3", &[]), &eac3_frame(1, false))).channels,
        1
    );
    // a frame that does not read keeps the entry's channels
    assert_eq!(facts(audio(stereo(b"ac-3", &[]), &[0; 8])).channels, 2);
}

fn audio_facts_of(track: Mp4Track) -> AudioFacts {
    match entry_of(track).unwrap().media {
        MediaFacts::Audio(facts) => facts,
        other => panic!("{other:?}"),
    }
}

/// An AudioSpecificConfig says how many channels its stream holds, and the
/// rate the decoder puts out where it states SBR (ISO/IEC 14496-3,
/// 1.6.2.1). mkvmerge takes both from it (`r_qtmp4.cpp:3210-3212`,
/// `src/output/p_aac.cpp:70-79`). An entry's own field may say 2 of a mono
/// stream
#[test]
fn the_channels_and_the_sbr_rate_of_aac_come_from_its_config() {
    let facts = |config: &[u8]| {
        let entry = stereo(b"mp4a", &[esds(0x40, Some(config))]);
        let facts = audio_facts_of(audio(entry, &[0; 4]));
        (
            facts.sampling_frequency,
            facts.channels,
            facts.output_sampling_frequency,
        )
    };

    // AAC-LC at 44.1 kHz in mono: object type 2, rate index 4, 1 channel
    assert_eq!(facts(&[0x12, 0x08]), (44100.0, 1, None));
    // SBR to 48 kHz over a core of 24 kHz. Stated first: object type 5,
    // the core's rate, 2 channels, SBR's rate, then the core's type 2
    assert_eq!(
        facts(&[0x2B, 0x11, 0x88, 0x00]),
        (24000.0, 2, Some(48000.0))
    );
    // and stated at the end, behind a config that a decoder without SBR
    // reads whole: the sync extension 0x2B7, type 5, the flag, the rate
    let at_the_end = [0x13, 0x10, 0x56, 0xE5, 0x98];
    assert_eq!(facts(&at_the_end), (24000.0, 2, Some(48000.0)));
    // the same core without the statement
    assert_eq!(facts(&[0x13, 0x10]), (24000.0, 2, None));
    // a channel configuration of 0 names no count, and the entry's stands
    assert_eq!(facts(&[0x12, 0x00]), (44100.0, 2, None));
}

#[test]
fn the_rate_and_bits_come_from_the_entry_or_from_quicktime_fields() {
    let v2 = audio_facts_of(audio(sound_entry(b"sowt", 2, 6, 24, 96000, &[]), &[0; 4]));
    assert_eq!((v2.sampling_frequency, v2.channels), (96000.0, 6));
    // a rate that reads as 0 in 16.16 is the track's timescale. A TrueHD
    // entry's depth is not read
    let truehd = audio_facts_of(audio(sound_entry(b"mlpa", 0, 8, 24, 0, &[]), &[0; 4]));
    assert_eq!(
        (truehd.sampling_frequency, truehd.bit_depth),
        (48000.0, None)
    );
    // a FLAC configuration without a STREAMINFO leaves both to the entry
    let flac = audio_facts_of(audio(
        sound_entry(b"fLaC", 0, 2, 24, 44100, &[dfla(&[0; 4])]),
        &[0; 4],
    ));
    assert_eq!(
        (flac.sampling_frequency, flac.bit_depth),
        (44100.0, Some(24))
    );
}

/// Each entry's field says 48 kHz, as ffmpeg halves 96 kHz to fit it. The
/// codec's configuration says 96 kHz
#[test]
fn the_rate_and_bits_come_from_the_codecs_configuration() {
    let rate_and_bits = |entry: Vec<u8>| {
        let facts = audio_facts_of(audio(entry, &[0; 4]));
        (facts.sampling_frequency, facts.bit_depth)
    };

    // AAC LC at sampling frequency index 0, in stereo
    let aac = stereo(b"mp4a", &[esds(0x40, Some(&[0x10, 0x10]))]);
    assert_eq!(rate_and_bits(aac), (96000.0, None));

    // a STREAMINFO of 96 kHz, two channels and 24 bits
    let mut stream_info = vec![0; 34];
    let fields: u32 = 96_000 << 12 | 1 << 9 | 23 << 4;
    stream_info[10..14].copy_from_slice(&fields.to_be_bytes());
    let blocks = [&[0x80, 0, 0, 34][..], &stream_info].concat();
    let flac = stereo(b"fLaC", &[dfla(&blocks)]);
    assert_eq!(rate_and_bits(flac), (96000.0, Some(24)));

    let mut cookie = [0; 24];
    cookie[5] = 24;
    cookie[20..].copy_from_slice(&96_000u32.to_be_bytes());
    let alac = stereo(b"alac", &[alac_box(&cookie)]);
    assert_eq!(rate_and_bits(alac), (96000.0, Some(24)));

    // dmlp's rate code 1 is 48 kHz doubled
    let dmlp = mp4_box(b"dmlp", &[0x10, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    let truehd = stereo(b"mlpa", &[dmlp]);
    assert_eq!(rate_and_bits(truehd), (96000.0, None));

    let srat = mp4_full_box(b"srat", 0, 0, &96_000u32.to_be_bytes());
    let ipcm = stereo(b"ipcm", &[srat, pcmc(true, 24)]);
    assert_eq!(rate_and_bits(ipcm), (96000.0, Some(24)));
}

/// An entry with no rate of its own takes a timescale above 65,535 Hz that
/// is its field's rate doubled
#[test]
fn a_halved_rate_is_the_timescale_it_doubles_to() {
    let rate_at = |rate: u32, timescale: u32| {
        let samples = vec![Mp4Sample::new(&[0; 4], 1024)];
        let entry = sound_entry(b"dtsl", 0, 6, 16, rate, &[]);
        let track = Mp4Track::new(1, b"soun", entry, timescale, samples);
        audio_facts_of(track).sampling_frequency
    };

    assert_eq!(rate_at(48000, 96000), 96000.0);
    assert_eq!(rate_at(48000, 192_000), 192_000.0);
    assert_eq!(rate_at(44100, 96000), 44100.0);
    assert_eq!(rate_at(48000, 48000), 48000.0);
}

/// The linked ffmpeg writes 96 kHz audio into MP4. The entry's field holds
/// no such rate, and the reader takes it from the codec's configuration
#[test]
fn audio_at_96_khz_from_ffmpeg_keeps_its_rate() {
    let dir = tempfile::tempdir().unwrap();
    let source = [
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=440:sample_rate=96000:duration=1",
        "-ac",
        "2",
    ];
    for (name, codec, codec_id, bit_depth) in [
        ("aac.mp4", "aac", "A_AAC", None),
        ("flac.mp4", "flac", "A_FLAC", Some(16)),
        ("alac.mp4", "alac", "A_ALAC", Some(16)),
        ("truehd.mp4", "truehd", "A_TRUEHD", None),
        ("ipcm.mp4", "pcm_s24le", "A_PCM/INT/LIT", Some(24)),
        ("fpcm.mp4", "pcm_f32le", "A_PCM/FLOAT/IEEE", Some(32)),
    ] {
        let codec = ["-c:a", codec, "-strict", "experimental"];
        let file = ffmpeg_to_file(dir.path(), name, &[&source[..], &codec].concat());
        let bytes = std::fs::read(&file).unwrap();
        let movie = Movie::read(&mut Cursor::new(&bytes)).unwrap();
        let entry = MatroskaEntry::read(&movie, &movie.tracks[0], &mut Cursor::new(&bytes));
        let entry = entry.unwrap();
        let MediaFacts::Audio(facts) = &entry.media else {
            panic!("{name}: {entry:?}")
        };
        assert_eq!(entry.codec_id, codec_id, "{name}");
        let read = (facts.sampling_frequency, facts.channels, facts.bit_depth);
        assert_eq!(read, (96000.0, 2, bit_depth), "{name}");
        // the extraction's writers take the rate from the TrackEntry
        let track = SourceTrack::from_entry(&entry.track_entry_data(1)).unwrap();
        assert_eq!(track.sampling_frequency, 96000.0, "{name}");
    }
}

/// The entry of a PCM track of `entry`: 12 samples of 6 bytes, one size
/// for all in `stsz`, in chunks of 5
fn pcm_entry(entry: Vec<u8>) -> Result<MatroskaEntry, EntryError> {
    let mut track = audio(entry, &[]);
    track.samples = (0..12).map(|n| Mp4Sample::new(&[n; 6], 1)).collect();
    track.constant_size = true;
    track.chunk_sizes = vec![5];

    entry_of(track)
}

/// Every PCM entry gives little-endian samples. Big-endian ones are
/// swapped, as mkvmerge swaps `twos` and big-endian `lpcm`
/// (`p_pcm.cpp:49-54`)
#[test]
fn each_pcm_entry_takes_its_byte_order_and_bits() {
    const LITTLE: &str = "A_PCM/INT/LIT";
    const FLOAT: &str = "A_PCM/FLOAT/IEEE";
    let same = PayloadChange::Same;
    let swapped = |width| PayloadChange::ByteSwapped { width };
    // Matroska's 8-bit PCM is unsigned
    let flipped = PayloadChange::SignFlipped;
    let cases = [
        (pcm_sound_entry(b"twos", 16, &[]), LITTLE, 16, swapped(2)),
        (pcm_sound_entry(b"twos", 8, &[]), LITTLE, 8, flipped),
        (pcm_sound_entry(b"sowt", 8, &[]), LITTLE, 8, flipped),
        (lpcm_entry(2 | 4, 8), LITTLE, 8, flipped),
        (pcm_sound_entry(b"sowt", 24, &[]), LITTLE, 24, same),
        (pcm_sound_entry(b"raw ", 8, &[]), LITTLE, 8, same),
        (pcm_sound_entry(b"in24", 24, &[]), LITTLE, 24, swapped(3)),
        (
            pcm_sound_entry(b"in24", 24, &[wave(&[enda(true)])]),
            LITTLE,
            24,
            same,
        ),
        (
            pcm_sound_entry(b"in32", 32, &[enda(true)]),
            LITTLE,
            32,
            same,
        ),
        (
            pcm_sound_entry(b"in32", 32, &[wave(&[enda(false)])]),
            LITTLE,
            32,
            swapped(4),
        ),
        (pcm_sound_entry(b"fl32", 32, &[]), FLOAT, 32, swapped(4)),
        (
            pcm_sound_entry(b"fl32", 32, &[wave(&[enda(true)])]),
            FLOAT,
            32,
            same,
        ),
        (pcm_sound_entry(b"fl64", 64, &[]), FLOAT, 64, swapped(8)),
        (
            pcm_sound_entry(b"ipcm", 16, &[pcmc(false, 24)]),
            LITTLE,
            24,
            swapped(3),
        ),
        (
            pcm_sound_entry(b"ipcm", 16, &[pcmc(true, 16)]),
            LITTLE,
            16,
            same,
        ),
        (
            pcm_sound_entry(b"fpcm", 16, &[pcmc(true, 32)]),
            FLOAT,
            32,
            same,
        ),
        (
            pcm_sound_entry(b"fpcm", 16, &[pcmc(false, 64)]),
            FLOAT,
            64,
            swapped(8),
        ),
        (lpcm_entry(1 | 2, 32), FLOAT, 32, swapped(4)),
        (lpcm_entry(4, 24), LITTLE, 24, same),
        (lpcm_entry(2 | 4, 16), LITTLE, 16, swapped(2)),
        // unsigned 8-bit samples have no byte order
        (lpcm_entry(2, 8), LITTLE, 8, same),
    ];
    for (n, (entry, codec_id, bits, payload)) in cases.into_iter().enumerate() {
        let entry = pcm_entry(entry).unwrap();
        let MediaFacts::Audio(facts) = &entry.media else {
            panic!("{entry:?}")
        };
        let read = (entry.codec_id, facts.bit_depth, entry.payload);
        assert_eq!(read, (codec_id, Some(bits), payload), "case {n}");
    }
}

#[test]
fn pcm_of_a_sign_or_width_matroska_has_no_id_for_is_refused() {
    let refused = |entry| match pcm_entry(entry) {
        Err(EntryError::Refused(refusal)) => refusal,
        other => panic!("{other:?}"),
    };

    assert_eq!(
        refused(pcm_sound_entry(b"twos", 4, &[])),
        EntryRefusal::UnmappedPcm { bits: 4 }
    );
    assert_eq!(
        refused(lpcm_entry(0, 16)),
        EntryRefusal::UnmappedPcm { bits: 16 }
    );
    assert_eq!(
        refused(lpcm_entry(1, 16)),
        EntryRefusal::UnmappedFloat { bits: 16 }
    );
    let missing = EntryRefusal::MissingBox {
        entry: FourCc(*b"ipcm"),
        config: FourCc(*b"pcmC"),
    };
    assert_eq!(refused(pcm_sound_entry(b"ipcm", 16, &[])), missing);
}

/// A constant size packs each chunk into a block. QuickTime's size of 1
/// takes a frame's bytes from the entry. Listed sizes give a block a
/// sample, as mkvmerge reads them
#[test]
fn pcm_packing_follows_the_form_of_stsz() {
    let packing = pcm_entry(pcm_sound_entry(b"twos", 16, &[]))
        .unwrap()
        .packing;
    assert_eq!(packing, Packing::Chunks { sample_bytes: 6 });

    let mut quicktime = audio(sound_entry(b"sowt", 1, 3, 16, 48000, &[]), &[]);
    quicktime.samples = (0..4).map(|_| Mp4Sample::new(&[1], 1)).collect();
    quicktime.constant_size = true;
    assert_eq!(
        entry_of(quicktime).unwrap().packing,
        Packing::Chunks { sample_bytes: 6 }
    );

    let mut listed = audio(pcm_sound_entry(b"twos", 16, &[]), &[]);
    listed.samples = (0..4).map(|_| Mp4Sample::new(&[1; 4], 1)).collect();
    assert_eq!(entry_of(listed).unwrap().packing, Packing::Samples);
}

/// QuickTime's sound entry of version 1 can count compressed audio in
/// samples of one byte. They are no frames, so the track is refused
#[test]
fn compressed_samples_of_one_byte_are_refused() {
    let mut track = audio(stereo(b"ac-3", &[]), &[]);
    track.samples = (0..4).map(|_| Mp4Sample::new(&[0x0B], 1)).collect();
    track.constant_size = true;
    assert_eq!(refusal_of(track), EntryRefusal::OneByteSamples);
}

#[test]
fn subtitle_entries_give_text_and_vobsub_and_others_are_refused_by_name() {
    let text = entry_of(track(b"sbtl", timed_text_entry(), &[0, 1, b'a'], 500)).unwrap();
    assert_eq!(
        (text.codec_id, text.payload),
        ("S_TEXT/UTF8", PayloadChange::TimedText)
    );
    assert_eq!(text.media, MediaFacts::Subtitles);
    // QuickTime's text entry holds its fields and no box
    let quicktime = sample_entry(b"text", &[0; 51], &[]);
    let quicktime = entry_of(track(b"text", quicktime, &[0, 1, b'a'], 500)).unwrap();
    assert_eq!(
        (quicktime.codec_id, quicktime.payload),
        ("S_TEXT/UTF8", PayloadChange::QuickTimeText)
    );
    assert_eq!(quicktime.codec_private, None);

    let palette = [0, 235, 128, 128].repeat(16);
    let mp4s = sample_entry(b"mp4s", &[], &[esds(0xE0, Some(&palette))]);
    let mut vobsub = track(b"subp", mp4s, &[0; 4], 500);
    (vobsub.width, vobsub.height) = (720, 576);
    let vobsub = entry_of(vobsub).unwrap();
    let index = String::from_utf8(vobsub.codec_private.unwrap()).unwrap();
    assert_eq!(vobsub.codec_id, "S_VOBSUB");
    assert!(
        index.starts_with("size: 720x576\npalette: ffffff, ffffff"),
        "{index}"
    );

    for (handler, fourcc, refusal) in [
        (b"text", b"wvtt", EntryRefusal::WebVtt),
        (b"subt", b"stpp", EntryRefusal::Ttml),
        (
            b"subt",
            b"abcd",
            EntryRefusal::UnknownEntry(FourCc(*b"abcd")),
        ),
    ] {
        let entry = sample_entry(fourcc, &[0; 8], &[]);
        assert_eq!(refusal_of(track(handler, entry, &[0; 4], 500)), refusal);
    }
}

#[test]
fn the_dolby_vision_record_and_hvce_come_with_the_entry() {
    let hvce = hvcc(&[&[0x40, 0x01, 0x0C]]);
    let boxes = [
        mp4_box(b"hvcC", &hvcc(&[])),
        dolby_vision_box(b"dvcC", 7, 6, true, 6),
        mp4_box(b"hvcE", &hvce),
    ];
    let entry = entry_of(video(visual_entry(b"hev1", 64, 48, &boxes))).unwrap();
    let record = entry.dolby_vision.clone().unwrap();
    let expected = DoviInfo {
        profile: 7,
        level: 6,
        rpu_present: true,
        el_present: true,
        bl_present: true,
        compat_id: 6,
    };
    assert_eq!(record.record, expected);
    // the bytes mkvmerge wrote of the P7 clip's dvcC
    assert_eq!(record.body[..5], [0x01, 0x00, 0x0E, 0x37, 0x60]);
    let mapping = record.mapping().unwrap();
    assert_eq!((mapping.id_type, mapping.name), (id_type(b"dvcC"), None));
    assert_eq!(entry.enhancement_layer, Some(hvce));

    let dvvc = [
        mp4_box(b"hvcC", &hvcc(&[])),
        dolby_vision_box(b"dvvC", 8, 6, false, 1),
    ];
    let entry = entry_of(video(visual_entry(b"hvc1", 64, 48, &dvvc))).unwrap();
    let record = entry.dolby_vision.unwrap();
    assert_eq!(
        (record.record.profile, record.record.el_present),
        (8, false)
    );
    assert_eq!(record.mapping().unwrap().id_type, id_type(b"dvvC"));
    let dvwc = [
        mp4_box(b"av1C", &[0x81]),
        dolby_vision_box(b"dvwC", 20, 6, false, 0),
    ];
    let entry = entry_of(video(visual_entry(b"av01", 64, 48, &dvwc))).unwrap();
    assert_eq!(entry.dolby_vision.unwrap().mapping(), None);
}

#[test]
fn the_language_is_the_mdhd_code_unless_it_is_a_macintosh_one() {
    let language = |packed| {
        let mut track = video(visual_entry(b"vp09", 64, 48, &[]));
        track.language = packed;
        entry_of(track).unwrap().language
    };

    assert_eq!(language(0x55C4).as_deref(), Some("und"));
    // e n g, each less 0x60
    assert_eq!(language(5 << 10 | 14 << 5 | 7).as_deref(), Some("eng"));
    assert_eq!(language(0), None);
    assert_eq!(language(0x7FFF), None);
}

#[test]
fn a_tracks_entry_is_written_as_a_matroska_track_entry() {
    let hvce = hvcc(&[&[0x40, 0x01, 0x0C]]);
    let boxes = [
        mp4_box(b"hvcC", &hvcc(&[&[0x42, 0x01, 0x01]])),
        colr(9, 16, 9, true),
        dolby_vision_box(b"dvcC", 7, 6, true, 6),
        mp4_box(b"hvcE", &hvce),
    ];
    let mut wide = video(visual_entry(b"hev1", 3840, 2160, &boxes));
    (wide.width, wide.height) = (4320, 2160);
    let entry = entry_of(wide).unwrap();
    let data = entry.track_entry_data(4);

    let track = SourceTrack::from_entry(&data).unwrap();
    assert_eq!(track.number, 4);
    assert_eq!(track.codec_id, "V_MPEGH/ISO/HEVC");
    assert_eq!(track.codec_private, entry.codec_private);
    assert_eq!((track.pixel_width, track.pixel_height), (3840, 2160));
    assert_eq!(track.default_duration, Some(20_854_167));
    assert_eq!(track.language.as_deref(), Some("und"));
    assert_eq!(track.language_bcp47.as_deref(), Some("und"));

    let fields = ebml::children(&data).unwrap();
    let mappings: Vec<(u64, Vec<u8>)> = (fields.iter())
        .filter(|field| field.header.id == id::BLOCK_ADDITION_MAPPING)
        .map(|mapping| {
            let fields = ebml::children(mapping.data).unwrap();
            let id_type = ebml::uint_child(&fields, id::BLOCK_ADD_ID_TYPE).unwrap();
            let extra = ebml::find_child(&fields, id::BLOCK_ADD_ID_EXTRA_DATA).unwrap();
            (id_type.unwrap(), extra.data.to_vec())
        })
        .collect();
    let dvcc = entry.dolby_vision.as_ref().unwrap().body.clone();
    assert_eq!(
        mappings,
        [(id_type(b"dvcC"), dvcc), (id_type(b"hvcE"), hvce)]
    );
    let video = ebml::find_child(&fields, id::VIDEO).unwrap();
    let video_fields = ebml::children(video.data).unwrap();
    let shown = |field_id| ebml::uint_child(&video_fields, field_id).unwrap();
    assert_eq!(
        (shown(id::DISPLAY_WIDTH), shown(id::DISPLAY_HEIGHT)),
        (Some(4320), Some(2160)),
        "the display size of tkhd"
    );
    let colour = ebml::first_child(video.data, id::COLOUR).unwrap().unwrap();
    let colour = ebml::children(colour.data).unwrap();
    let value = |field_id| ebml::uint_child(&colour, field_id).unwrap();
    assert_eq!(value(id::MATRIX_COEFFICIENTS), Some(9));
    assert_eq!(value(id::TRANSFER_CHARACTERISTICS), Some(16));
    assert_eq!(value(id::PRIMARIES), Some(9));
    assert_eq!(value(id::RANGE), Some(2));

    let audio = entry_of(audio(sound_entry(b"sowt", 0, 6, 24, 48000, &[]), &[0; 4])).unwrap();
    let track = SourceTrack::from_entry(&audio.track_entry_data(2)).unwrap();
    assert_eq!(track.codec_id, "A_PCM/INT/LIT");
    assert_eq!(
        (track.sampling_frequency, track.channels, track.bit_depth),
        (48000.0, 6, Some(24))
    );
}

/// The linked ffmpeg writes an MP4 of HEVC. The measure's feed of its
/// track, from the entry and the frames the reader gives, decodes whole
#[test]
fn a_feed_of_an_mp4_track_decodes_in_ffmpeg() {
    let dir = tempfile::tempdir().unwrap();
    let (source, feed) = (dir.path().join("in.mp4"), dir.path().join("feed.mkv"));
    hevc_source(&testing::ffmpeg(), &[], &["-f", "mp4"], &source);
    let file = std::fs::read(&source).unwrap();
    let movie = Movie::read(&mut Cursor::new(&file)).unwrap();
    let track = &movie.tracks[0];
    let entry = MatroskaEntry::read(&movie, track, &mut Cursor::new(&file)).unwrap();
    let clock = TrackClock::of(track, movie.timescale, entry.packing).unwrap();
    let moved = Move::of([&clock]);
    let blocks = vec![TrackBlocks::new(
        entry.track_id,
        &clock,
        moved,
        entry.payload,
    )];
    let mut reader = FileOrderReader::new(Cursor::new(&file), movie.file_length, blocks).unwrap();

    let mut bytes = Vec::new();
    write_feed_start(&mut bytes, 1, &entry.track_entry_data(1), crate::APP).unwrap();
    while let Some(frame) = reader.next().unwrap() {
        let time = u64::try_from(frame.time).unwrap();
        write_feed_frame(&mut bytes, time, frame.data, frame.keyframe);
    }

    std::fs::write(&feed, bytes).unwrap();
    let feed = feed.to_string_lossy().into_owned();
    let entries = "stream=codec_name,width,height,nb_read_frames";
    let args = [
        "-v",
        "error",
        "-count_frames",
        "-show_entries",
        entries,
        "-of",
        "csv=p=0",
        &feed,
    ];
    let (probed, _) = run_tool(&testing::ffprobe(), &args);
    assert_eq!(probed.trim(), "hevc,128,72,48");
    testing::assert_decodes(&testing::ffmpeg(), feed.as_ref());
}

#[test]
fn a_first_sample_that_cannot_be_read_fails_the_entry() {
    let track = audio(stereo(b".mp3", &[]), &[0xFF, 0xFB, 0x90, 0x64]);
    let bytes = Mp4File::new(vec![track]).bytes();
    let movie = Movie::read(&mut Cursor::new(&bytes)).unwrap();
    // the moov comes last, so a file cut short of the mdat keeps it
    let mut cut = Cursor::new(&bytes[..8]);
    match MatroskaEntry::read(&movie, &movie.tracks[0], &mut cut) {
        Err(EntryError::Read(Mp4Error::Io(_))) => {}
        other => panic!("{other:?}"),
    }
}
