//! The entry of a track that an encode writes. The expected entries are
//! made by hand from the inputs, or are the entries the Matroska copy wrote
//! of the same inputs [measured: the Matroska copy, before its removal]

use std::collections::BTreeMap;

use muxkit::ebml::children;
use muxkit::id::{self, Id};
use muxkit::{BlockAdditionMapping, EntryEdits, Language, TrackEntry, TrackFlag};

use super::encoded_entry::{EncodedTrackPlan, bytes_beside_the_encode, encoded_entry};
use crate::spec::Edit;
use crate::testing::{Element, track_entry};

/// The BlockAddIDType of a Dolby Vision configuration record
const DVVC: u64 = 0x6476_7643;

// IDs that no rule of the entry names: a field of a Video master, and one
// of its Colour master
const FLAG_INTERLACED: Id = 0x9A;
const COLOUR: Id = 0x55B0;
const MATRIX_COEFFICIENTS: Id = 0x55B1;

fn entry(number: u64, uid: u64, fields: Vec<Element>) -> TrackEntry {
    TrackEntry::from_source(&track_entry(number, uid, fields).data()).unwrap()
}

/// The plan of a track numbered `number` with UID `uid`, with no edits and
/// no mappings
fn plan(number: u64, uid: u64, derived: bool) -> EncodedTrackPlan<'static> {
    static NO_EDITS: EntryEdits = EntryEdits {
        flags: BTreeMap::new(),
        name: Edit::Keep,
        language: None,
    };

    EncodedTrackPlan {
        number,
        uid,
        derived,
        edits: &NO_EDITS,
        mappings: &[],
        shown_aspect: None,
    }
}

/// What the fed track's entry says of the track, apart from its codec
fn described() -> Vec<Element> {
    vec![
        Element::Data(id::NAME, b"Main".to_vec()),
        Element::Data(id::LANGUAGE, b"ger".to_vec()),
        Element::Data(id::LANGUAGE_BCP47, b"de".to_vec()),
        Element::uint(id::FLAG_DEFAULT, 1),
        Element::uint(id::FLAG_COMMENTARY, 1),
    ]
}

/// The fed track: `described`, as TrueHD
fn fed_truehd() -> TrackEntry {
    let codec = Element::Data(id::CODEC_ID, b"A_TRUEHD".to_vec());

    entry(2, 102, [described(), vec![codec]].concat())
}

/// The codec fields of an AC-3 entry. ffmpeg writes a BitDepth
fn ac3_fields(depth: bool) -> Vec<Element> {
    let depth = depth.then(|| Element::uint(id::BIT_DEPTH, 32));
    let audio = [Element::uint(id::CHANNELS, 6)].into_iter().chain(depth);
    vec![
        Element::uint(id::FLAG_LACING, 0),
        Element::Data(id::CODEC_ID, b"A_AC3".to_vec()),
        Element::uint(id::CODEC_DELAY, 5_804_989),
        Element::uint(id::TRACK_TYPE, 2),
        Element::uint(id::DEFAULT_DURATION, 32_000_000),
        Element::Master(id::AUDIO, audio.collect()),
    ]
}

/// The entry ffmpeg writes for the only track of an encoded stream: a UID
/// and a language of its own, the default flag off, then `codec`
fn ffmpeg_entry(codec: Vec<Element>) -> TrackEntry {
    let own = vec![
        Element::Data(id::LANGUAGE, b"und".to_vec()),
        Element::uint(id::FLAG_DEFAULT, 0),
    ];

    entry(1, 999, [own, codec].concat())
}

/// A track that takes the fed track's place has ffmpeg's codec fields, less
/// the BitDepth of a lossy codec, and the fed track's name, languages and
/// flags. ffmpeg's own language and flag are left out
#[test]
fn a_track_in_the_fed_tracks_place_has_ffmpegs_codec_fields_and_the_fed_tracks_description() {
    let written = encoded_entry(
        &fed_truehd(),
        &ffmpeg_entry(ac3_fields(true)),
        plan(2, 102, false),
    );

    let expected = track_entry(2, 102, [described(), ac3_fields(false)].concat());
    assert_eq!(written.unwrap().data(), expected.data());
}

/// A track that the output keeps beside the fed track is no default track
/// and has no name. It keeps the fed track's languages and other flags
#[test]
fn a_derived_track_is_no_default_track_and_has_no_name() {
    let written = encoded_entry(
        &fed_truehd(),
        &ffmpeg_entry(ac3_fields(true)),
        plan(3, 7, true),
    );

    let own = vec![
        Element::Data(id::LANGUAGE, b"ger".to_vec()),
        Element::Data(id::LANGUAGE_BCP47, b"de".to_vec()),
        Element::uint(id::FLAG_COMMENTARY, 1),
        Element::uint(id::FLAG_DEFAULT, 0),
    ];
    let expected = track_entry(3, 7, [own, ac3_fields(false)].concat());
    assert_eq!(written.unwrap().data(), expected.data());
}

/// A FLAC track keeps the BitDepth ffmpeg writes, and its CodecPrivate as
/// ffmpeg writes it. Its totals are written into it later
#[test]
fn a_flac_track_keeps_its_bit_depth() {
    let mut private = b"fLaC".to_vec();
    private.extend([0x80, 0x00, 0x00, 0x22]);
    private.extend([0; 34]);
    let audio = vec![
        Element::uint(id::CHANNELS, 2),
        Element::uint(id::BIT_DEPTH, 24),
    ];
    let flac_fields = vec![
        Element::Data(id::CODEC_ID, b"A_FLAC".to_vec()),
        Element::Master(id::AUDIO, audio),
        Element::Data(id::CODEC_PRIVATE, private),
    ];

    let fed = entry(1, 101, Vec::new());
    let written = encoded_entry(
        &fed,
        &ffmpeg_entry(flac_fields.clone()),
        plan(1, 101, false),
    );

    assert_eq!(
        written.unwrap().data(),
        track_entry(1, 101, flac_fields).data()
    );
}

/// The plan's edits take the place of the fields they set, after the fed
/// track's fields that stay and ahead of ffmpeg's codec fields. An edit
/// that sets the default flag of a derived track stands
#[test]
fn the_edits_follow_the_fed_tracks_fields_that_stay() {
    let fed = entry(
        2,
        102,
        vec![
            Element::Data(id::NAME, b"Main".to_vec()),
            Element::Data(id::LANGUAGE, b"ger".to_vec()),
            Element::uint(id::FLAG_DEFAULT, 1),
            Element::uint(id::FLAG_COMMENTARY, 1),
        ],
    );
    let encoded = ffmpeg_entry(vec![
        Element::Data(id::CODEC_ID, b"A_AC3".to_vec()),
        Element::uint(id::TRACK_TYPE, 2),
    ]);
    let edits = EntryEdits {
        flags: BTreeMap::from([(TrackFlag::Default, true)]),
        name: Edit::Set("Commentary".to_owned()),
        language: Some(Language {
            iso_639_2: "fre".to_owned(),
            bcp47: "fr".to_owned(),
        }),
    };
    let plan = EncodedTrackPlan {
        edits: &edits,
        ..plan(3, 7, true)
    };

    let written = encoded_entry(&fed, &encoded, plan).unwrap();
    let fields = fields_of(written.data());
    assert_eq!(
        fields[2..],
        [
            (id::FLAG_COMMENTARY, vec![1]),
            (id::FLAG_DEFAULT, vec![1]),
            (id::NAME, b"Commentary".to_vec()),
            (id::LANGUAGE, b"fre".to_vec()),
            (id::LANGUAGE_BCP47, b"fr".to_vec()),
            (id::CODEC_ID, b"A_AC3".to_vec()),
            (id::TRACK_TYPE, vec![2]),
        ]
    );
}

/// The ID and the data of each field of `entry`, the data of a TrackEntry
fn fields_of(entry: &[u8]) -> Vec<(Id, Vec<u8>)> {
    let fields = children(entry).unwrap();

    fields
        .iter()
        .map(|field| (field.header.id, field.data.to_vec()))
        .collect()
}

/// The data of the Video master of the encoded track of a fed track whose
/// Video master has `fed_fields`, where ffmpeg's has `encoded_fields`
fn video_master(fed_fields: Vec<Element>, encoded_fields: Vec<Element>) -> Vec<u8> {
    let video = |fields| {
        vec![
            Element::uint(id::TRACK_TYPE, 1),
            Element::Master(id::VIDEO, fields),
        ]
    };
    let fed = entry(1, 101, video(fed_fields));
    let encoded = entry(1, 999, video(encoded_fields));
    let written = encoded_entry(&fed, &encoded, plan(1, 101, false)).unwrap();

    written.child(id::VIDEO).unwrap().to_vec()
}

fn colour(matrix: u64) -> Element {
    Element::Master(COLOUR, vec![Element::uint(MATRIX_COEFFICIENTS, matrix)])
}

/// A CRC-32 of the fed track's Video master is no CRC-32 of the master
/// the encoded track gets, whose fields are others. The encoded track's
/// master holds none
#[test]
fn a_crc_32_of_the_fed_video_master_is_left_out() {
    let fed = vec![
        Element::Data(id::CRC_32, vec![1, 2, 3, 4]),
        Element::uint(id::PIXEL_WIDTH, 64),
        Element::uint(id::PIXEL_HEIGHT, 64),
        colour(1),
    ];
    let encoded = vec![
        Element::uint(id::PIXEL_WIDTH, 64),
        Element::uint(id::PIXEL_HEIGHT, 64),
    ];

    let written = video_master(fed, encoded);
    let ids: Vec<Id> = (children(&written).unwrap().iter())
        .map(|field| field.header.id)
        .collect();
    assert_eq!(ids, [id::PIXEL_WIDTH, id::PIXEL_HEIGHT, COLOUR]);
}

/// The data of the Video master of an encoded track whose plan shows it at
/// `shown_aspect`, of a fed track whose Video master has `fed_fields`,
/// where ffmpeg's has `encoded_fields`
fn video_master_shown_at(
    fed_fields: Vec<Element>,
    encoded_fields: Vec<Element>,
    shown_aspect: (u64, u64),
) -> Vec<u8> {
    let video = |fields| {
        vec![
            Element::uint(id::TRACK_TYPE, 1),
            Element::Master(id::VIDEO, fields),
        ]
    };
    let fed = entry(1, 101, video(fed_fields));
    let encoded = entry(1, 999, video(encoded_fields));
    let plan = EncodedTrackPlan {
        shown_aspect: Some(shown_aspect),
        ..plan(1, 101, false)
    };
    let written = encoded_entry(&fed, &encoded, plan).unwrap();

    written.child(id::VIDEO).unwrap().to_vec()
}

/// The plan shows an MP4 file's encoded picture at the aspect the probe
/// gives it. A fed entry without a display size shows it at its pixels',
/// so the picture is shown at the plan's aspect, an aspect ratio. A fed
/// display size that shows the plan's
/// aspect stays as the fed entry stores it, a whole pixel off or not
#[test]
fn an_mp4_files_picture_is_shown_at_the_aspect_the_plan_gives_it() {
    let pixels = || {
        vec![
            Element::uint(id::PIXEL_WIDTH, 320),
            Element::uint(id::PIXEL_HEIGHT, 240),
        ]
    };
    let aspect_ratio = [
        pixels(),
        vec![
            Element::uint(id::DISPLAY_WIDTH, 16),
            Element::uint(id::DISPLAY_HEIGHT, 9),
            Element::uint(id::DISPLAY_UNIT, 3),
        ],
    ]
    .concat();
    let written = video_master_shown_at(pixels(), pixels(), (16, 9));
    assert_eq!(written, Element::Master(id::VIDEO, aspect_ratio).data());

    // 427 by 240 is 16:9 to a whole pixel
    let shown = [
        pixels(),
        vec![
            Element::uint(id::DISPLAY_WIDTH, 427),
            Element::uint(id::DISPLAY_HEIGHT, 240),
        ],
    ]
    .concat();
    let written = video_master_shown_at(shown.clone(), pixels(), (16, 9));
    assert_eq!(written, Element::Master(id::VIDEO, shown).data());
}

/// A picture shown at the shape of its own pixels states no display size,
/// as ffmpeg's encode of square pixels states none. A picture of 128 by 64
/// scaled to 64 by 32 is shown at 2:1, and one cropped to 128 by 48 at 8:3.
/// A shape other than the pixels' is stated as an aspect ratio
#[test]
fn a_picture_shown_at_its_pixels_shape_states_no_display_size() {
    let size = |width, height| {
        vec![
            Element::uint(id::PIXEL_WIDTH, width),
            Element::uint(id::PIXEL_HEIGHT, height),
        ]
    };
    for ((width, height), shown) in [((64, 32), (2, 1)), ((128, 48), (8, 3))] {
        let written = video_master_shown_at(size(128, 64), size(width, height), shown);
        let pixels = Element::Master(id::VIDEO, size(width, height));
        assert_eq!(written, pixels.data(), "{width} by {height}");
    }

    let written = video_master_shown_at(size(128, 64), size(64, 32), (5, 2));
    let wider = [
        size(64, 32),
        vec![
            Element::uint(id::DISPLAY_WIDTH, 5),
            Element::uint(id::DISPLAY_HEIGHT, 2),
            Element::uint(id::DISPLAY_UNIT, 3),
        ],
    ]
    .concat();
    assert_eq!(written, Element::Master(id::VIDEO, wider).data());
}

/// The room the head keeps beside ffmpeg's own fields holds what the entry
/// takes besides them. Each case makes one kind of field longer than the 8
/// KiB the head keeps for ffmpeg's entry of a picture: the fed track's
/// name, its language, a field of its Video master, a name and a language
/// the plan sets, and the carry's mappings
#[test]
fn the_room_beside_the_encode_holds_each_field_the_entry_takes() {
    let long = "x".repeat(9000);
    let long_tag = format!("en-x{}", "-abcdefgh".repeat(1000));
    let video = |more: Vec<Element>| {
        let fields = [
            vec![
                Element::uint(id::PIXEL_WIDTH, 64),
                Element::uint(id::PIXEL_HEIGHT, 64),
            ],
            more,
        ]
        .concat();
        vec![
            Element::uint(id::TRACK_TYPE, 1),
            Element::Master(id::VIDEO, fields),
        ]
    };
    let encoded = entry(1, 999, video(Vec::new()));
    let projection = Element::Master(id::PROJECTION, vec![Element::Data(0x7672, vec![7; 9000])]);
    let mapping = BlockAdditionMapping {
        id_value: None,
        name: Some("Dolby Vision configuration".to_owned()),
        id_type: DVVC,
        extra_data: vec![8, 1],
    };
    let mappings = vec![mapping; 300];
    let named = EntryEdits {
        name: Edit::Set(long.clone()),
        ..EntryEdits::default()
    };
    let languaged = EntryEdits {
        language: Some(Language {
            iso_639_2: "eng".to_owned(),
            bcp47: long_tag.clone(),
        }),
        ..EntryEdits::default()
    };

    let plain = video(Vec::new());
    let cases = [
        (
            "the fed name",
            [
                video(Vec::new()),
                vec![Element::Data(id::NAME, long.clone().into_bytes())],
            ]
            .concat(),
            EntryEdits::default(),
            Vec::new(),
        ),
        (
            "the fed language",
            [
                video(Vec::new()),
                vec![Element::Data(
                    id::LANGUAGE_BCP47,
                    long_tag.clone().into_bytes(),
                )],
            ]
            .concat(),
            EntryEdits::default(),
            Vec::new(),
        ),
        (
            "the fed Video master",
            video(vec![projection]),
            EntryEdits::default(),
            Vec::new(),
        ),
        ("the plan's name", plain.clone(), named, Vec::new()),
        ("the plan's language", plain.clone(), languaged, Vec::new()),
        (
            "the carry's mappings",
            plain,
            EntryEdits::default(),
            mappings,
        ),
    ];
    for (case, fed_fields, edits, mappings) in cases {
        let fed = entry(1, 101, fed_fields);
        let plan = EncodedTrackPlan {
            edits: &edits,
            mappings: &mappings,
            ..plan(1, 101, false)
        };
        let written = encoded_entry(&fed, &encoded, plan).unwrap();
        let beside = bytes_beside_the_encode(&fed, &edits, &mappings).unwrap();
        let room = encoded.data().len() as u64 + beside;
        assert!(written.data().len() as u64 <= room, "{case}");
        assert!(beside > 8 * 1024, "{case}: {beside}");
    }
}

/// A picture of ffmpeg's size other than the fed track's takes ffmpeg's
/// display size, which may be an aspect ratio. It keeps the fed track's
/// other Video fields, its colour among them
#[test]
fn a_cropped_picture_gets_ffmpegs_size_and_shape_and_the_fed_tracks_colour() {
    // 1440 by 1080 pixels shown as 1920 by 1080, then 140 rows cut off
    // the top and the bottom
    let fed = vec![
        Element::uint(id::PIXEL_WIDTH, 1440),
        Element::uint(id::PIXEL_HEIGHT, 1080),
        Element::uint(id::DISPLAY_WIDTH, 1920),
        Element::uint(id::DISPLAY_HEIGHT, 1080),
        Element::uint(FLAG_INTERLACED, 2),
        colour(9),
    ];
    let aspect = [
        Element::uint(id::DISPLAY_WIDTH, 12),
        Element::uint(id::DISPLAY_HEIGHT, 5),
        Element::uint(id::DISPLAY_UNIT, 3),
    ];
    let encoded = [
        vec![
            Element::uint(id::PIXEL_WIDTH, 1440),
            Element::uint(id::PIXEL_HEIGHT, 800),
            colour(1),
        ],
        aspect.to_vec(),
    ]
    .concat();

    let expected = [
        vec![
            Element::uint(id::PIXEL_WIDTH, 1440),
            Element::uint(id::PIXEL_HEIGHT, 800),
        ],
        aspect.to_vec(),
        vec![Element::uint(FLAG_INTERLACED, 2), colour(9)],
    ]
    .concat();
    assert_eq!(
        video_master(fed, encoded),
        Element::Master(id::VIDEO, expected).data()
    );
}

/// The fed track's PixelCrop fields go, since ffmpeg took the crop off the
/// picture it encoded
#[test]
fn a_container_crop_is_left_out() {
    let fed = vec![
        Element::uint(id::PIXEL_WIDTH, 1920),
        Element::uint(id::PIXEL_HEIGHT, 1080),
        Element::uint(id::PIXEL_CROP_TOP, 140),
        Element::uint(id::PIXEL_CROP_BOTTOM, 140),
        Element::uint(id::DISPLAY_WIDTH, 1920),
        Element::uint(id::DISPLAY_HEIGHT, 800),
    ];
    // ffmpeg writes no display size for square pixels
    let encoded = vec![
        Element::uint(id::PIXEL_WIDTH, 1920),
        Element::uint(id::PIXEL_HEIGHT, 800),
    ];

    assert_eq!(
        video_master(fed, encoded.clone()),
        Element::Master(id::VIDEO, encoded).data()
    );
}

/// A fed track that crops its picture lends no display size, though the
/// encode's picture has the fed track's pixel size. The fed display size
/// is the size of the cropped picture
#[test]
fn a_fed_track_that_crops_lends_no_display_size() {
    let fed = vec![
        Element::uint(id::PIXEL_WIDTH, 1920),
        Element::uint(id::PIXEL_HEIGHT, 1080),
        Element::uint(id::PIXEL_CROP_TOP, 140),
        Element::uint(id::PIXEL_CROP_BOTTOM, 140),
        Element::uint(id::DISPLAY_WIDTH, 1920),
        Element::uint(id::DISPLAY_HEIGHT, 800),
    ];
    let encoded = vec![
        Element::uint(id::PIXEL_WIDTH, 1920),
        Element::uint(id::PIXEL_HEIGHT, 1080),
    ];

    assert_eq!(
        video_master(fed, encoded.clone()),
        Element::Master(id::VIDEO, encoded).data()
    );
}

/// A picture of the fed track's size, which the fed track does not crop,
/// keeps the fed track's display size. A PixelCrop of 0 crops nothing
#[test]
fn a_picture_that_keeps_its_size_keeps_the_fed_tracks_display_size() {
    let fed = vec![
        Element::uint(id::PIXEL_WIDTH, 1440),
        Element::uint(id::PIXEL_HEIGHT, 1080),
        Element::uint(id::PIXEL_CROP_TOP, 0),
        Element::uint(id::DISPLAY_WIDTH, 1920),
        Element::uint(id::DISPLAY_HEIGHT, 1080),
    ];
    let encoded = vec![
        Element::uint(id::PIXEL_WIDTH, 1440),
        Element::uint(id::PIXEL_HEIGHT, 1080),
        Element::uint(id::DISPLAY_WIDTH, 4),
        Element::uint(id::DISPLAY_HEIGHT, 3),
        Element::uint(id::DISPLAY_UNIT, 3),
    ];

    let expected = vec![
        Element::uint(id::PIXEL_WIDTH, 1440),
        Element::uint(id::PIXEL_HEIGHT, 1080),
        Element::uint(id::DISPLAY_WIDTH, 1920),
        Element::uint(id::DISPLAY_HEIGHT, 1080),
    ];
    assert_eq!(
        video_master(fed, encoded),
        Element::Master(id::VIDEO, expected).data()
    );
}

/// A video track takes the plan's mappings, after every other field. The
/// fed track's mappings describe the fed track's stream, and go
#[test]
fn a_video_track_takes_the_plans_mappings_and_none_of_the_fed_tracks() {
    let record = Element::Master(
        id::BLOCK_ADDITION_MAPPING,
        vec![
            Element::uint(id::BLOCK_ADD_ID_TYPE, DVVC),
            Element::Data(id::BLOCK_ADD_ID_EXTRA_DATA, vec![7]),
        ],
    );
    let fed = entry(
        1,
        101,
        vec![
            Element::uint(id::TRACK_TYPE, 1),
            Element::Data(id::NAME, b"Film".to_vec()),
            record,
        ],
    );
    // x265 writes its settings into the CodecPrivate
    let encoded = entry(
        1,
        999,
        vec![
            Element::Data(id::CODEC_ID, b"V_MPEGH/ISO/HEVC".to_vec()),
            Element::uint(id::TRACK_TYPE, 1),
            Element::Data(id::CODEC_PRIVATE, vec![0x5A; 3000]),
        ],
    );
    let carried = [BlockAdditionMapping {
        id_value: None,
        name: None,
        id_type: DVVC,
        extra_data: vec![8, 1],
    }];
    let plan = EncodedTrackPlan {
        mappings: &carried,
        ..plan(1, 101, false)
    };

    let written = encoded_entry(&fed, &encoded, plan).unwrap();
    let fields = fields_of(written.data());
    let ids: Vec<Id> = fields.iter().map(|(id, _)| *id).collect();
    let expected = [
        id::TRACK_NUMBER,
        id::TRACK_UID,
        id::NAME,
        id::CODEC_ID,
        id::TRACK_TYPE,
        id::CODEC_PRIVATE,
        id::BLOCK_ADDITION_MAPPING,
    ];
    assert_eq!(ids, expected);
    assert_eq!(fields[5].1.len(), 3000);
    let mapping = fields_of(&fields[6].1);
    assert_eq!(mapping[1], (id::BLOCK_ADD_ID_EXTRA_DATA, vec![8, 1]));
}

/// The bytes `hex` spells, two digits a byte
fn unhex(hex: &str) -> Vec<u8> {
    (0..hex.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&hex[at..at + 2], 16).unwrap())
        .collect()
}

/// The entry of each shape holds the fields the Matroska copy wrote of the
/// same inputs, in their order [measured: the Matroska copy, before its
/// removal]: a track in the fed track's place with edits that set, clear
/// and keep fields, a derived track whose edit keeps it no default track,
/// Opus with its delays, and a cropped picture with its colour and a
/// carry's mapping. The copy left FlagEnabled out. The encoded track keeps
/// the fed track's, as its plain remux keeps it
#[test]
fn each_entry_holds_the_fields_measured_of_its_inputs() {
    let opus = vec![
        Element::Data(id::LANGUAGE, b"und".to_vec()),
        Element::uint(id::FLAG_LACING, 0),
        Element::Data(id::CODEC_ID, b"A_OPUS".to_vec()),
        Element::Data(id::CODEC_PRIVATE, b"OpusHead".to_vec()),
        Element::uint(id::CODEC_DELAY, 6_500_000),
        Element::uint(id::SEEK_PRE_ROLL, 80_000_000),
        Element::uint(id::TRACK_TYPE, 2),
        Element::Master(
            id::AUDIO,
            vec![
                Element::uint(id::CHANNELS, 2),
                Element::uint(id::BIT_DEPTH, 32),
            ],
        ),
    ];
    let sound = [
        described(),
        vec![
            Element::uint(id::FLAG_FORCED, 1),
            Element::uint(id::FLAG_ENABLED, 0),
            Element::Data(id::CODEC_ID, b"A_DTS".to_vec()),
            Element::uint(id::TRACK_TYPE, 2),
        ],
    ]
    .concat();
    let edits = EntryEdits {
        flags: BTreeMap::from([(TrackFlag::Forced, false), (TrackFlag::Original, true)]),
        name: Edit::Clear,
        language: None,
    };
    let derived_edits = EntryEdits {
        flags: BTreeMap::from([(TrackFlag::Default, false)]),
        name: Edit::Set("Stereo".to_owned()),
        language: Some(Language {
            iso_639_2: "eng".to_owned(),
            bcp47: "en".to_owned(),
        }),
    };
    let picture = vec![
        Element::uint(id::TRACK_TYPE, 1),
        Element::Data(id::CODEC_ID, b"V_MPEGH/ISO/HEVC".to_vec()),
        Element::Master(
            id::VIDEO,
            vec![
                Element::uint(id::PIXEL_WIDTH, 1920),
                Element::uint(id::PIXEL_HEIGHT, 1080),
                Element::uint(id::PIXEL_CROP_LEFT, 240),
                Element::uint(id::PIXEL_CROP_RIGHT, 240),
                colour(9),
            ],
        ),
    ];
    let encoded_picture = vec![
        Element::Data(id::CODEC_ID, b"V_MPEGH/ISO/HEVC".to_vec()),
        Element::uint(id::TRACK_TYPE, 1),
        Element::uint(id::DEFAULT_DURATION, 41_708_333),
        Element::Master(
            id::VIDEO,
            vec![
                Element::uint(id::PIXEL_WIDTH, 1440),
                Element::uint(id::PIXEL_HEIGHT, 1080),
            ],
        ),
        Element::Data(id::CODEC_PRIVATE, vec![1, 2, 3]),
    ];
    let carried = vec![BlockAdditionMapping {
        id_value: None,
        name: Some("Dolby Vision configuration".to_owned()),
        id_type: DVVC,
        extra_data: vec![8, 1],
    }];

    // the fields of the entry of each shape, but its FlagEnabled, each as
    // its ID and the hex of its data
    let in_place = [
        (id::TRACK_NUMBER, "01"),
        (id::TRACK_UID, "65"),
        (id::LANGUAGE, "676572"),
        (id::LANGUAGE_BCP47, "6465"),
        (id::FLAG_DEFAULT, "01"),
        (id::FLAG_COMMENTARY, "01"),
        (id::FLAG_FORCED, "00"),
        (id::FLAG_ORIGINAL, "01"),
        (id::FLAG_LACING, "00"),
        (id::CODEC_ID, "415f4f505553"),
        (id::CODEC_PRIVATE, "4f70757348656164"),
        (id::CODEC_DELAY, "632ea0"),
        (id::SEEK_PRE_ROLL, "04c4b400"),
        (id::TRACK_TYPE, "02"),
        (id::AUDIO, "9f8102"),
    ];
    // a derived track's UID is the plan's
    let beside = [
        (id::TRACK_NUMBER, "01"),
        (id::TRACK_UID, "07"),
        (id::FLAG_COMMENTARY, "01"),
        (id::FLAG_FORCED, "01"),
        (id::FLAG_DEFAULT, "00"),
        (id::NAME, "53746572656f"),
        (id::LANGUAGE, "656e67"),
        (id::LANGUAGE_BCP47, "656e"),
        (id::FLAG_LACING, "00"),
        (id::CODEC_ID, "415f4f505553"),
        (id::CODEC_PRIVATE, "4f70757348656164"),
        (id::CODEC_DELAY, "632ea0"),
        (id::SEEK_PRE_ROLL, "04c4b400"),
        (id::TRACK_TYPE, "02"),
        (id::AUDIO, "9f8102"),
    ];
    let cropped = [
        (id::TRACK_NUMBER, "01"),
        (id::TRACK_UID, "65"),
        (id::CODEC_ID, "565f4d504547482f49534f2f48455643"),
        (id::TRACK_TYPE, "01"),
        (id::DEFAULT_DURATION, "027c6b2d"),
        (id::VIDEO, "b08205a0ba82043855b08455b18109"),
        (id::CODEC_PRIVATE, "010203"),
        (
            id::BLOCK_ADDITION_MAPPING,
            "41a49a446f6c627920566973696f6e20636f6e66696775726174696f6e41e7846476764341ed820801",
        ),
    ];

    // the fed track's fields, ffmpeg's, the edits, whether the track is
    // derived, the mappings, and the fields the entry holds
    let shapes = [
        (
            sound.clone(),
            opus.clone(),
            edits,
            false,
            Vec::new(),
            &in_place[..],
        ),
        (sound, opus, derived_edits, true, Vec::new(), &beside[..]),
        (
            picture,
            encoded_picture,
            EntryEdits::default(),
            false,
            carried,
            &cropped[..],
        ),
    ];
    for (fed_fields, encoded_fields, edits, derived, mappings, measured) in shapes {
        let uid = if derived { 7 } else { 101 };
        let plan = EncodedTrackPlan {
            number: 1,
            uid,
            derived,
            edits: &edits,
            mappings: &mappings,
            shown_aspect: None,
        };
        let fed = entry(1, 101, fed_fields);
        let encoded = entry(1, 999, encoded_fields);
        let written = encoded_entry(&fed, &encoded, plan).unwrap();
        let written = fields_of(written.data());
        let enabled = |fields: &[(Id, Vec<u8>)]| {
            let flag = fields.iter().find(|(id, _)| *id == id::FLAG_ENABLED);
            flag.map(|(_, value)| value.clone())
        };
        let but_enabled = written.iter().filter(|(id, _)| *id != id::FLAG_ENABLED);
        let but_enabled: Vec<(Id, Vec<u8>)> = but_enabled.cloned().collect();
        let measured: Vec<(Id, Vec<u8>)> = (measured.iter())
            .map(|&(id, hex)| (id, unhex(hex)))
            .collect();
        assert_eq!(but_enabled, measured, "derived: {derived}");
        let of_fed = enabled(&fields_of(fed.data()));
        assert_eq!(enabled(&written), of_fed, "derived: {derived}");
    }
}
