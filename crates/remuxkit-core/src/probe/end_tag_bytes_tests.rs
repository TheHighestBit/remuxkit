//! How many bytes the tags at a file's end take, where each states its
//! length: an ID3v1 tag of 128 bytes that start `TAG`, an APE tag whose
//! footer of 32 bytes states the bytes of its items and the footer and, in
//! its flags' top bit, a header of 32 bytes ahead of them, and an ID3v2
//! tag whose footer of 10 bytes starts `3DI` and states the bytes of its
//! frames in four bytes of seven bits each, which a header and the footer
//! add 20 to (ID3v2.4, 3.1 and 3.4)

use super::EndTag;
use super::sound_file_extras::{end_tag_of, end_tags_in, end_tags_of_file};

/// Bytes of sound that start no tag
fn sound(length: usize) -> Vec<u8> {
    (0..length).map(|n| (n % 7) as u8 + 0x40).collect()
}

fn id3v1() -> Vec<u8> {
    let mut tag = b"TAG".to_vec();
    tag.resize(128, b' ');

    tag
}

/// An APE tag of `items` bytes of items, of `version`, with a header where
/// `with_header`
fn ape(items: usize, version: u32, with_header: bool) -> Vec<u8> {
    let size = items as u32 + 32;
    let flags = u32::from(with_header) << 31;
    let field = |flags: u32| [version, size, 1, flags].map(u32::to_le_bytes).concat();
    let footer = [&b"APETAGEX"[..], &field(flags), &[0; 8]].concat();
    let header = [&b"APETAGEX"[..], &field(flags | 1 << 29), &[0; 8]].concat();
    let items = vec![b'i'; items];

    match with_header {
        true => [header, items, footer].concat(),
        false => [items, footer].concat(),
    }
}

/// An ID3v2.4 tag of `frames` bytes of frames, with a footer
fn id3v2(frames: usize) -> Vec<u8> {
    let size = [21, 14, 7, 0].map(|shift| ((frames >> shift) & 0x7F) as u8);
    let header = [&b"ID3"[..], &[4, 0, 0x10], &size].concat();
    let footer = [&b"3DI"[..], &[4, 0, 0x10], &size].concat();

    [header, vec![b'f'; frames], footer].concat()
}

/// The tags at a file's end of `tags`, as the probe reads them from its
/// last 512 bytes, or the whole file where it is shorter
fn bytes_of(tags: &[u8]) -> Option<u64> {
    let file = [sound(5000), tags.to_vec()].concat();
    let tail = &file[file.len() - 512..];

    end_tags_in(tail, file.len() as u64).map(|(_, bytes)| bytes)
}

/// Each tag's bytes, and those of an APE or an ID3v2 tag ahead of an
/// ID3v1 tag. An APE tag of 40 bytes of items takes 72 bytes, and 104 with
/// its header. An ID3v2 tag of 300 bytes of frames, more than the bytes
/// the probe reads, takes 320
#[test]
fn the_tags_at_a_files_end_take_the_bytes_they_state() {
    let cases = [
        (id3v1(), 128),
        (ape(40, 2000, false), 72),
        (ape(40, 1000, false), 72),
        (ape(40, 2000, true), 104),
        ([ape(40, 2000, true), id3v1()].concat(), 232),
        (id3v2(300), 320),
        ([id3v2(300), id3v1()].concat(), 448),
    ];

    for (n, (tags, bytes)) in cases.into_iter().enumerate() {
        assert_eq!(bytes_of(&tags), Some(bytes), "case {n}");
    }
}

/// A file that ends with no tag takes none. A tag whose length is not
/// stated, or that states more bytes than the file has, keeps the bytes
/// unknown: Lyrics3 and the enhanced ID3v1 tag of 227 bytes that starts
/// `TAG+` ahead of an ID3v1 tag, an APE tag's header at the file's end,
/// an APE tag of another version, and an ID3v2 footer whose size is not
/// four bytes of seven bits
#[test]
fn a_tag_that_states_no_length_gives_no_bytes() {
    assert_eq!(bytes_of(b""), None);
    assert_eq!(bytes_of(&sound(100)), None);

    let lyrics = [&b"LYRICSBEGIN some words"[..], b"000022LYRICS200"].concat();
    let mut enhanced = b"TAG+".to_vec();
    enhanced.resize(227, b' ');
    let header = ape(40, 2000, true)[..32].to_vec();
    let mut eight_bits = id3v2(10);
    let last = eight_bits.len() - 1;
    eight_bits[last] = 0x8A;
    for (n, tags) in [
        [lyrics, id3v1()].concat(),
        [b"LYRICSBEGIN some wordsLYRICSEND".to_vec(), id3v1()].concat(),
        [enhanced, id3v1()].concat(),
        header,
        ape(40, 3000, false),
        eight_bits,
    ]
    .into_iter()
    .enumerate()
    {
        let ends_with_a_tag = end_tag_of(&tags[tags.len().saturating_sub(128)..]).is_some();
        assert_eq!(bytes_of(&tags), None, "case {n}");
        assert!(ends_with_a_tag, "case {n}");
    }

    let file = [sound(100), ape(4000, 2000, false)[4000..].to_vec()].concat();
    assert_eq!(end_tags_in(&file, file.len() as u64), None);
}

/// The probe reads a file's last bytes, and gives them with the tags' bytes
/// and the tags' kinds in the file's order
#[test]
fn the_tags_of_a_file_are_read_from_its_end() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("in.snd");
    let tags = [ape(40, 2000, true), id3v1()].concat();
    let file = [sound(5000), tags].concat();
    std::fs::write(&path, &file).unwrap();

    let read = end_tags_of_file(&path).unwrap();

    assert_eq!(read.bytes, 232);
    assert_eq!(read.kinds, [EndTag::Ape, EndTag::Id3v1]);
    assert_eq!(read.tail, file[file.len() - 512..]);
    assert_eq!(end_tag_of(&read.tail), Some(EndTag::Id3v1));
    let plain = dir.path().join("plain.snd");
    std::fs::write(&plain, sound(5000)).unwrap();
    assert_eq!(end_tags_of_file(&plain), None);
}
