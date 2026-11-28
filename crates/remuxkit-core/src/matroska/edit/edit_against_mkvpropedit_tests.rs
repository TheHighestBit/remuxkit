use std::path::{Path, PathBuf};
use std::process::Command;

use super::super::check::check;
use super::super::{AddedAttachment, Edit, EntryEdits, TrackFlag, identify};
use super::test_files::{every_stop_reads_old_or_new, every_tear_reads_old_or_new};
use super::{AttachmentChanges, DeletedAttachment, InPlaceEdits, TrackEdit, edit_in_place};
use crate::languages::LanguageTag;
use crate::matroska::Identity;
use crate::testing::{self, dev_tool, mpeg4_ac3_file, run_mkvmerge, run_tool};

/// The file of identify_tests whose first SeekHead points to a second one
/// past the clusters
const POINTER_SEEK_HEAD: &[u8] = include_bytes!("../pointer_seek_head.mkv");

/// A PNG of one pixel
const PICTURE: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
    0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x60, 0x00, 0x02, 0x00,
    0x00, 0x05, 0x00, 0x01, 0xE9, 0xFA, 0xDC, 0xD8, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44,
    0xAE, 0x42, 0x60, 0x82,
];

struct Tools {
    mkvmerge: PathBuf,
    mkvpropedit: PathBuf,
    mkvinfo: PathBuf,
}

fn tools() -> Option<Tools> {
    Some(Tools {
        mkvmerge: dev_tool("mkvmerge")?,
        mkvpropedit: dev_tool("mkvpropedit")?,
        mkvinfo: dev_tool("mkvinfo")?,
    })
}

/// What the tools and identify read of a file, without the places of its
/// elements
#[derive(Debug, PartialEq)]
struct Values {
    /// mkvmerge's identification
    identified: serde_json::Value,
    /// mkvinfo's lines, grouped by the Segment's children
    shown: Vec<Vec<String>>,
    identity: Identity,
}

impl Tools {
    fn values(&self, path: &Path) -> Values {
        let (json, _) = run_mkvmerge(&self.mkvmerge, &["-J", &text(path)]);
        let mut identified: serde_json::Value = serde_json::from_str(&json).unwrap();
        identified.as_object_mut().unwrap().remove("file_name");
        // an added file takes a random UID
        for attachment in identified["attachments"].as_array_mut().unwrap() {
            attachment["properties"]
                .as_object_mut()
                .unwrap()
                .remove("uid");
        }

        let mut identity = identify(path).unwrap();
        for attachment in &mut identity.attachments {
            attachment.uid = None;
        }

        Values {
            identified,
            shown: self.shown(path),
            identity,
        }
    }

    /// mkvinfo's lines for the file at `path`. Each of the Segment's
    /// children but the SeekHeads, the Voids, the Clusters and the Cues is
    /// a group. The groups and the lines of each children's child are in
    /// sorted order
    fn shown(&self, path: &Path) -> Vec<Vec<String>> {
        let output = Command::new(&self.mkvinfo)
            .args(["-a", &text(path)])
            .output()
            .unwrap();
        assert!(output.status.success());
        let shown = String::from_utf8(output.stdout).unwrap();

        let left_out = ["|+ Seek head", "|+ EBML void", "|+ Cluster", "|+ Cues"];
        let unplaced = ["+ Segment:", "EBML void", "EBML CRC-32", "File UID"];
        let mut groups: Vec<Vec<Vec<String>>> = Vec::new();
        let (mut in_segment, mut kept) = (false, false);
        for line in shown.lines() {
            // the EBML header is a group, and so is each child of the Segment
            let depth = line.find('+').unwrap();
            if depth == 0 {
                in_segment = line.starts_with("+ Segment");
            }

            let group_depth = usize::from(in_segment);
            if depth == group_depth {
                kept =
                    !line.starts_with("+ Segment") && !left_out.iter().any(|s| line.starts_with(s));
                groups.push(Vec::new());
            }

            if !kept || unplaced.iter().any(|field| line.contains(field)) {
                continue;
            }

            let group = groups.last_mut().unwrap();
            match depth <= group_depth + 1 {
                true => group.push(vec![line.to_owned()]),
                false => group.last_mut().unwrap().push(line.to_owned()),
            }
        }

        let mut groups: Vec<Vec<String>> = (groups.into_iter())
            .filter(|group| !group.is_empty())
            .map(|group| {
                let children = group.into_iter().map(|mut lines| {
                    lines.sort();
                    lines
                });
                children.flatten().collect()
            })
            .collect();
        groups.sort();
        groups
    }

    fn mkvpropedit(&self, path: &Path, args: &[&str]) {
        let output = Command::new(&self.mkvpropedit)
            .arg(path)
            .args(args)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{args:?}: {stdout}");
    }

    /// Makes `edits` to a copy of `file`, and the edits of `args` to
    /// mkvpropedit's copy. Returns what is read of each. Each edited copy
    /// is checked for its positions
    fn edited(&self, file: &Path, edits: &InPlaceEdits, args: &[&str]) -> (Values, Values) {
        let dir = file.parent().unwrap();
        let (ours, theirs) = (dir.join("ours.mkv"), dir.join("theirs.mkv"));
        std::fs::copy(file, &ours).unwrap();
        std::fs::copy(file, &theirs).unwrap();

        edit_in_place(
            &ours,
            edits,
            crate::cover::attachment_media_type,
            &mut |_| {},
        )
        .unwrap();
        check(&ours).unwrap();
        self.mkvpropedit(&theirs, args);

        (self.values(&ours), self.values(&theirs))
    }
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn track_edit(number: u64, entry: EntryEdits) -> TrackEdit {
    TrackEdit {
        number: Some(number),
        uid: None,
        label: format!("track {number}"),
        entry,
    }
}

fn added(dir: &Path, name: &str, bytes: &[u8]) -> AddedAttachment {
    let path = dir.join(name);
    std::fs::write(&path, bytes).unwrap();

    AddedAttachment {
        path,
        name: name.to_owned(),
    }
}

/// An mkvmerge-written file of MPEG-4 video and AC-3 audio, with two
/// attached files
fn mkvmerge_file(tools: &Tools, dir: &Path) -> PathBuf {
    let plain = mpeg4_ac3_file(&testing::ffmpeg(), &tools.mkvmerge, dir, 1, 1);
    let font = dir.join("font.ttf");
    std::fs::write(&font, b"a font").unwrap();
    let picture = dir.join("first.png");
    std::fs::write(&picture, PICTURE).unwrap();
    let file = dir.join("attached.mkv");
    let attached = [
        "--attach-file",
        &text(&font),
        "--attach-file",
        &text(&picture),
    ];
    let output = ["-q", "-o", &text(&file), &text(&plain)];
    run_mkvmerge(&tools.mkvmerge, &[&output[..], &attached].concat());

    file
}

#[test]
fn edits_to_an_mkvmerge_file_read_as_mkvpropedits_do() {
    let Some(tools) = tools() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let file = mkvmerge_file(&tools, dir.path());
    let picture = EntryEdits {
        name: Edit::Set("Picture".to_owned()),
        flags: [(TrackFlag::Default, false), (TrackFlag::Forced, true)].into(),
        ..EntryEdits::default()
    };
    let sound = EntryEdits {
        language: Some((&LanguageTag::parse("de-AT").unwrap()).into()),
        flags: [(TrackFlag::Commentary, true)].into(),
        ..EntryEdits::default()
    };
    let edits = InPlaceEdits {
        title: Edit::Set("A new title".to_owned()),
        tracks: vec![track_edit(1, picture), track_edit(2, sound)],
        attachments: Some(AttachmentChanges {
            deleted: vec![DeletedAttachment {
                place: 1,
                uid: None,
            }],
            added: vec![added(dir.path(), "cover.png", PICTURE)],
        }),
        drop_chapters: false,
    };
    let cover = text(&dir.path().join("cover.png"));
    let args = [
        &["--edit", "info", "--set", "title=A new title"][..],
        &["--edit", "track:@1", "--set", "name=Picture"],
        &["--set", "flag-default=0", "--set", "flag-forced=1"],
        &["--edit", "track:@2", "--set", "language=de-AT"],
        &["--set", "flag-commentary=1"],
        &["--delete-attachment", "1", "--add-attachment", &cover],
    ]
    .concat();

    let (ours, theirs) = tools.edited(&file, &edits, &args);
    assert_eq!(ours, theirs);
    assert_eq!(ours.identity.title.as_deref(), Some("A new title"));
}

#[test]
fn a_title_past_every_void_reads_as_mkvpropedits_does() {
    let Some(tools) = tools() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let file = mkvmerge_file(&tools, dir.path());
    let title = "t".repeat(6000);
    let edits = InPlaceEdits {
        title: Edit::Set(title.clone()),
        tracks: vec![track_edit(
            2,
            EntryEdits {
                name: Edit::Clear,
                ..EntryEdits::default()
            },
        )],
        ..InPlaceEdits::default()
    };
    let set_title = format!("title={title}");
    let args = [
        "--edit", "info", "--set", &set_title, "--edit", "track:@2", "--delete", "name",
    ];

    let (ours, theirs) = tools.edited(&file, &edits, &args);
    assert_eq!(ours, theirs);
    assert_eq!(ours.identity.title, Some(title));
}

#[test]
fn edits_to_a_segment_of_unknown_size_read_as_mkvpropedits_do() {
    let Some(tools) = tools() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let file = mkvmerge_file(&tools, dir.path());
    let mut bytes = std::fs::read(&file).unwrap();
    // mkvmerge's Segment takes eight bytes for its size, after the EBML
    // header and the Segment's ID
    let size_at = bytes
        .windows(4)
        .position(|w| w == [0x18, 0x53, 0x80, 0x67])
        .unwrap()
        + 4;
    assert_eq!(bytes[size_at], 0x01);
    bytes[size_at..size_at + 8].copy_from_slice(&[0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);
    std::fs::write(&file, bytes).unwrap();
    let title = "t".repeat(6000);
    let edits = InPlaceEdits {
        title: Edit::Set(title.clone()),
        ..InPlaceEdits::default()
    };
    let set_title = format!("title={title}");

    let (ours, theirs) = tools.edited(&file, &edits, &["--edit", "info", "--set", &set_title]);
    assert_eq!(ours, theirs);
    assert_eq!(ours.identity.title, Some(title));
}

#[test]
fn edits_to_a_file_of_two_seek_heads_read_as_mkvpropedits_do() {
    let Some(tools) = tools() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("pointer.mkv");
    std::fs::write(&file, POINTER_SEEK_HEAD).unwrap();
    let edits = InPlaceEdits {
        title: Edit::Set("A new title".to_owned()),
        tracks: vec![track_edit(
            2,
            EntryEdits {
                name: Edit::Set("Sound".to_owned()),
                flags: [(TrackFlag::Original, true)].into(),
                ..EntryEdits::default()
            },
        )],
        attachments: Some(AttachmentChanges {
            deleted: vec![DeletedAttachment {
                place: 1,
                uid: None,
            }],
            added: Vec::new(),
        }),
        drop_chapters: false,
    };
    let args = [
        &["--edit", "info", "--set", "title=A new title"][..],
        &[
            "--edit",
            "track:@2",
            "--set",
            "name=Sound",
            "--set",
            "flag-original=1",
        ],
        &["--delete-attachment", "1"],
    ]
    .concat();

    let (ours, theirs) = tools.edited(&file, &edits, &args);
    assert_eq!(ours, theirs);
    assert!(ours.identity.attachments.is_empty());
}

/// An ffmpeg-written file, whose masters carry CRC-32s. It has two
/// chapters, the first of them named by a Tag, and one attached file
fn ffmpeg_file(dir: &Path) -> PathBuf {
    let metadata = dir.join("metadata.txt");
    let chapters = [
        ";FFMETADATA1",
        "title=A title",
        "[CHAPTER]",
        "TIMEBASE=1/1000",
        "START=0",
        "END=500",
        "title=One",
        "artist=Someone",
        "[CHAPTER]",
        "TIMEBASE=1/1000",
        "START=500",
        "END=1000",
        "title=Two",
    ];
    std::fs::write(&metadata, chapters.join("\n")).unwrap();
    let font = dir.join("font.ttf");
    std::fs::write(&font, b"a font").unwrap();
    let file = dir.join("crc.mkv");

    let picture = "testsrc=size=64x64:rate=25:duration=1";
    let inputs = [
        "-f",
        "lavfi",
        "-i",
        picture,
        "-f",
        "lavfi",
        "-i",
        "sine=duration=1",
    ];
    let metadata = [
        "-i",
        &text(&metadata),
        "-map_metadata",
        "2",
        "-map_chapters",
        "2",
    ];
    let codecs = ["-map", "0", "-map", "1", "-c:v", "mpeg4", "-c:a", "ac3"];
    let font = text(&font);
    let attached = [
        "-attach",
        &font,
        "-metadata:s:2",
        "mimetype=font/ttf",
        "-metadata:s:2",
        "filename=font.ttf",
    ];
    let output = text(&file);
    let args = [
        &["-v", "error"][..],
        &inputs,
        &metadata,
        &codecs,
        &attached,
        &[&output],
    ];
    run_tool(&testing::ffmpeg(), &args.concat());

    file
}

#[test]
fn edits_to_an_ffmpeg_file_with_crc_32s_read_as_mkvpropedits_do() {
    let Some(tools) = tools() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let file = ffmpeg_file(dir.path());
    let edits = InPlaceEdits {
        title: Edit::Set("A longer title than before".to_owned()),
        tracks: vec![track_edit(
            1,
            EntryEdits {
                language: Some((&LanguageTag::parse("fr-CA").unwrap()).into()),
                flags: [(TrackFlag::HearingImpaired, true)].into(),
                ..EntryEdits::default()
            },
        )],
        attachments: Some(AttachmentChanges {
            deleted: Vec::new(),
            added: vec![added(dir.path(), "cover.png", PICTURE)],
        }),
        drop_chapters: false,
    };
    let cover = text(&dir.path().join("cover.png"));
    let args = [
        &[
            "--edit",
            "info",
            "--set",
            "title=A longer title than before",
        ][..],
        &["--edit", "track:@1", "--set", "language=fr-CA"],
        &[
            "--set",
            "flag-hearing-impaired=1",
            "--add-attachment",
            &cover,
        ],
    ]
    .concat();

    let (ours, theirs) = tools.edited(&file, &edits, &args);
    assert_eq!(ours, theirs);
    assert_eq!(ours.identity.attachments.len(), 2);
}

#[test]
fn dropped_chapters_and_attachments_read_as_mkvpropedits_do_but_for_the_chapters_tag() {
    let Some(tools) = tools() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let file = ffmpeg_file(dir.path());
    let edits = InPlaceEdits {
        attachments: Some(AttachmentChanges {
            deleted: vec![DeletedAttachment {
                place: 1,
                uid: None,
            }],
            added: Vec::new(),
        }),
        drop_chapters: true,
        ..InPlaceEdits::default()
    };
    let args = ["--chapters", "", "--delete-attachment", "1"];

    let (mut ours, mut theirs) = tools.edited(&file, &edits, &args);
    assert_eq!(ours.identified["chapters"], serde_json::json!([]));
    assert!(ours.identity.attachments.is_empty());
    // mkvpropedit keeps the Tag of a chapter that is gone. The edit drops it,
    // as the copy does
    let tags = |values: &Values| -> Vec<String> {
        let tags = values
            .shown
            .iter()
            .find(|group| group[0].starts_with("|+ Tags"));
        tags.unwrap().clone()
    };
    assert!(
        tags(&theirs)
            .iter()
            .any(|line| line.contains("Chapter UID"))
    );
    assert!(!tags(&ours).iter().any(|line| line.contains("Chapter UID")));
    for values in [&mut ours, &mut theirs] {
        values
            .shown
            .retain(|group| !group[0].starts_with("|+ Tags"));
        values
            .identified
            .as_object_mut()
            .unwrap()
            .remove("global_tags");
    }

    assert_eq!(ours, theirs);
}

/// An mkvmerge-written file of MPEG-4 video, AC-3 audio and an ASS track
/// whose CodecPrivate holds `styles` styles
fn ass_file(tools: &Tools, dir: &Path, styles: usize) -> PathBuf {
    let plain = mpeg4_ac3_file(&testing::ffmpeg(), &tools.mkvmerge, dir, 1, 1);
    let mut ass = String::from("[Script Info]\nScriptType: v4.00+\n\n[V4+ Styles]\n");
    ass += "Format: Name, Fontname, Fontsize, PrimaryColour, Bold, Alignment, Encoding\n";
    for n in 0..styles {
        ass += &format!("Style: S{n},Arial,20,&H00FFFFFF,0,2,1\n");
    }

    ass += "\n[Events]\nFormat: Layer, Start, End, Style, Text\n";
    ass += "Dialogue: 0,0:00:00.00,0:00:00.50,S0,A line\n";
    let subtitles = dir.join("subtitles.ass");
    std::fs::write(&subtitles, ass).unwrap();
    let file = dir.join("ass.mkv");
    let args = ["-q", "-o", &text(&file), &text(&plain), &text(&subtitles)];
    run_mkvmerge(&tools.mkvmerge, &args);

    file
}

#[test]
fn edits_beside_a_large_codec_private_read_old_or_new_however_a_write_tears() {
    let Some(tools) = tools() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let file = ass_file(&tools, dir.path(), 300);
    let source = std::fs::read(&file).unwrap();
    let named = |name: &str| InPlaceEdits {
        tracks: vec![track_edit(
            3,
            EntryEdits {
                name: Edit::Set(name.to_owned()),
                ..EntryEdits::default()
            },
        )],
        ..InPlaceEdits::default()
    };
    let unflagged = InPlaceEdits {
        tracks: vec![track_edit(
            3,
            EntryEdits {
                flags: [(TrackFlag::Default, false)].into(),
                ..EntryEdits::default()
            },
        )],
        ..InPlaceEdits::default()
    };

    let (ours, theirs) = tools.edited(
        &file,
        &named("M"),
        &["--edit", "track:@3", "--set", "name=M"],
    );
    assert_eq!(ours, theirs);
    for edits in [named("M"), unflagged] {
        every_stop_reads_old_or_new(&source, &edits);
        for block in [512, 4096] {
            every_tear_reads_old_or_new(&source, &edits, block);
        }
    }
}
