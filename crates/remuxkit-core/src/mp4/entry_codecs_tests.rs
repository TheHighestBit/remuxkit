//! The Matroska entries of MPEG-4 part 2, MJPEG, ProRes, DNxHD and DNxHR,
//! H.263, AMR narrowband, A-law and mu-law. The model of each CodecID and
//! CodecPrivate is ffmpeg's Matroska muxer, but where a test names a
//! difference

use std::fs::File;
use std::io::Cursor;
use std::path::{Path, PathBuf};

use muxkit::ebml::{children, read_float, read_uint};
use muxkit::{MatroskaFile, TrackEntry, id};

use super::entry::{MatroskaEntry, MediaFacts};
use super::movie::Movie;
use crate::testing::{
    Mp4File, Mp4Sample, Mp4Track, dev_tool, esds, ffmpeg_to_file, mp4_box, run_mkvmerge,
    sound_entry, visual_entry,
};

/// The entry of each track of the MP4 file at `path`
fn entries_of(path: &Path) -> Vec<MatroskaEntry> {
    let bytes = std::fs::read(path).unwrap();
    let movie = Movie::read(&mut Cursor::new(&bytes)).unwrap();
    let entry = |track| MatroskaEntry::read(&movie, track, &mut Cursor::new(&bytes)).unwrap();

    movie.tracks.iter().map(entry).collect()
}

/// The entry of the only track of a file of `track`
fn entry_of(track: Mp4Track) -> MatroskaEntry {
    let bytes = Mp4File::new(vec![track]).bytes();
    let movie = Movie::read(&mut Cursor::new(&bytes)).unwrap();

    MatroskaEntry::read(&movie, &movie.tracks[0], &mut Cursor::new(&bytes)).unwrap()
}

/// The entries of the Matroska file at `path`
fn matroska_entries(path: &Path) -> Vec<TrackEntry> {
    MatroskaFile::open(File::open(path).unwrap())
        .unwrap()
        .tracks()
        .to_vec()
}

/// The entries ffmpeg's Matroska muxer writes of each track of `input`,
/// copied
fn ffmpegs_entries(dir: &Path, input: &Path) -> Vec<TrackEntry> {
    let name = format!(
        "{}.ffmpeg.mkv",
        input.file_name().unwrap().to_string_lossy()
    );
    let input = input.to_string_lossy();
    let copy = ["-i", &input, "-map", "0", "-c", "copy", "-f", "matroska"];

    matroska_entries(&ffmpeg_to_file(dir, &name, &copy))
}

/// The field `field` of the master `master` of `entry`
fn field(entry: &TrackEntry, master: u32, field: u32) -> Option<&[u8]> {
    let fields = children(entry.child(master)?).ok()?;

    fields
        .into_iter()
        .find(|f| f.header.id == field)
        .map(|f| f.data)
}

/// The facts the boxes state of a track: the pixels, or the rate and the
/// channels
fn stated(media: &MediaFacts) -> (u64, u64) {
    match media {
        MediaFacts::Video(video) => (video.width.into(), video.height.into()),
        MediaFacts::Audio(audio) => (audio.sampling_frequency as u64, audio.channels.into()),
        MediaFacts::Subtitles => (0, 0),
    }
}

/// The facts of `stated` as ffmpeg's `entry` holds them
fn stated_by_ffmpeg(entry: &TrackEntry) -> (u64, u64) {
    let uint = |master, id| field(entry, master, id).map_or(0, |data| read_uint(data).unwrap());
    if entry.child(id::VIDEO).is_some() {
        return (
            uint(id::VIDEO, id::PIXEL_WIDTH),
            uint(id::VIDEO, id::PIXEL_HEIGHT),
        );
    }

    let rate =
        field(entry, id::AUDIO, id::SAMPLING_FREQUENCY).map(|data| read_float(data).unwrap());

    (
        rate.unwrap_or_default() as u64,
        uint(id::AUDIO, id::CHANNELS),
    )
}

/// A fixture of `mp4-codecs/`
fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/mp4-codecs")
        .join(name)
}

/// Runs with the linked ffmpeg, and with MKVToolNix in tools/ for DNxHR.
/// The bundle's encoders write MPEG-4 part 2, MJPEG, A-law and mu-law.
/// ffmpeg writes MJPEG into an `.mp4` under `mp4v` of object type 0x6C. The
/// fixtures hold ProRes, DNxHR, H.263 and AMR. Each entry's CodecID and
/// CodecPrivate are ffmpeg's of the same track, and so are the pixels, the
/// rate and the channels its boxes state. Two differ on purpose:
///
/// - DNxHR's description is the file's own, as mkvmerge writes it. ffmpeg
///   writes one of its own making;
/// - ffmpeg takes the bytes a second of A-law and mu-law from its decoder.
///   They are the rate times the channels, a byte a sample
#[test]
fn each_entry_is_the_entry_ffmpeg_writes_of_the_same_track() {
    let dir = tempfile::tempdir().unwrap();
    let picture = [
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=64x48:rate=25:duration=0.4",
    ];
    let sound = ["-f", "lavfi", "-i", "sine=sample_rate=8000:duration=0.4"];
    let mpeg4 = [&picture[..], &["-c:v", "mpeg4"]].concat();
    let mjpeg_alaw = [&picture[..], &sound, &["-c:v", "mjpeg", "-c:a", "pcm_alaw"]].concat();
    let mulaw = [&sound[..], &["-c:a", "pcm_mulaw", "-ac", "2"]].concat();
    let mjpeg = [&picture[..], &["-c:v", "mjpeg"]].concat();
    let inputs = [
        ffmpeg_to_file(dir.path(), "mpeg4.mp4", &mpeg4),
        ffmpeg_to_file(dir.path(), "mjpeg-alaw.mov", &mjpeg_alaw),
        ffmpeg_to_file(dir.path(), "mulaw.mov", &mulaw),
        fixture("prores.mov"),
        fixture("dnxhr.mov"),
        fixture("h263-amr.3gp"),
        ffmpeg_to_file(dir.path(), "mjpeg.mp4", &mjpeg),
    ];
    let mut codec_ids = Vec::new();
    for input in &inputs {
        let ours = entries_of(input);
        let theirs = ffmpegs_entries(dir.path(), input);
        assert_eq!(ours.len(), theirs.len(), "{input:?}");
        for (ours, theirs) in ours.iter().zip(&theirs) {
            let codec_id = String::from_utf8_lossy(theirs.child(id::CODEC_ID).unwrap());
            assert_eq!(ours.codec_id, codec_id, "{input:?}");
            assert_eq!(stated(&ours.media), stated_by_ffmpeg(theirs), "{codec_id}");
            codec_ids.push(ours.codec_id);
            let (rate, channels) = stated(&ours.media);
            let ours_private = ours.codec_private.as_deref();
            match ours.codec_id {
                "V_QUICKTIME" => {}
                "A_MS/ACM" if ours_private.is_some_and(|format| format[..2] != [0x38, 0]) => {
                    let (ours, theirs) = (ours_private.unwrap(), theirs.codec_private().unwrap());
                    assert_eq!((&ours[..8], &ours[12..]), (&theirs[..8], &theirs[12..]));
                    let bytes_a_second = u32::from_le_bytes(ours[8..12].try_into().unwrap());
                    assert_eq!(u64::from(bytes_a_second), rate * channels);
                }
                _ => assert_eq!(ours_private, theirs.codec_private(), "{codec_id}"),
            }
        }
    }
    let expected = [
        "V_MPEG4/ISO/ASP",
        "V_MJPEG",
        "A_MS/ACM",
        "A_MS/ACM",
        "V_PRORES",
        "V_QUICKTIME",
        "V_MS/VFW/FOURCC",
        "A_MS/ACM",
        "V_MJPEG",
    ];
    assert_eq!(codec_ids, expected);

    let Some(mkvmerge) = dev_tool("mkvmerge") else {
        return;
    };
    let by_mkvmerge = dir.path().join("dnxhr.mkvmerge.mkv");
    let (output, input) = (by_mkvmerge.to_string_lossy(), inputs[4].to_string_lossy());
    run_mkvmerge(&mkvmerge, &["-q", "-o", &output, &input]);
    let description = entries_of(&inputs[4])[0].codec_private.clone();
    let theirs = matroska_entries(&by_mkvmerge);
    assert_eq!(description.as_deref(), theirs[0].codec_private());
}

/// A video track of `entry`, of two samples of 40 ms
fn video(entry: Vec<u8>) -> Mp4Track {
    let samples = vec![Mp4Sample::new(&[1; 12], 40), Mp4Sample::new(&[2; 12], 40)];

    Mp4Track::new(1, b"vide", entry, 1000, samples)
}

/// Each type of ProRes names its codec `V_PRORES`, and its CodecPrivate is
/// the type, as the Matroska codec mapping asks
#[test]
fn each_prores_entry_holds_its_type() {
    for fourcc in [b"apch", b"apcn", b"apcs", b"apco", b"ap4h", b"ap4x"] {
        let entry = entry_of(video(visual_entry(fourcc, 64, 48, &[])));
        assert_eq!(entry.codec_id, "V_PRORES");
        assert_eq!(entry.codec_private.as_deref(), Some(&fourcc[..]));
    }
}

/// DNxHD and DNxHR name their codec `V_QUICKTIME`. The CodecPrivate is the
/// sample entry as the file holds it, from its size on, as mkvmerge writes
/// a QuickTime track it passes through
#[test]
fn a_dnxhd_entry_holds_its_own_description() {
    let pasp = mp4_box(b"pasp", &[0, 0, 0, 1, 0, 0, 0, 1]);
    for fourcc in [b"AVdn", b"AVdh"] {
        let description = visual_entry(fourcc, 1920, 1080, std::slice::from_ref(&pasp));
        let entry = entry_of(video(description.clone()));
        assert_eq!(entry.codec_id, "V_QUICKTIME");
        assert_eq!(entry.codec_private, Some(description));
    }
}

/// H.263 names its codec `V_MS/VFW/FOURCC`, and its CodecPrivate is a
/// BITMAPINFOHEADER of 40 bytes: its size, the picture's 176 by 144
/// pixels, one plane, the entry's 24 bits a pixel, the compression, and
/// the 76,032 bytes of an uncompressed picture. The rest is 0. 3GPP's
/// `s263` is compressed as `H263`, and QuickTime's `h263` as its own type.
/// An entry of 0 bits a pixel is taken for 24, as ffmpeg takes it
#[test]
fn an_h263_entry_holds_a_bitmap_info_header() {
    for (fourcc, compression) in [(b"s263", b"H263"), (b"h263", b"h263")] {
        let entry = entry_of(video(visual_entry(fourcc, 176, 144, &[])));
        let mut header = vec![40, 0, 0, 0, 176, 0, 0, 0, 144, 0, 0, 0, 1, 0, 24, 0];
        header.extend(compression);
        header.extend([0x00, 0x29, 0x01, 0x00]);
        header.extend([0; 16]);
        assert_eq!(entry.codec_id, "V_MS/VFW/FOURCC");
        assert_eq!(entry.codec_private.as_ref(), Some(&header), "{fourcc:?}");

        // the entry's depth follows its compressor's name
        let mut no_depth = visual_entry(fourcc, 176, 144, &[]);
        no_depth[82..84].copy_from_slice(&[0, 0]);
        assert_eq!(entry_of(video(no_depth)).codec_private, Some(header));
    }
}

/// AMR narrowband, A-law and mu-law name their codec `A_MS/ACM`, and their
/// CodecPrivate is a WAVEFORMATEX of 18 bytes: the format tag, the
/// channels, the rate, the bytes a second, the bytes of a sample of every
/// channel, the bits a sample, and no extra bytes.
///
/// AMR's tag is 0x38 and its bits are the entry's 16. Its bytes a second
/// are the track's: ten frames of 32 bytes, 20 ms each, are 1,600 bytes a
/// second. A-law's tag is 6 and mu-law's 7, of 8 bits a sample whatever the
/// entry's sample size. Stereo at 8 kHz is 16,000 bytes a second
#[test]
fn amr_a_law_and_mu_law_entries_hold_a_wave_format_ex() {
    let amr_entry = sound_entry(b"samr", 0, 1, 16, 8000, &[mp4_box(b"damr", &[0; 9])]);
    let frames = (0..10).map(|n| Mp4Sample::new(&[n; 32], 160)).collect();
    let amr = entry_of(Mp4Track::new(1, b"soun", amr_entry, 8000, frames));
    let format = |tag: u16, channels: u16, bytes: u32, block: u16, bits: u16| {
        let fields = [
            &tag.to_le_bytes()[..],
            &channels.to_le_bytes(),
            &8000u32.to_le_bytes(),
            &bytes.to_le_bytes(),
            &block.to_le_bytes(),
            &bits.to_le_bytes(),
            &[0, 0],
        ];
        fields.concat()
    };
    assert_eq!(amr.codec_id, "A_MS/ACM");
    assert_eq!(amr.codec_private, Some(format(0x38, 1, 1600, 2, 16)));

    for (fourcc, tag) in [(b"alaw", 6), (b"ulaw", 7)] {
        let entry = sound_entry(fourcc, 0, 2, 16, 8000, &[]);
        let samples = (0..8).map(|n| Mp4Sample::new(&[n, n], 1)).collect();
        let mut track = Mp4Track::new(1, b"soun", entry, 8000, samples);
        track.constant_size = true;
        let companded = entry_of(track);
        assert_eq!(companded.codec_id, "A_MS/ACM");
        assert_eq!(companded.codec_private, Some(format(tag, 2, 16000, 2, 8)));
        let MediaFacts::Audio(audio) = companded.media else {
            panic!("{:?}", companded.media);
        };
        assert_eq!(audio.bit_depth, Some(8));
    }
}

/// AMR narrowband is one channel at 8 kHz. A 3GPP file leaves the
/// template's values in its entry's channel count and rate, and ffmpeg
/// reads such an entry as mono at 8 kHz (`mov.c:2998-3003`). An entry that
/// states 2 channels, one that states 16 kHz, and one whose rate field is 0
/// in a media timescale of 16 kHz each state one channel at 8 kHz, in the
/// Audio master and in the WAVEFORMATEX. Ten frames of 32 bytes, 20 ms
/// each, are 1,600 bytes a second. The WAVEFORMATEX states the entry's 16
/// bits a sample. An entry that states 0 bits takes 16, as ffmpeg writes
/// it (`riffenc.c`, `ff_put_wav_header`)
#[test]
fn an_amr_entry_states_one_channel_at_8_khz_whatever_its_fields_say() {
    let wave_format_ex = [
        &0x38u16.to_le_bytes()[..],
        &1u16.to_le_bytes(),
        &8000u32.to_le_bytes(),
        &1600u32.to_le_bytes(),
        &2u16.to_le_bytes(),
        &16u16.to_le_bytes(),
        &[0, 0],
    ]
    .concat();
    let damr = mp4_box(b"damr", &[0; 9]);
    let cases = [
        (2, 16, 8000, 8000),
        (1, 16, 16000, 16000),
        (1, 16, 0, 16000),
        (1, 0, 8000, 8000),
    ];
    for (channels, bits, rate, timescale) in cases {
        let entry = sound_entry(
            b"samr",
            0,
            channels,
            bits,
            rate,
            std::slice::from_ref(&damr),
        );
        let frames = (0..10).map(|n| Mp4Sample::new(&[n; 32], timescale / 50));
        let track = Mp4Track::new(1, b"soun", entry, timescale, frames.collect());
        let amr = entry_of(track);

        let case = (channels, bits, rate, timescale);
        assert_eq!(stated(&amr.media), (8000, 1), "{case:?}");
        assert_eq!(
            amr.codec_private.as_ref(),
            Some(&wave_format_ex),
            "{case:?}"
        );
        let written = TrackEntry::from_source(&amr.track_entry_data(1)).unwrap();
        assert_eq!(stated_by_ffmpeg(&written), (8000, 1), "{case:?}");
    }
}

/// The IDs of FlagInterlaced and FieldOrder (RFC 9559, 5.1.4.1.28.1 and
/// 5.1.4.1.28.2)
const FLAG_INTERLACED: u32 = 0x9A;
const FIELD_ORDER: u32 = 0x9D;

/// The FlagInterlaced and the FieldOrder of the Video master of `entry`
fn fields_stated(entry: &MatroskaEntry) -> (Option<u64>, Option<u64>) {
    let written = TrackEntry::from_source(&entry.track_entry_data(1)).unwrap();
    let uint = |id| field(&written, id::VIDEO, id).map(|data| read_uint(data).unwrap());

    (uint(FLAG_INTERLACED), uint(FIELD_ORDER))
}

/// A `fiel` box of `count` fields and of field detail `detail`
fn fiel(count: u8, detail: u8) -> Vec<u8> {
    mp4_box(b"fiel", &[count, detail])
}

/// The order of an MJPEG picture's two fields is in the `fiel` of its
/// entry, and not in its stream. An entry whose `fiel` states two fields
/// states FlagInterlaced 1, and the box's detail as the FieldOrder. Each
/// detail ffmpeg reads (`mov.c`, `mov_read_fiel`) is the FieldOrder value
/// of the same order (RFC 9559, 5.1.4.1.28.2). 1 is top first and 6 bottom
/// first. 9 is bottom first with the top field stored first, and 14 top
/// first with the bottom field stored first. MJPEG under an `mp4v` entry of
/// object type 0x6C takes the rule too.
///
/// An entry of one field, one without a `fiel`, and one of a detail ffmpeg
/// does not know state neither element. ffmpeg states FlagInterlaced 2 of
/// a `fiel` of one field. The other rows' streams state their own fields.
/// A ProRes entry's `fiel` states neither element
#[test]
fn an_mjpeg_entry_states_the_field_order_of_its_fiel() {
    for detail in [1, 6, 9, 14] {
        let jpeg = entry_of(video(visual_entry(b"jpeg", 64, 48, &[fiel(2, detail)])));
        assert_eq!(fields_stated(&jpeg), (Some(1), Some(detail.into())));
        let boxes = [esds(0x6C, None), fiel(2, detail)];
        let mp4v = entry_of(video(visual_entry(b"mp4v", 64, 48, &boxes)));
        assert_eq!(
            (mp4v.codec_id, mp4v.codec_private.as_deref()),
            ("V_MJPEG", None)
        );
        assert_eq!(fields_stated(&mp4v), (Some(1), Some(detail.into())));
    }

    let neither = [
        visual_entry(b"jpeg", 64, 48, &[fiel(1, 0)]),
        // ffmpeg reads one field as a whole picture, whatever the detail
        visual_entry(b"jpeg", 64, 48, &[fiel(1, 6)]),
        visual_entry(b"jpeg", 64, 48, &[]),
        visual_entry(b"jpeg", 64, 48, &[fiel(2, 3)]),
        visual_entry(b"jpeg", 64, 48, &[mp4_box(b"fiel", &[2])]),
        visual_entry(b"apcn", 64, 48, &[fiel(2, 6)]),
    ];
    for (n, entry) in neither.into_iter().enumerate() {
        assert_eq!(fields_stated(&entry_of(video(entry))), (None, None), "{n}");
    }
}

/// An MPEG-4 visual DecoderSpecificInfo of a visual object sequence, then
/// a video object layer whose aspect ratio info's four bits are `info`,
/// followed by the two bytes of an extended ratio. `identified` sets the
/// layer's identifier flag, which a verid and a priority follow
fn vol_of_aspect(identified: bool, info: u8, extended: [u8; 2]) -> Vec<u8> {
    // random_accessible_vol 0, video_object_type_indication 1, and
    // is_object_layer_identifier, each a value and its bits
    let mut fields = vec![(0, 1), (1, 8), (u8::from(identified), 1)];
    if identified {
        fields.extend([(1, 4), (1, 3)]);
    }
    fields.extend([(info, 4), (extended[0], 8), (extended[1], 8)]);
    let (bits, used) = (fields.into_iter()).fold((0u64, 0), |(bits, used), (value, width)| {
        (bits << width | u64::from(value), used + width)
    });

    [
        &[0, 0, 1, 0xB0, 1, 0, 0, 1, 0x20][..],
        &(bits << (64 - used)).to_be_bytes(),
    ]
    .concat()
}

/// mkvmerge shows an MPEG-4 part 2 picture whose `tkhd` states no display
/// size at the pixel aspect ratio of its video object layer
/// (`p_mpeg4_p2.cpp`, `extract_aspect_ratio`). A ratio wider than square
/// widens the picture, and a narrower one heightens it, each to the
/// nearest pixel. 352 by 288 pixels of 128:117 show at 385 by 288, as
/// mkvmerge shows such a picture [measured]. Of 10:11 they show at 352 by
/// 317. A square ratio states no display size. `tkhd`'s size goes first.
/// A layer's identifier and the verid and priority after it come ahead of
/// the ratio
#[test]
fn an_mpeg4_part_2_picture_shows_at_the_pixel_aspect_of_its_video_object_layer() {
    let display = |vol: Vec<u8>, tkhd: Option<(u16, u16)>| {
        let mut track = video(visual_entry(b"mp4v", 352, 288, &[esds(0x20, Some(&vol))]));
        if let Some(size) = tkhd {
            (track.width, track.height) = size;
        }
        match entry_of(track).media {
            MediaFacts::Video(video) => video.display_size,
            other => panic!("{other:?}"),
        }
    };

    let pal = Some((385, 288));
    assert_eq!(display(vol_of_aspect(false, 15, [128, 117]), None), pal);
    assert_eq!(display(vol_of_aspect(true, 15, [128, 117]), None), pal);
    let narrow = Some((352, 317));
    assert_eq!(display(vol_of_aspect(false, 3, [0, 0]), None), narrow);
    assert_eq!(display(vol_of_aspect(false, 1, [0, 0]), None), None);
    let tkhd = display(vol_of_aspect(false, 15, [128, 117]), Some((400, 288)));
    assert_eq!(tkhd, Some((400, 288)));
}

/// An aspect ratio info of 0, which is forbidden, one that is reserved,
/// and an extended ratio of a 0 give no pixel aspect ratio (ISO/IEC
/// 14496-2, table 6-12). mkvmerge states no display size of such a layer
/// (`mpeg4_p2.cpp:163`)
#[test]
fn an_mpeg4_part_2_layer_of_no_ratio_states_no_display_size() {
    for (info, extended) in [(0, [0, 0]), (7, [0, 0]), (15, [0, 5]), (15, [5, 0])] {
        let vol = vol_of_aspect(false, info, extended);
        let track = video(visual_entry(b"mp4v", 352, 288, &[esds(0x20, Some(&vol))]));
        let MediaFacts::Video(video) = entry_of(track).media else {
            panic!("no picture")
        };
        assert_eq!(video.display_size, None, "{info} {extended:?}");
    }
}

/// mkvmerge takes the pixel aspect ratio of the first video object layer
/// of the DecoderSpecificInfo (`mpeg4_p2.cpp:138`). A second layer of
/// another ratio after it changes nothing. 352 by 288 pixels of 128:117
/// show at 385 by 288
#[test]
fn an_mpeg4_part_2_picture_shows_at_the_aspect_of_its_first_video_object_layer() {
    let display = |vol: Vec<u8>| {
        let track = video(visual_entry(b"mp4v", 352, 288, &[esds(0x20, Some(&vol))]));
        match entry_of(track).media {
            MediaFacts::Video(video) => video.display_size,
            other => panic!("{other:?}"),
        }
    };
    // a sequence of two layers, each of an aspect ratio info and the bytes
    // of an extended ratio
    let layers = |first: (u8, [u8; 2]), second: (u8, [u8; 2])| {
        let mut second = vol_of_aspect(false, second.0, second.1)[5..].to_vec();
        // the second layer's start code ends in its number, 1
        second[3] = 0x21;
        [vol_of_aspect(false, first.0, first.1), second].concat()
    };

    let wide = (15, [128, 117]);
    assert_eq!(display(layers(wide, (1, [0, 0]))), Some((385, 288)));
    assert_eq!(display(layers((1, [0, 0]), wide)), None);
}
