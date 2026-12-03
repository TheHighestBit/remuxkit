//! What the probe says lies with a file of sound outside its stream: the
//! tag it ends with, held against the ID3v1 tag of 128 bytes that start
//! `TAG` and the APE tag that ends with a footer of 32 bytes that starts
//! `APETAGEX`, and a WavPack file's correction file, by the name mkvmerge
//! v100 looks for [measured]

use super::sound_file_extras::{correction_file_of, end_tag_of, has_correction_file, read_end_tag};
use super::{ContainerInfo, EndTag};

/// Bytes of sound that hold neither tag's start
fn sound(length: usize) -> Vec<u8> {
    (0..length).map(|n| (n % 7) as u8 + 0x40).collect()
}

fn id3v1() -> Vec<u8> {
    let mut tag = b"TAG".to_vec();
    tag.resize(128, b' ');

    tag
}

/// An APE tag's footer: the preamble, the version 2000, the tag's size, its
/// items and its flags, then 8 bytes that are 0
fn ape_footer() -> Vec<u8> {
    let fields = [2000u32, 32, 0, 0].map(u32::to_le_bytes).concat();

    [&b"APETAGEX"[..], &fields, &[0; 8]].concat()
}

#[test]
fn a_file_whose_last_128_bytes_start_with_tag_ends_with_an_id3v1_tag() {
    let tagged = [sound(1000), id3v1()].concat();
    assert_eq!(end_tag_of(&tagged), Some(EndTag::Id3v1));
    assert_eq!(
        end_tag_of(&tagged[tagged.len() - 128..]),
        Some(EndTag::Id3v1)
    );

    // the letters elsewhere start no tag
    let early = [sound(100), id3v1(), sound(1)].concat();
    assert_eq!(end_tag_of(&early), None);
}

/// An APE tag ends with its footer, at the file's end or ahead of an ID3v1
/// tag. The file then ends with the ID3v1 tag
#[test]
fn a_file_whose_last_32_bytes_are_an_ape_footer_ends_with_an_ape_tag() {
    let tagged = [sound(1000), ape_footer()].concat();
    assert_eq!(end_tag_of(&tagged), Some(EndTag::Ape));
    assert_eq!(end_tag_of(&ape_footer()), Some(EndTag::Ape));

    let both = [sound(1000), ape_footer(), id3v1()].concat();
    assert_eq!(end_tag_of(&both), Some(EndTag::Id3v1));

    // an APE tag's header starts as its footer does, and ends no file
    let header_alone = [sound(1000), ape_footer(), sound(40)].concat();
    assert_eq!(end_tag_of(&header_alone), None);
}

#[test]
fn a_file_shorter_than_a_tag_ends_with_none() {
    assert_eq!(end_tag_of(b""), None);
    assert_eq!(end_tag_of(b"TAG"), None);
    assert_eq!(end_tag_of(&ape_footer()[..31]), None);
}

/// The probe reads the tail of a FLAC and of a WavPack file, as ffprobe
/// names their formats, and of no other file
#[tokio::test]
async fn the_probe_reads_the_end_tag_of_a_flac_or_wavpack_file_alone() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("in.snd");
    std::fs::write(&path, [sound(5000), ape_footer(), id3v1()].concat()).unwrap();
    let short = dir.path().join("short.snd");
    std::fs::write(&short, b"TAG").unwrap();
    let read = |format: &str, path: &std::path::Path| {
        let container = ContainerInfo {
            format: Some(format.to_owned()),
            ..ContainerInfo::default()
        };
        let path = path.to_owned();
        async move { read_end_tag(&path, &container).await }
    };

    assert_eq!(read("flac", &path).await, Some(EndTag::Id3v1));
    assert_eq!(read("wv", &path).await, Some(EndTag::Id3v1));
    assert_eq!(read("mp3", &path).await, None);
    assert_eq!(read("wv", &short).await, None);
    assert_eq!(read("wv", &dir.path().join("missing.wv")).await, None);
}

/// mkvmerge reads `x.wvc` beside `x.wv`, and `yc` beside `y`. It reads no
/// `x.wv.wvc` [measured, mkvmerge v100]
#[tokio::test]
async fn a_wavpack_files_correction_file_is_its_name_with_a_c_added() {
    let dir = tempfile::tempdir().unwrap();
    let wavpack = ContainerInfo {
        format: Some("wv".to_owned()),
        ..ContainerInfo::default()
    };
    for name in ["x.wv", "y"] {
        let path = dir.path().join(name);
        std::fs::write(&path, sound(10)).unwrap();
        assert!(!has_correction_file(&path, &wavpack).await, "{name}");

        std::fs::write(correction_file_of(&path), sound(10)).unwrap();
        assert!(has_correction_file(&path, &wavpack).await, "{name}");
    }
    assert_eq!(
        correction_file_of(&dir.path().join("x.wv")),
        dir.path().join("x.wvc")
    );

    let path = dir.path().join("z.wv");
    std::fs::write(&path, sound(10)).unwrap();
    std::fs::write(dir.path().join("z.wv.wvc"), sound(10)).unwrap();
    assert!(!has_correction_file(&path, &wavpack).await);

    // a file of another kind has none
    let flac = ContainerInfo {
        format: Some("flac".to_owned()),
        ..ContainerInfo::default()
    };
    assert!(!has_correction_file(&dir.path().join("x.wv"), &flac).await);
}
