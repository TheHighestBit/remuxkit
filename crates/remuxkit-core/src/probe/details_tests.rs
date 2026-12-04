use std::sync::Arc;

use super::details::{
    ComparedRow, Field, FieldValue, LineKind, Section, SectionBody, TrackDetails,
};
use super::{
    BitstreamInfo, CodedHeaders, ColorInfo, ContainerInfo, FfprobeValue, Hdr10Info, Track,
    TrackHeader,
};
use crate::testing;

fn field(depth: usize, name: &str, value: FieldValue) -> Field {
    Field {
        depth,
        name: name.to_owned(),
        value,
    }
}

fn text(value: &str) -> FieldValue {
    FieldValue::Text(value.to_owned())
}

/// The section of `details` titled `title`
fn section<'a>(details: &'a TrackDetails, title: &str) -> &'a SectionBody {
    let found = details.sections.iter().find(|s| s.title == title);
    &found.unwrap_or_else(|| panic!("no section {title}")).body
}

#[test]
fn the_text_form_lines_up_each_sections_values_past_its_names() {
    let details = TrackDetails {
        sections: vec![
            Section {
                title: "TRACK",
                body: SectionBody::Fields(vec![
                    field(0, "index", text("0")),
                    field(0, "title", FieldValue::Unknown),
                    field(0, "tags", FieldValue::Group),
                    field(1, "BPS", text("100")),
                ]),
            },
            Section {
                title: "COLOUR",
                body: SectionBody::Compared {
                    sources: &["entry", "stream"],
                    rows: vec![
                        ComparedRow {
                            name: "primaries",
                            values: vec![Some("bt709 (1)".to_owned()), Some("bt2020".to_owned())],
                            differs: true,
                        },
                        ComparedRow {
                            name: "range",
                            values: vec![None, Some("tv".to_owned())],
                            differs: false,
                        },
                    ],
                },
            },
            Section {
                title: "WARNINGS",
                body: SectionBody::Notes(vec!["a warning".to_owned()]),
            },
        ],
    };

    let expected = "\
TRACK
  index  0
  title  —
  tags
    BPS  100

COLOUR       entry      stream
  primaries  bt709 (1)  bt2020  differs
  range      —          tv

WARNINGS
  a warning
";
    assert_eq!(details.to_string(), expected);
    let kinds: Vec<LineKind> = details
        .text_lines()
        .into_iter()
        .map(|(kind, _)| kind)
        .collect();
    assert_eq!(kinds[0], LineKind::Heading);
    assert_eq!(kinds[7], LineKind::Differs);
    assert_eq!(kinds[11], LineKind::Note);
}

#[test]
fn the_colour_rows_name_the_entrys_codes_and_compare_the_sources() {
    let Track::Video(mut video) = testing::video(0) else {
        unreachable!()
    };
    let named = |name: &str| Some(name.to_owned());
    video.header = Some(TrackHeader {
        color_primaries: Some(9),
        color_transfer_characteristics: Some(2),
        color_range: Some(1),
        chroma_siting: Some((1, 2)),
        // 0 is the value for unknown
        max_content_light: Some(0),
        ..TrackHeader::default()
    });
    video.coded = Some(CodedHeaders {
        primaries: Some(1),
        full_range: Some(false),
        chroma_location: Some("topleft"),
        hdr10: Some(Hdr10Info {
            max_cll: Some(1000),
            ..Hdr10Info::default()
        }),
        ..CodedHeaders::default()
    });
    video.color = ColorInfo {
        primaries: named("bt709"),
        transfer: named("bt709"),
        matrix: None,
        range: named("tv"),
    };
    video.chroma_location = named("left");
    video.bitstream = Some(BitstreamInfo {
        color: ColorInfo {
            matrix: named("unknown"),
            ..video.color.clone()
        },
        chroma_location: named("topleft"),
        ..BitstreamInfo::default()
    });

    let details = TrackDetails::of(&Track::Video(video), &ContainerInfo::default());
    let SectionBody::Compared { rows, .. } = section(&details, "COLOUR") else {
        panic!("COLOUR compares its sources")
    };
    let row = |name: &str| {
        let row = rows.iter().find(|row| row.name == name).unwrap();
        let values: Vec<Option<&str>> = row.values.iter().map(Option::as_deref).collect();
        (values, row.differs)
    };
    assert_eq!(
        row("primaries"),
        (
            vec![
                Some("bt2020 (9)"),
                Some("bt709"),
                Some("bt709 (1)"),
                Some("bt709")
            ],
            true
        )
    );
    assert_eq!(
        row("transfer"),
        (
            vec![Some("unknown (2)"), Some("bt709"), None, Some("bt709")],
            false
        ),
        "an unspecified value disagrees with none"
    );
    assert_eq!(
        row("matrix"),
        (vec![None, None, None, Some("unknown")], false)
    );
    assert_eq!(
        row("range"),
        (
            vec![Some("tv (1)"), Some("tv"), Some("tv"), Some("tv")],
            false
        )
    );
    assert_eq!(
        row("chroma siting"),
        (
            vec![
                Some("left (1,2)"),
                Some("left"),
                Some("topleft"),
                Some("topleft")
            ],
            true
        )
    );

    let SectionBody::Compared { rows, .. } = section(&details, "STATIC HDR10") else {
        panic!("STATIC HDR10 compares its sources")
    };
    let max_cll = &rows[0];
    assert_eq!(
        (max_cll.values.as_slice(), max_cll.differs),
        (
            &[Some("0".to_owned()), None, Some("1000".to_owned()), None][..],
            false
        ),
        "a light level of 0 is unknown"
    );
}

#[test]
fn ffprobes_members_show_in_its_order_with_side_data_named_by_its_type() {
    // ffprobe repeats a key for each value of a list in HDR10+ metadata
    let printed = r#"{
        "index": 0,
        "codec_name": "hevc",
        "disposition": {"default": 1},
        "tags": {"BPS": "100"},
        "side_data_list": [
            {"side_data_type": "Content light level metadata", "max_content": 1000},
            {"crop_top": 8, "maxscl": 10, "maxscl": 20}
        ],
        "view_ids_available": [],
        "pair": [1, 2]
    }"#;
    let Ok(FfprobeValue::Object(members)) = serde_json::from_str(printed) else {
        panic!("an object")
    };
    let Track::Video(mut video) = testing::video(0) else {
        unreachable!()
    };
    video.common.ffprobe = Some(Arc::new(members));

    let details = TrackDetails::of(&Track::Video(video), &ContainerInfo::default());
    let SectionBody::Fields(fields) = section(&details, "FFPROBE STREAM") else {
        panic!("ffprobe's stream is a list of fields")
    };
    assert_eq!(
        fields,
        &[
            field(0, "index", text("0")),
            field(0, "codec_name", text("hevc")),
            field(0, "disposition", FieldValue::Group),
            field(1, "default", text("1")),
            field(0, "tags", FieldValue::Group),
            field(1, "BPS", text("100")),
            field(0, "side_data_list", FieldValue::Group),
            field(1, "Content light level metadata", FieldValue::Group),
            field(2, "max_content", text("1000")),
            field(1, "1", FieldValue::Group),
            field(2, "crop_top", text("8")),
            field(2, "maxscl", text("10")),
            field(2, "maxscl", text("20")),
            field(0, "view_ids_available", text("none")),
            field(0, "pair", text("1, 2")),
        ]
    );
    assert!(
        !details
            .sections
            .iter()
            .any(|s| s.title == "FFPROBE FIRST FRAME"),
        "no frame was read"
    );
}

#[test]
fn a_dolby_vision_tracks_details() {
    let info = testing::fixture("green-mile");
    let details = TrackDetails::of(&info.tracks[0], &info.container);
    insta::assert_snapshot!("green-mile-video", details.to_string());
}

#[test]
fn every_kind_of_tracks_details() {
    let info = testing::fixture("expanse-s02e01");
    let all: Vec<String> = (info.tracks.iter())
        .map(|track| TrackDetails::of(track, &info.container).to_string())
        .collect();
    insta::assert_snapshot!("expanse-s02e01-tracks", all.join("\n----\n\n"));
}

/// An MP4 track names its track ID, and the reader's answers
#[test]
fn an_mp4_tracks_details_show_what_the_reader_says() {
    use super::{MkvmergeMislabel, Mp4Answer, Mp4Facts, Mp4Refusal};

    let mut track = testing::audio(1);
    let common = track.common_mut().unwrap();
    common.number = Some(3);
    let not_video = Mp4Answer::Refused(Mp4Refusal::NotHevcOrAv1);
    common.mp4 = Some(Mp4Facts {
        start_nanos: Some(-21_333_333),
        first_block_nanos: Some(-21_333_333),
        end_nanos: Some(4_000_000_000),
        timed: true,
        extraction: Mp4Answer::Served,
        pass: not_video,
        carry: not_video,
        bake: not_video,
        table_mismatch: None,
        unread_by_mkvmerge: None,
        mkvmerge_mislabel: Some(MkvmergeMislabel::QuickTimeAudio),
        enabled: false,
    });

    let details = TrackDetails::of(&track, &ContainerInfo::default());
    let SectionBody::Fields(fields) = section(&details, "TRACK") else {
        panic!("fields")
    };
    assert!(fields.contains(&field(0, "MP4 track ID", text("3"))));
    let SectionBody::Fields(fields) = section(&details, "MP4 READER") else {
        panic!("fields")
    };
    let no = text(&format!("no: {}", Mp4Refusal::NotHevcOrAv1));
    let expected = [
        field(0, "start after the edit", text("-0.021333333 s")),
        field(0, "first block after the edit", text("-0.021333333 s")),
        field(0, "end after the edit", text("4.000000000 s")),
        field(0, "sample tables", text("agree")),
        field(0, "mkvmerge writes it as", text("A_QUICKTIME")),
        field(0, "enabled", text("no")),
        field(0, "extraction", text("yes")),
        field(0, "pass and measure", no.clone()),
        field(0, "carry", no.clone()),
        field(0, "bake", no),
    ];
    assert_eq!(fields[..], expected);
}

/// The extraction of an MP4 track the reader serves is refused where its
/// CodecID has no output format. The line says so in the refusal's words
#[test]
fn an_mp4_track_of_a_codec_without_an_output_format_is_no_extraction() {
    let mut track = testing::audio(1);
    let common = track.common_mut().unwrap();
    common.codec_id = Some("A_MS/ACM".to_owned());
    common.mp4 = Some(testing::mp4_extraction_facts(super::Mp4Answer::Served));

    let details = TrackDetails::of(&track, &ContainerInfo::default());
    let SectionBody::Fields(fields) = section(&details, "MP4 READER") else {
        panic!("fields")
    };
    let refused = text("no: remuxkit has no output format for A_MS/ACM");
    assert!(
        fields.contains(&field(0, "extraction", refused)),
        "{fields:?}"
    );
}
