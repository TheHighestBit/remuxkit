use std::io::{self, Cursor, Read, Seek, SeekFrom};

use super::edits::{EditList, EditRefusal, MediaEdit};
use super::movie::{Movie, Refusal, Track};
use super::sample_entry::{EntryFields, SoundExtension, SoundFields, VisualFields};
use super::top_level::MOST_MOVIE_BYTES;
use super::{FourCc, Mp4Error};
use crate::testing::{
    IDENTITY_MATRIX, Mp4Edit, Mp4File, Mp4Sample, Mp4Track, hvcc, mp4_box, mp4_full_box,
    mp4_large_box, sample_entry, sound_entry, visual_entry,
};

fn read(file: &[u8]) -> Result<Movie, Mp4Error> {
    Movie::read(&mut Cursor::new(file))
}

fn hevc_entry() -> Vec<u8> {
    visual_entry(b"hvc1", 64, 48, &[mp4_box(b"hvcC", &hvcc(&[]))])
}

fn aac_entry() -> Vec<u8> {
    sound_entry(
        b"mp4a",
        0,
        2,
        16,
        48000,
        &[mp4_full_box(b"esds", 0, 0, &[3, 0])],
    )
}

/// A video track of `frames` samples of 24 ticks each, at 600 a second
fn video(track_id: u32, frames: usize) -> Mp4Track {
    let samples = (0..frames)
        .map(|n| Mp4Sample::new(&[n as u8; 40], 24))
        .collect();

    Mp4Track::new(track_id, b"vide", hevc_entry(), 600, samples)
}

/// An audio track of `frames` samples of 1024 ticks each, at 48000 a second
fn audio(track_id: u32, frames: usize) -> Mp4Track {
    let samples = (0..frames)
        .map(|n| Mp4Sample::new(&[0xA0 | n as u8 & 0xF; 12], 1024))
        .collect();

    Mp4Track::new(track_id, b"soun", aac_entry(), 48000, samples)
}

fn ids(movie: &Movie) -> Vec<u32> {
    movie
        .tracks
        .iter()
        .map(|track| track.header.track_id)
        .collect()
}

fn only_track(file: &Mp4File) -> Track {
    let mut movie = read(&file.bytes()).unwrap();
    assert_eq!(movie.tracks.len(), 1);

    movie.tracks.remove(0)
}

/// Each sample's bytes, read from `file` where the reader says they lie
fn sample_bytes(file: &[u8], track: &Track) -> Vec<Vec<u8>> {
    let place = |offset: u64, size: u32| offset as usize..offset as usize + size as usize;

    (track.tables.samples())
        .map(|sample| file[place(sample.offset, sample.size)].to_vec())
        .collect()
}

/// A file of `length` bytes that reads `head` and then zeros, counting
/// the bytes read
struct CountedFile {
    head: Vec<u8>,
    length: u64,
    at: u64,
    read: u64,
}

impl Read for CountedFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let left = self.length.saturating_sub(self.at);
        let n = (buf.len() as u64).min(left) as usize;
        for (i, byte) in buf[..n].iter_mut().enumerate() {
            let at = self.at as usize + i;
            *byte = self.head.get(at).copied().unwrap_or(0);
        }

        self.at += n as u64;
        self.read += n as u64;

        Ok(n)
    }
}

impl Seek for CountedFile {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.at = match to {
            SeekFrom::Start(at) => at,
            SeekFrom::End(back) => self.length.saturating_add_signed(back),
            SeekFrom::Current(by) => self.at.saturating_add_signed(by),
        };

        Ok(self.at)
    }
}

#[test]
fn a_moov_past_the_media_is_reached_with_seeks_and_read_whole() {
    let mut file = Mp4File::new(vec![video(1, 30), audio(3, 40)]);
    file.large_mdat = true;
    file.leading_boxes = vec![
        mp4_box(b"free", &[0; 100]),
        mp4_box(b"skip", &[]),
        mp4_box(b"wide", &[]),
        mp4_box(b"mdat", &[]),
        mp4_box(b"abcd", &[7; 20]),
    ];
    let bytes = file.bytes();

    let movie = read(&bytes).unwrap();
    assert_eq!(ids(&movie), [1, 3]);
    assert_eq!(movie.file_length, bytes.len() as u64);
    let expected = |track: &Mp4Track| -> Vec<Vec<u8>> {
        track.samples.iter().map(|s| s.bytes.clone()).collect()
    };
    for (track, built) in movie.tracks.iter().zip(&file.tracks) {
        assert_eq!(sample_bytes(&bytes, track), expected(built));
    }

    // a large mdat in front is passed over, not read
    let moov_length = bytes.len() - bytes.windows(4).position(|w| w == b"moov").unwrap() + 4;
    let mut big = file.clone();
    let frame = vec![9; 1 << 16];
    big.tracks[0]
        .samples
        .iter_mut()
        .for_each(|s| s.bytes = frame.clone());
    let big_bytes = big.bytes();
    let mut counted = CountedFile {
        length: big_bytes.len() as u64,
        head: big_bytes,
        at: 0,
        read: 0,
    };
    Movie::read(&mut counted).unwrap();
    assert!(
        counted.read < moov_length as u64 + 1000,
        "{} bytes read",
        counted.read
    );
}

#[test]
fn a_moov_ahead_of_the_media_and_a_last_box_that_runs_to_the_end_of_the_file() {
    let mut file = Mp4File::new(vec![video(1, 12)]);
    file.moov_first = true;
    let mut bytes = file.bytes();
    // the mdat's size, 0: to the end of the file
    let media: usize = file.tracks[0].samples.iter().map(|s| s.bytes.len()).sum();
    let mdat = bytes.len() - media - 8;
    assert_eq!(&bytes[mdat + 4..mdat + 8], b"mdat");
    bytes[mdat..mdat + 4].copy_from_slice(&[0; 4]);

    let movie = read(&bytes).unwrap();
    let samples = sample_bytes(&bytes, &movie.tracks[0]);
    assert_eq!(samples.len(), 12);
    assert_eq!(samples[11], [11; 40]);
}

#[test]
fn a_file_without_a_moov_or_cut_inside_it_fails() {
    let without = [mp4_box(b"ftyp", b"isom"), mp4_box(b"mdat", &[1; 50])].concat();
    assert!(matches!(read(&without), Err(Mp4Error::NoMovie)));

    let mut file = Mp4File::new(vec![video(1, 4)]);
    file.moov_first = true;
    let bytes = file.bytes();
    let moov = bytes.windows(4).position(|w| w == b"moov").unwrap() - 4;
    let cut = &bytes[..moov + 50];
    assert!(matches!(read(cut), Err(Mp4Error::Malformed { .. })));
}

#[test]
fn the_rest_of_a_file_cut_after_its_moov_is_left_alone() {
    let mut file = Mp4File::new(vec![video(1, 6)]);
    file.moov_first = true;
    let bytes = file.bytes();

    let movie = read(&bytes[..bytes.len() - 100]).unwrap();
    assert_eq!(movie.tracks[0].tables.count(), 6);
}

#[test]
fn a_moov_larger_than_the_reader_reads_fails_before_it_is_read() {
    let size = MOST_MOVIE_BYTES + 100;
    let mut head = mp4_box(b"ftyp", b"isom");
    head.extend((size as u32).to_be_bytes());
    head.extend(b"moov");
    let mut file = CountedFile {
        length: head.len() as u64 + size,
        head,
        at: 0,
        read: 0,
    };

    assert!(matches!(
        Movie::read(&mut file),
        Err(Mp4Error::MovieTooLarge(_))
    ));
    assert!(file.read < 100);
}

#[test]
fn version_0_and_version_1_headers_give_the_same_fields() {
    for long in [false, true] {
        let mut track = video(7, 10);
        track.long_headers = long;
        track.flags = 0x1;
        track.matrix = [0, 0x1_0000, 0, -0x1_0000, 0, 0, 0, 0, 0x4000_0000];
        (track.width, track.height) = (64, 48);
        track.language = 0x15C7;
        let mut file = Mp4File::new(vec![track]);
        file.long_header = long;
        file.timescale = 600;

        let movie = read(&file.bytes()).unwrap();
        assert_eq!((movie.timescale, movie.duration), (600, 240));
        let track = &movie.tracks[0];
        assert_eq!(track.header.track_id, 7);
        assert_eq!(track.header.flags, 0x1);
        assert_eq!(track.header.duration, 240);
        assert_eq!(track.header.matrix[1], 0x1_0000);
        assert_eq!(track.header.matrix[3], -0x1_0000);
        assert_eq!(
            (track.header.width, track.header.height),
            (64 << 16, 48 << 16)
        );
        assert_eq!((track.media.timescale, track.media.duration), (600, 240));
        assert_eq!(track.media.language, 0x15C7);
        assert_eq!(track.handler, FourCc(*b"vide"));
    }
}

#[test]
fn a_long_header_holds_times_past_32_bits() {
    let mut track = audio(1, 2);
    track.long_headers = true;
    track.edits = Some(vec![Mp4Edit::new(1 << 33, 1 << 34)]);
    let mut file = Mp4File::new(vec![track]);
    file.long_header = true;

    let track = only_track(&file);
    assert_eq!(
        track.edits,
        EditList::Media(MediaEdit {
            segment_duration: 1 << 33,
            media_time: 1 << 34,
        })
    );
}

#[test]
fn a_track_keeps_its_name_and_references() {
    let mut track = video(2, 3);
    track.name = Some(b"Main video".to_vec());
    track.references = vec![(*b"hint", vec![5, 6]), (*b"vdep", vec![])];

    let track = only_track(&Mp4File::new(vec![track]));
    assert_eq!(track.name.as_deref(), Some(&b"Main video"[..]));
    let references: Vec<(FourCc, Vec<u32>)> = (track.references())
        .map(|reference| (reference.kind, reference.track_ids().collect()))
        .collect();
    assert_eq!(
        references,
        [(FourCc(*b"hint"), vec![5, 6]), (FourCc(*b"vdep"), vec![])]
    );
    // a `vdep` that names no track refuses nothing
    assert_eq!(track.refusal, None);
}

#[test]
fn a_track_that_another_names_as_its_chapters_is_left_out() {
    let mut video = video(1, 3);
    video.references = vec![(*b"chap", vec![4])];
    let chapters = Mp4Track::new(
        4,
        b"text",
        sample_entry(b"text", &[0; 40], &[]),
        1000,
        vec![Mp4Sample::new(&[0, 2, b'h', b'i'], 1000)],
    );
    let file = Mp4File::new(vec![video, audio(2, 3), chapters]);

    assert_eq!(ids(&read(&file.bytes()).unwrap()), [1, 2]);
}

#[test]
fn an_encrypted_track_and_one_of_several_descriptions_stay_listed_with_their_reason() {
    let mut encrypted = video(1, 2);
    encrypted.entries = vec![visual_entry(b"encv", 64, 48, &[mp4_box(b"sinf", &[])])];
    let mut several = audio(2, 2);
    several.entries.push(aac_entry());
    several.chunk_descriptions = vec![1, 2];
    let mut enhancement = video(3, 2);
    enhancement.references = vec![(*b"vdep", vec![1])];
    let file = Mp4File::new(vec![encrypted, several, enhancement, audio(4, 2)]);

    let movie = read(&file.bytes()).unwrap();
    let refusals: Vec<_> = movie.tracks.iter().map(|track| track.refusal).collect();
    assert_eq!(
        refusals,
        [
            Some(Refusal::Encrypted),
            Some(Refusal::SampleDescriptions { count: 2, used: 2 }),
            Some(Refusal::EnhancementLayer { base: 1 }),
            None,
        ]
    );
    assert_eq!(movie.tracks[1].entry.fourcc, FourCc(*b"mp4a"));
}

/// A track of several sample descriptions is served under the one that
/// every run of `stsc` names, whichever it is. That entry decides what the
/// track is
#[test]
fn a_track_whose_chunks_use_one_of_its_descriptions_is_served_under_that_one() {
    let mut track = video(1, 3);
    track.entries = vec![aac_entry(), hevc_entry(), aac_entry()];
    track.chunk_descriptions = vec![2];

    let track = only_track(&Mp4File::new(vec![track]));
    assert_eq!(track.refusal, None);
    assert_eq!(track.entry.fourcc, FourCc(*b"hvc1"));
    assert_eq!(track.description, 2);
    assert!(matches!(track.entry.fields, EntryFields::Visual(_)));
}

/// A track whose chunks use a second description, or one its `stsd` does
/// not hold, stays refused, and its words say so
#[test]
fn a_track_whose_chunks_use_two_descriptions_or_a_missing_one_is_refused() {
    let refusal = |descriptions: Vec<u32>| {
        let mut track = video(1, 3);
        track.entries = vec![hevc_entry(), hevc_entry()];
        track.chunk_descriptions = descriptions;
        only_track(&Mp4File::new(vec![track])).refusal
    };

    assert_eq!(refusal(vec![1, 1, 1]), None);
    assert_eq!(refusal(vec![2, 2, 2]), None);
    let second_in_use = refusal(vec![2, 2, 1]);
    assert_eq!(
        second_in_use,
        Some(Refusal::SampleDescriptions { count: 2, used: 2 })
    );
    assert_eq!(
        second_in_use.unwrap().to_string(),
        "the track has 2 sample descriptions, and its chunks use 2 of them",
    );
    let missing = refusal(vec![3]);
    assert_eq!(missing, Some(Refusal::MissingSampleDescription(3)));
    assert_eq!(
        missing.unwrap().to_string(),
        "the track's chunks use sample description 3, which it does not have",
    );
}

/// The description the chunks use decides whether the track is encrypted,
/// where they use one
#[test]
fn an_encrypted_description_the_chunks_do_not_use_refuses_nothing() {
    let encrypted = visual_entry(b"encv", 64, 48, &[mp4_box(b"sinf", &[])]);
    let refusal = |descriptions: Vec<u32>| {
        let mut track = video(1, 2);
        track.entries = vec![encrypted.clone(), hevc_entry()];
        track.chunk_descriptions = descriptions;
        only_track(&Mp4File::new(vec![track])).refusal
    };

    assert_eq!(refusal(vec![2]), None);
    assert_eq!(refusal(vec![1]), Some(Refusal::Encrypted));
    assert_eq!(refusal(vec![1, 2]), Some(Refusal::Encrypted));
}

#[test]
fn each_edit_list_is_read_into_its_shape() {
    let media = MediaEdit {
        segment_duration: 400,
        media_time: 24,
    };
    let shapes = [
        (None, EditList::Absent),
        (Some(vec![]), EditList::Absent),
        (Some(vec![Mp4Edit::new(400, 24)]), EditList::Media(media)),
        (
            Some(vec![Mp4Edit::new(80, -1), Mp4Edit::new(400, 24)]),
            EditList::Delayed { empty: 80, media },
        ),
        (
            Some(vec![Mp4Edit::new(200, 0), Mp4Edit::new(200, 240)]),
            EditList::Unsupported(EditRefusal::SeveralMediaEdits(2)),
        ),
        (
            Some(vec![Mp4Edit {
                media_rate: 0,
                ..Mp4Edit::new(400, 0)
            }]),
            EditList::Unsupported(EditRefusal::Dwell),
        ),
    ];

    for long in [false, true] {
        for (edits, shape) in &shapes {
            let mut track = video(1, 10);
            track.long_headers = long;
            track.edits = edits.clone();
            let track = only_track(&Mp4File::new(vec![track]));
            assert_eq!(track.edits, *shape, "{edits:?}");
            let refusal = match shape {
                EditList::Unsupported(refusal) => Some(Refusal::Edits(*refusal)),
                _ => None,
            };
            assert_eq!(track.refusal, refusal);
        }
    }
}

#[test]
fn a_visual_entry_gives_its_size_and_keeps_its_boxes() {
    let mut track = video(1, 2);
    let boxes = [
        mp4_box(b"hvcC", &[1, 2, 3]),
        mp4_box(b"dvcC", &[4; 24]),
        mp4_box(b"hvcE", &[5; 23]),
    ];
    // QuickTime may end the boxes with a 4-byte 0
    let mut entry = visual_entry(b"dvh1", 1920, 1080, &boxes);
    entry.extend([0; 4]);
    let size = (entry.len() as u32).to_be_bytes();
    entry[..4].copy_from_slice(&size);
    track.entries = vec![entry];

    let track = only_track(&Mp4File::new(vec![track]));
    let entry = &track.entry;
    assert_eq!(entry.fourcc, FourCc(*b"dvh1"));
    assert_eq!(entry.data_reference_index, 1);
    assert_eq!(
        entry.fields,
        EntryFields::Visual(VisualFields {
            width: 1920,
            height: 1080,
            depth: 24,
        })
    );
    let kinds: Vec<FourCc> = entry.children().map(|child| child.kind).collect();
    assert_eq!(kinds, [b"hvcC", b"dvcC", b"hvcE"].map(|kind| FourCc(*kind)));
    assert_eq!(entry.child(b"dvcC"), Some(&[4; 24][..]));
    assert_eq!(entry.child(b"hvcE"), Some(&[5; 23][..]));
}

#[test]
fn a_sound_entry_takes_quicktimes_fields_of_its_version() {
    let esds = mp4_full_box(b"esds", 0, 0, &[3, 1, 2]);
    let wave = mp4_box(b"wave", &mp4_box(b"frma", b"mp4a"));
    // versions 0 and 1 hold a rate of 16 bits, version 2 one of 64 bits
    let cases = [
        (0, 48000, SoundExtension::Absent),
        (
            1,
            48000,
            SoundExtension::QuickTimeV1 {
                samples_per_packet: 1,
                bytes_per_packet: 3,
                bytes_per_frame: 18,
                bytes_per_sample: 2,
            },
        ),
        (
            2,
            96000,
            SoundExtension::QuickTimeV2 {
                sample_rate: 96000.0,
                channels: 6,
                bits_per_channel: 24,
                format_flags: 0,
                bytes_per_packet: 18,
                frames_per_packet: 1,
            },
        ),
    ];

    for (version, rate, extension) in cases {
        let mut track = audio(1, 2);
        track.entries = vec![sound_entry(
            b"in24",
            version,
            6,
            24,
            rate,
            &[wave.clone(), esds.clone()],
        )];
        let mut file = Mp4File::new(vec![track]);
        file.brands = Some((*b"qt  ", vec![*b"qt  "]));

        let track = only_track(&file);
        let entry = &track.entry;
        let EntryFields::Sound(fields) = entry.fields else {
            panic!("{:?} is no sound entry", entry.fields);
        };
        assert_eq!(fields.version, version);
        assert_eq!(fields.extension, extension);
        if version < 2 {
            assert_eq!((fields.channels, fields.sample_size), (6, 24));
            assert_eq!(fields.sample_rate, 48000 << 16);
        }

        assert_eq!(entry.child(b"wave"), Some(&mp4_box(b"frma", b"mp4a")[..]));
        assert_eq!(entry.child(b"esds"), Some(&esds[8..]));
    }
}

#[test]
fn an_iso_sound_entry_takes_quicktimes_fields_unless_its_stsd_is_of_version_1() {
    let dops = mp4_box(b"dOps", &[0, 2, 1, 56]);
    let with_quicktime_fields = sound_entry(b"Opus", 1, 2, 16, 48000, std::slice::from_ref(&dops));
    // ISO's version 1 entry has its boxes where QuickTime's fields would be
    let mut iso_entry = with_quicktime_fields.clone();
    iso_entry.drain(36..36 + 16);
    let size = (iso_entry.len() as u32).to_be_bytes();
    iso_entry[..4].copy_from_slice(&size);

    for (stsd_version, entry, quicktime_fields) in
        [(0, with_quicktime_fields, true), (1, iso_entry, false)]
    {
        let mut track = audio(1, 2);
        let body = [&1u32.to_be_bytes()[..], &entry].concat();
        track.table_boxes = vec![mp4_full_box(b"stsd", stsd_version, 0, &body)];

        let track = only_track(&Mp4File::new(vec![track]));
        let EntryFields::Sound(SoundFields { extension, .. }) = track.entry.fields else {
            panic!("no sound entry");
        };
        assert_eq!(extension != SoundExtension::Absent, quicktime_fields);
        assert_eq!(track.entry.child(b"dOps"), Some(&dops[8..]));
    }
}

#[test]
fn a_text_entry_keeps_its_fixed_part_and_the_boxes_after_it() {
    let fixed = [7; 30];
    let ftab = mp4_box(b"ftab", &[0, 1, 0, 1, 5, b'S', b'e', b'r', b'i', b'f']);
    let timed_text = sample_entry(b"tx3g", &fixed, std::slice::from_ref(&ftab));
    let mp4s = sample_entry(b"mp4s", &[], &[mp4_full_box(b"esds", 0, 0, &[3])]);
    let unknown = sample_entry(b"stpp", b"urn:ns\0\0\0", &[]);

    for (entry, fields, boxes) in [
        (timed_text, fixed.to_vec(), 1),
        (mp4s, Vec::new(), 1),
        (unknown, b"urn:ns\0\0\0".to_vec(), 0),
    ] {
        let samples = vec![Mp4Sample::new(&[0, 0], 1000)];
        let track = Mp4Track::new(1, b"sbtl", entry, 1000, samples);
        let track = only_track(&Mp4File::new(vec![track]));
        assert_eq!(track.entry.fields, EntryFields::Other(fields));
        assert_eq!(track.entry.children().count(), boxes);
    }
}

#[test]
fn a_file_that_breaks_the_format_fails_naming_the_box() {
    let movie_error = |file: &Mp4File| match read(&file.bytes()) {
        Err(Mp4Error::Malformed { path, .. }) => path,
        other => panic!("{other:?}"),
    };

    let twice = Mp4File::new(vec![video(1, 2), audio(1, 2)]);
    assert_eq!(movie_error(&twice), "moov");

    let mut no_id = video(1, 2);
    no_id.track_id = 0;
    assert_eq!(movie_error(&Mp4File::new(vec![no_id])), "moov/trak[1]/tkhd");

    let mut timeless = audio(1, 2);
    timeless.timescale = 0;
    timeless.samples.clear();
    let file = Mp4File::new(vec![video(1, 2), timeless]);
    assert_eq!(movie_error(&file), "moov/trak[2]/mdia/mdhd");

    let mut short_sizes = video(1, 4);
    short_sizes.table_boxes = vec![mp4_full_box(b"stsz", 0, 0, &[0, 0, 0, 0, 0, 0, 0, 4, 0, 0])];
    assert_eq!(
        movie_error(&Mp4File::new(vec![short_sizes])),
        "moov/trak[1]/mdia/minf/stbl/stsz"
    );

    let mut undescribed = video(1, 2);
    undescribed.entries.clear();
    assert_eq!(
        movie_error(&Mp4File::new(vec![undescribed])),
        "moov/trak[1]/mdia/minf/stbl/stsd"
    );

    let mut overrun = video(1, 2);
    let mut stss = mp4_full_box(b"stss", 0, 0, &[0, 0, 0, 0]);
    stss[3] += 1;
    overrun.table_boxes = vec![stss];
    assert_eq!(
        movie_error(&Mp4File::new(vec![overrun])),
        "moov/trak[1]/mdia/minf/stbl/stss"
    );

    let mut tableless = video(1, 2);
    tableless.table_boxes = vec![mp4_box(b"stco", &[])];
    let bytes = Mp4File::new(vec![tableless]).bytes();
    assert!(matches!(read(&bytes), Err(Mp4Error::Malformed { .. })));
}

#[test]
fn a_file_without_an_ftyp_or_with_a_large_moov_header_is_read() {
    let mut file = Mp4File::new(vec![video(1, 5)]);
    file.brands = None;
    file.moov_first = true;
    let bytes = file.bytes();
    assert_eq!(read(&bytes).unwrap().tracks[0].tables.count(), 5);

    // the moov's own header in 16 bytes
    let moov_at = bytes.windows(4).position(|w| w == b"moov").unwrap() - 4;
    let moov_length = u32::from_be_bytes(bytes[moov_at..moov_at + 4].try_into().unwrap());
    let moov = &bytes[moov_at + 8..moov_at + moov_length as usize];
    let large = [
        &bytes[..moov_at],
        &mp4_large_box(b"moov", moov),
        &bytes[moov_at + moov_length as usize..],
    ]
    .concat();
    // the offsets now run 8 bytes short, which the walk does not mind
    let movie = read(&large).unwrap();
    assert_eq!(movie.tracks[0].tables.count(), 5);
    assert_eq!(movie.tracks[0].header.matrix, IDENTITY_MATRIX);
}
