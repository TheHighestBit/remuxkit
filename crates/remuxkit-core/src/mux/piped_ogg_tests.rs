//! Opus, FLAC and Vorbis in Ogg, which ffmpeg reads, written by the muxer:
//! each packet at the samples of the packets before it, from 0, and each
//! entry and the tags as mkvmerge writes them. The frame lengths are those
//! the linked ffmpeg's encoders were asked for

use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::time::Duration;

use muxkit::ebml::{children, read_float, read_uint};
use muxkit::{TrackEntry, id};

use super::piped_sound_tests::{assert_counted, sound_alone_job, written};
use super::tests::{output, run};
use super::vorbis_times_tests::{clicks, mkvmerge_samples, vorbis_stream, xiph_laced};
use super::{Mux, MuxError, PipedClock, Source};
use crate::testing::{ffmpeg_to_file, ffprobe, ogg_page, ogg_pages_of, run_tool};

/// The nanoseconds of a second
const NANOS: u64 = 1_000_000_000;

/// Where an OpusHead states its pre-skip, 16 bits little-endian (RFC 7845,
/// 5.1)
const PRE_SKIP_AT: usize = 10;

/// The packets that end in the pages of the Ogg file at `path`, a file of
/// one stream: its segments of fewer than 255 bytes (RFC 3533, 6)
fn packets_in_pages(path: &Path) -> u64 {
    let file = std::fs::read(path).unwrap();
    let mut ends = 0;
    for page in ogg_pages_of(&file) {
        let segments = usize::from(file[page.start + 26]);
        let lacing = &file[page.start + 27..page.start + 27 + segments];
        ends += lacing.iter().filter(|segment| **segment < 255).count() as u64;
    }

    ends
}

/// The mux of the Ogg file at `path`, which keeps its one stream. The plan
/// passes on the count of the packets that end in the file's pages
fn ogg_job(path: PathBuf) -> Mux {
    let packets = packets_in_pages(&path);
    let mut job = sound_alone_job(path, None);
    let Source::Remuxed(remuxing) = &mut job.sources[0] else {
        unreachable!();
    };
    remuxing.clock = PipedClock::OggGranules;
    remuxing.ogg_packets = NonZeroU64::new(packets);

    job
}

/// A tone of `samples` at `rate` in `channels`, which the linked ffmpeg
/// encodes with `codec_args` into the Ogg file `name` in `dir`. Each page
/// holds 100 ms
fn ogg_tone(dir: &Path, name: &str, rate: u32, samples: u32, codec_args: &[&str]) -> PathBuf {
    let tone = format!("sine=frequency=440:sample_rate={rate}:duration=2");
    let trim = format!("atrim=end_sample={samples}");
    let args = [
        &["-f", "lavfi", "-i", &tone, "-af", &trim][..],
        codec_args,
        &["-page_duration", "100000", "-f", "ogg"],
    ];

    ffmpeg_to_file(dir, name, &args.concat())
}

/// The value of the child `child` of the Audio master of `entry`
fn of_audio(entry: &TrackEntry, child: id::Id) -> Option<&[u8]> {
    let audio = children(entry.child(id::AUDIO)?).unwrap();
    let field = audio.into_iter().find(|field| field.header.id == child)?;

    Some(field.data)
}

/// The packets of the Ogg file at `path` that its first pages hold, as
/// their segment tables lace them
fn first_packets(path: &Path, pages: usize) -> Vec<Vec<u8>> {
    let file = std::fs::read(path).unwrap();
    let mut packets = Vec::new();
    for page in ogg_pages_of(&file).into_iter().take(pages) {
        let segments = usize::from(file[page.start + 26]);
        let lacing = &file[page.start + 27..page.start + 27 + segments];
        let mut at = page.start + 27 + segments;
        let mut packet = Vec::new();
        for segment in lacing {
            packet.extend_from_slice(&file[at..at + usize::from(*segment)]);
            at += usize::from(*segment);
            if *segment < 255 {
                packets.push(std::mem::take(&mut packet));
            }
        }
    }

    packets
}

/// The pre-skip that the OpusHead `head` states, in samples at 48 kHz (RFC
/// 7845, 5.1)
fn pre_skip_of(head: &[u8]) -> u64 {
    u16::from_le_bytes([head[PRE_SKIP_AT], head[PRE_SKIP_AT + 1]]).into()
}

/// An Opus packet lasts its frames (RFC 6716, 3.1), and libopus writes
/// packets of the frame duration it is asked for. Packet `n` lies at `n`
/// packets from 0, as mkvmerge times it. A packet of 120 ms holds several
/// frames, and its TOC byte says so with frame count code 3 (RFC 6716,
/// 3.2.5). The packets hold a second at 48 kHz and the pre-skip, the last
/// one padded out
#[test]
fn an_opus_packet_lies_at_the_samples_of_the_packets_before_it() {
    let dir = tempfile::tempdir().unwrap();
    for (samples, frame_duration) in [
        (120, "2.5"),
        (480, "10"),
        (960, "20"),
        (2880, "60"),
        (5760, "120"),
    ] {
        let name = format!("{frame_duration}.opus");
        let codec = ["-c:a", "libopus", "-frame_duration", frame_duration];
        let path = ogg_tone(dir.path(), &name, 48_000, 48_000, &codec);
        let pre_skip = pre_skip_of(&first_packets(&path, 1)[0]);
        let job = ogg_job(path);

        assert_eq!(run(&job).unwrap(), Vec::<String>::new(), "{name}");

        let (_, scale, written) = written(&job);
        let packets = (48_000 + pre_skip).div_ceil(samples);
        assert_eq!(written.len() as u64, packets, "{name}");
        assert_counted(&written, samples, 48_000, scale, Duration::ZERO);
        if samples == 5760 {
            assert_eq!(written[0].bytes[0] & 0x03, 3, "a packet of several frames");
        }
    }
}

/// libopus pads the last packet out, and the last page's granule position
/// says how many samples end the stream (RFC 7845, 4.4). ffmpeg's stream
/// gives the padding as the block's DiscardPadding.
///
/// 47,522 samples and the pre-skip of 312 are 47,834. 50 packets of 960
/// samples hold 48,000, so the last one ends with 166 samples cut. mkvmerge
/// writes them as 3,458,334 ns, 166 / 48,000 s rounded up: it takes the
/// granule position's time, cut down, from the packets' time
/// (`src/input/r_ogm.cpp`). The last block lasts 794 samples, and states it
#[test]
fn the_last_opus_packet_states_its_padding_as_mkvmerge_rounds_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = ogg_tone(dir.path(), "cut.opus", 48_000, 47_522, &["-c:a", "libopus"]);
    let job = ogg_job(path);

    run(&job).unwrap();

    let mut file = output(&job);
    let scale = file.info().timestamp_scale;
    let mut packets = Vec::new();
    while let Some((_, packet)) = file.next_packet().unwrap() {
        packets.push((packet.time, packet.duration, packet.discard_padding));
    }
    assert_eq!(packets.len(), 50);
    let (time, lasts, padding) = *packets.last().unwrap();
    assert_eq!(padding, Some(3_458_334));
    let lasts = lasts.expect("the last block's duration").as_nanos();
    let samples = u128::from(794 * NANOS / 48_000);
    assert!(lasts.abs_diff(samples) <= u128::from(scale / 2), "{lasts}");
    assert!(time.as_nanos().abs_diff(49 * 20_000_000) <= u128::from(scale / 2));
    let padded = packets[..49]
        .iter()
        .filter(|(_, _, padding)| padding.is_some());
    assert_eq!(padded.count(), 0);
}

/// mkvmerge states an Opus track's pre-skip as its CodecDelay, 80 ms of
/// SeekPreRoll, and the input sample rate of the OpusHead as its
/// SamplingFrequency: 24 kHz for a file encoded from 24 kHz. A mono track
/// states no Channels, which is the default (RFC 9559, 5.1.4.1.29.3). Lossy
/// sound states no BitDepth, and Opus no DefaultDuration [measured]
#[test]
fn an_opus_entry_states_the_pre_skip_the_seek_pre_roll_and_the_input_rate() {
    let dir = tempfile::tempdir().unwrap();
    let codec = ["-ac", "1", "-c:a", "libopus"];
    let path = ogg_tone(dir.path(), "mono.opus", 24_000, 24_000, &codec);
    let head = first_packets(&path, 1).remove(0);
    let pre_skip = pre_skip_of(&head);
    let job = ogg_job(path);

    run(&job).unwrap();

    let (entry, ..) = written(&job);
    let uint = |child: id::Id| entry.child(child).map(|data| read_uint(data).unwrap());
    assert_eq!(uint(id::CODEC_DELAY), Some(pre_skip * NANOS / 48_000));
    assert_eq!(uint(id::SEEK_PRE_ROLL), Some(80_000_000));
    let rate = of_audio(&entry, id::SAMPLING_FREQUENCY).map(|data| read_float(data).unwrap());
    assert_eq!(rate, Some(24_000.0));
    assert_eq!(of_audio(&entry, id::CHANNELS), None);
    assert_eq!(of_audio(&entry, id::BIT_DEPTH), None);
    assert_eq!(entry.default_duration(), None);
    assert_eq!(entry.child(id::CODEC_PRIVATE), Some(&head[..]));
}

/// mkvmerge names an Opus track by its TITLE comment, and writes the
/// comments it knows as tags (`src/common/tags/vorbis.cpp`). ffmpeg's
/// stream holds every comment as a tag of the track, and the muxer leaves
/// them
#[test]
fn an_opus_streams_comments_give_the_name_and_the_tags_mkvmerge_writes() {
    let dir = tempfile::tempdir().unwrap();
    let codec = [
        "-c:a",
        "libopus",
        "-metadata",
        "TITLE=A title",
        "-metadata",
        "ARTIST=Испытание",
        "-metadata",
        "MYKEY=whatever",
    ];
    let path = ogg_tone(dir.path(), "tagged.opus", 48_000, 48_000, &codec);
    let job = ogg_job(path);

    run(&job).unwrap();

    let file = output(&job);
    let entry = &file.tracks()[0];
    assert_eq!(entry.child(id::NAME), Some(&b"A title"[..]));
    let tags = file.tags().unwrap();
    let simple = tags.simple_tags_of_track(entry.uid().unwrap());
    let names: Vec<&str> = simple.iter().map(|(name, _)| name.as_str()).collect();
    assert!(names.contains(&"ARTIST"), "{names:?}");
    assert!(!names.contains(&"MYKEY"), "{names:?}");
    assert!(!names.contains(&"TITLE"), "{names:?}");
}

/// A FLAC frame lies at the samples of the frames before it, as a FLAC
/// file's does. The stream is encoded in frames of 4608 samples at 44.1
/// kHz. The DefaultDuration is one frame, cut down to a
/// nanosecond, and the last frame lasts the 44,100 - 9 × 4608 = 2628
/// samples left, as its header states.
///
/// The CodecPrivate is the stream's header packets as mkvmerge writes them:
/// the first one from its `fLaC` marker on, then each one after it
/// (`src/input/r_ogm_flac.cpp`). mkvmerge reads no name, language or tags
/// of a FLAC stream's comments, which the CodecPrivate holds [measured]
#[test]
fn a_flac_streams_frames_lie_at_their_samples_and_its_header_is_the_codec_private() {
    let dir = tempfile::tempdir().unwrap();
    let codec = [
        "-c:a",
        "flac",
        "-frame_size",
        "4608",
        "-metadata",
        "TITLE=A title",
    ];
    let path = ogg_tone(dir.path(), "tone.oga", 44_100, 44_100, &codec);
    let headers = first_packets(&path, 2);
    let job = ogg_job(path);

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    let (entry, scale, packets) = written(&job);
    assert_eq!(packets.len(), 10);
    assert_counted(&packets, 4608, 44_100, scale, Duration::ZERO);
    let lasts = packets.last().unwrap().duration.unwrap().as_nanos();
    assert!(lasts.abs_diff(59_591_836) <= u128::from(scale / 2));
    assert_eq!(
        entry.default_duration(),
        Some(Duration::from_nanos(104_489_795))
    );
    let private = [&headers[0][9..], &headers[1][..]].concat();
    assert_eq!(entry.codec_private(), Some(&private[..]));
    assert!(private.starts_with(b"fLaC"));
    assert_eq!(entry.child(id::NAME), None);
    assert_eq!(entry.child(id::LANGUAGE), Some(&b"und"[..]));
    let uid = entry.uid().unwrap();
    let tags = output(&job)
        .tags()
        .map(|tags| tags.simple_tags_of_track(uid));
    let written: Vec<String> = tags.into_iter().flatten().map(|(name, _)| name).collect();
    assert!(
        written.iter().all(|name| !name.contains("TITLE")),
        "{written:?}"
    );
}

/// A page missing from the middle of a file puts the Opus packets after it
/// later in ffmpeg's stream than the samples before them end. The FLAC
/// frames after it do not follow the frame numbers before them. The read
/// fails by name, of Opus and of FLAC
#[test]
fn a_file_with_a_page_taken_out_fails() {
    let dir = tempfile::tempdir().unwrap();
    for (name, codec, rule) in [
        ("hole.opus", "libopus", "times jump"),
        ("hole.oga", "flac", "expected frame number"),
    ] {
        let path = ogg_tone(dir.path(), name, 48_000, 96_000, &["-c:a", codec]);
        let file = std::fs::read(&path).unwrap();
        let pages = ogg_pages_of(&file);
        let kept = pages
            .iter()
            .enumerate()
            .filter(|(nth, _)| *nth != pages.len() / 2);
        let holed: Vec<u8> = kept
            .flat_map(|(_, page)| file[page.clone()].to_vec())
            .collect();
        std::fs::write(&path, holed).unwrap();

        match run(&ogg_job(path)) {
            Err(MuxError::Failed(reason)) => {
                assert!(reason.contains(rule), "{name}: {reason}");
            }
            other => panic!("{name}: {other:?}"),
        }
    }
}

/// mkvmerge states the duration of a track's last block where the block
/// cuts no samples too [measured]. 47,688 samples and libopus's pre-skip
/// fill 50 packets of 960 samples, the last one whole. The last block lasts
/// 20 ms, and no other block states a duration
#[test]
fn the_last_opus_block_states_its_duration_where_it_cuts_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = ogg_tone(
        dir.path(),
        "whole.opus",
        48_000,
        47_688,
        &["-c:a", "libopus"],
    );
    let pre_skip = pre_skip_of(&first_packets(&path, 1)[0]);
    assert_eq!((47_688 + pre_skip) % 960, 0, "a last packet that is whole");
    let job = ogg_job(path);

    run(&job).unwrap();

    let mut file = output(&job);
    let scale = file.info().timestamp_scale;
    let mut packets = Vec::new();
    while let Some((_, packet)) = file.next_packet().unwrap() {
        packets.push((packet.duration, packet.discard_padding));
    }
    let (last, padding) = packets.pop().unwrap();
    assert_eq!(padding, None);
    let last = last.expect("the last block's duration").as_nanos();
    assert!(last.abs_diff(20_000_000) <= u128::from(scale / 2), "{last}");
    assert!(packets.iter().all(|(lasts, _)| lasts.is_none()));
}

/// An OpusTags packet of `comments`, each `NAME=value` (RFC 7845, 5.2)
fn opus_tags(comments: &[&str]) -> Vec<u8> {
    let vendor = b"a vendor";
    let mut tags = b"OpusTags".to_vec();
    tags.extend((vendor.len() as u32).to_le_bytes());
    tags.extend(vendor);
    tags.extend((comments.len() as u32).to_le_bytes());
    for comment in comments {
        tags.extend((comment.len() as u32).to_le_bytes());
        tags.extend(comment.as_bytes());
    }
    tags
}

/// mkvmerge names an Opus track by the last of its TITLE comments
/// (`src/common/tags/vorbis.cpp`). ffmpeg joins each TITLE with `;`
/// (`libavformat/oggparsevorbis.c`). The test writes the OpusTags page of a
/// file the linked ffmpeg encoded anew, with two TITLE comments
#[test]
fn an_opus_track_is_named_by_its_last_title_comment() {
    let dir = tempfile::tempdir().unwrap();
    let path = ogg_tone(
        dir.path(),
        "titled.opus",
        48_000,
        48_000,
        &["-c:a", "libopus"],
    );
    let file = std::fs::read(&path).unwrap();
    let pages = ogg_pages_of(&file);
    // the serial number lies at bytes 14 to 17 of a page (RFC 3533, 6)
    let at = pages[1].start + 14;
    let serial = u32::from_le_bytes([file[at], file[at + 1], file[at + 2], file[at + 3]]);
    let tags = opus_tags(&["TITLE=first", "TITLE=second"]);
    let page = ogg_page(0, 0, serial, 1, &[&tags]);
    let titled = [&file[pages[0].clone()], &page, &file[pages[2].start..]].concat();
    std::fs::write(&path, titled).unwrap();
    let job = ogg_job(path);

    run(&job).unwrap();

    let file = output(&job);
    assert_eq!(file.tracks()[0].child(id::NAME), Some(&b"second"[..]));
}

/// mkvmerge reads no chapters, name or language of a FLAC stream's comments
/// in Ogg (`src/input/r_ogm.cpp`). ffmpeg's stream has the CHAPTER comments
/// as chapters and the LANGUAGE comment as the track's language [measured].
/// The output has neither
#[test]
fn a_flac_streams_chapter_and_language_comments_give_no_chapters_and_no_language() {
    let dir = tempfile::tempdir().unwrap();
    let codec = [
        "-c:a",
        "flac",
        "-metadata",
        "CHAPTER001=00:00:00.000",
        "-metadata",
        "CHAPTER001NAME=An intro",
        "-metadata",
        "CHAPTER002=00:00:00.500",
        "-metadata",
        "CHAPTER002NAME=The rest",
        "-metadata",
        "LANGUAGE=ger",
    ];
    let path = ogg_tone(dir.path(), "chapters.oga", 44_100, 44_100, &codec);
    let job = ogg_job(path);

    run(&job).unwrap();

    let file = output(&job);
    assert!(file.chapters().is_none());
    assert_eq!(file.tracks()[0].child(id::LANGUAGE), Some(&b"und"[..]));
}

/// The fixture `piped-ogg/clicks.ogg`, copied into `dir`
fn clicks_in(dir: &Path) -> PathBuf {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/piped-ogg");
    let path = dir.join("clicks.ogg");
    std::fs::copy(fixtures.join("clicks.ogg"), &path).unwrap();

    path
}

/// mkvmerge times a Vorbis packet at the samples of the packets before it,
/// from 0. Packet 0 lasts a quarter of its block, and each later packet a
/// quarter of its block and of the block before it
/// (`src/output/p_vorbis.cpp`). Each time is cut down to a nanosecond. The
/// fixture's blocks are of 256 and 2048 samples, a short one first.
///
/// The last block lasts its whole length, and states it. No block states a
/// DiscardPadding, as mkvmerge cuts no samples. The CodecPrivate is the
/// stream's three headers in Xiph lacing, the comment header without its
/// comments: its vendor string, a count of 0 and the framing bit
/// (`src/input/r_ogm.cpp`) [measured]
#[test]
fn a_vorbis_packet_lies_at_mkvmerges_count_and_the_last_block_lasts_whole() {
    let dir = tempfile::tempdir().unwrap();
    let (headers, packets) = clicks();
    let blocks: Vec<u64> = packets.iter().map(|(_, block)| *block).collect();
    let samples = mkvmerge_samples(&blocks);
    let job = ogg_job(clicks_in(dir.path()));

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    let mut file = output(&job);
    let scale = u128::from(file.info().timestamp_scale);
    let [ident, comment, setup] = headers.packets.clone();
    // the start, `vorbis`, and the vendor string behind its length
    let vendor = u32::from_le_bytes(comment[7..11].try_into().unwrap()) as usize;
    let without_comments = [&comment[..11 + vendor], &[0, 0, 0, 0, 1]].concat();
    let private = file.tracks()[0].codec_private().map(<[u8]>::to_vec);
    assert_eq!(private, Some(xiph_laced(&[ident, without_comments, setup])));
    let mut written = Vec::new();
    while let Some((_, packet)) = file.next_packet().unwrap() {
        assert_eq!(packet.discard_padding, None);
        written.push((packet.time, packet.duration));
    }
    assert_eq!(written.len(), packets.len());
    let mut counted = 0;
    for (n, (time, _)) in written.iter().enumerate() {
        let expected = u128::from(counted * NANOS / 44_100);
        assert!(
            time.as_nanos().abs_diff(expected) <= scale / 2,
            "packet {n}"
        );
        counted += samples[n];
    }
    let (_, last) = written.pop().unwrap();
    let whole = u128::from(*samples.last().unwrap() * NANOS / 44_100);
    let last = last.expect("the last block's duration").as_nanos();
    assert!(last.abs_diff(whole) <= scale / 2, "{last}");
    assert!(written.iter().all(|(_, lasts)| lasts.is_none()));
}

/// mkvmerge names a Vorbis track by its TITLE comment, and writes the
/// comments it knows as tags, as of an Opus track
/// (`src/common/tags/vorbis.cpp`). The test copies the fixture onto one page
/// with the comments the linked ffmpeg writes
#[test]
fn a_vorbis_streams_comments_give_the_name_and_the_tags_mkvmerge_writes() {
    let dir = tempfile::tempdir().unwrap();
    let clicks = clicks_in(dir.path()).to_string_lossy().into_owned();
    let args = [
        "-i",
        &clicks,
        "-c",
        "copy",
        "-page_duration",
        "10000000",
        "-metadata",
        "TITLE=A title",
        "-metadata",
        "DATE=2001",
        "-f",
        "ogg",
    ];
    let path = ffmpeg_to_file(dir.path(), "tagged.ogg", &args);
    let job = ogg_job(path);

    run(&job).unwrap();

    let file = output(&job);
    let entry = &file.tracks()[0];
    assert_eq!(entry.child(id::NAME), Some(&b"A title"[..]));
    let simple = file
        .tags()
        .unwrap()
        .simple_tags_of_track(entry.uid().unwrap());
    assert!(
        simple.contains(&("DATE_RECORDED".to_owned(), "2001".to_owned())),
        "{simple:?}"
    );
    assert!(simple.iter().all(|(name, _)| name != "DATE"), "{simple:?}");
}

/// Each page of the Ogg file `file`: its flags, its granule position, its
/// serial number and the packets it holds, each whole (RFC 3533, 6)
fn pages_with_packets(file: &[u8]) -> Vec<(u8, i64, u32, Vec<Vec<u8>>)> {
    let mut pages = Vec::new();
    for page in ogg_pages_of(file) {
        let header = &file[page.start..page.start + 27];
        let granule = i64::from_le_bytes(header[6..14].try_into().unwrap());
        let serial = u32::from_le_bytes(header[14..18].try_into().unwrap());
        let segments = usize::from(header[26]);
        let lacing = &file[page.start + 27..page.start + 27 + segments];
        assert!(
            lacing.last().is_some_and(|last| *last < 255),
            "a page of whole packets"
        );
        let mut at = page.start + 27 + segments;
        let mut packets = Vec::new();
        let mut packet = Vec::new();
        for segment in lacing {
            packet.extend_from_slice(&file[at..at + usize::from(*segment)]);
            at += usize::from(*segment);
            if *segment < 255 {
                packets.push(std::mem::take(&mut packet));
            }
        }
        pages.push((header[5], granule, serial, packets));
    }

    pages
}

/// `pages`, each with its flags, its granule position, its serial number and
/// its packets, written one after another from sequence number 0
fn written_pages(pages: &[(u8, i64, u32, Vec<Vec<u8>>)]) -> Vec<Vec<u8>> {
    let pages = pages.iter().enumerate();

    pages
        .map(|(sequence, (flags, granule, serial, packets))| {
            let packets: Vec<&[u8]> = packets.iter().map(Vec::as_slice).collect();
            ogg_page(*flags, *granule, *serial, sequence as u32, &packets)
        })
        .collect()
}

/// ffmpeg leaves out a page whose CRC does not match
/// (`libavformat/oggdec.c`). The probe counts the packets that end in such a
/// page. The test moves the fixture's first audio packet onto a page of its
/// own, at granule position 0, and breaks that page's CRC. ffmpeg's stream
/// then gives one packet fewer than the pages end, and the read fails by
/// name
#[test]
fn a_vorbis_file_whose_pipe_gives_a_packet_fewer_than_its_pages_end_fails() {
    let dir = tempfile::tempdir().unwrap();
    let path = clicks_in(dir.path());
    let mut pages = pages_with_packets(&std::fs::read(&path).unwrap());
    // the third page holds the first audio packets
    let (flags, granule, serial, mut packets) = pages.remove(2);
    let rest = packets.split_off(1);
    pages.insert(2, (flags, granule, serial, rest));
    pages.insert(2, (flags, 0, serial, packets));
    let mut file = written_pages(&pages);
    // the CRC field lies at bytes 22 to 25 of a page
    file[2][22] ^= 0xFF;
    std::fs::write(&path, file.concat()).unwrap();

    match run(&ogg_job(path)) {
        Err(MuxError::Failed(reason)) => {
            assert!(
                reason.contains("packets of the Ogg file, expected"),
                "{reason}"
            );
        }
        other => panic!("{other:?}"),
    }
}

/// The granule position of each page of the Ogg file at `path`
fn granules(path: &Path) -> Vec<i64> {
    let file = std::fs::read(path).unwrap();
    let pages = pages_with_packets(&file).into_iter();

    pages.map(|(_, granule, ..)| granule).collect()
}

/// ffmpeg's copy of a Vorbis stream out of Matroska writes each page's
/// granule position from the packets' times in whole milliseconds. The
/// fixture's copy has each audio page's position 103 to 485 samples later
/// than the fixture's [measured]. mkvmerge reads no granule position of a
/// Vorbis stream. The copy's packets lie at mkvmerge's count
/// (`src/output/p_vorbis.cpp`), as the fixture's do
#[test]
fn a_vorbis_copy_out_of_matroska_lies_at_mkvmerges_count() {
    let dir = tempfile::tempdir().unwrap();
    let clicks_path = clicks_in(dir.path());
    let fixture = clicks_path.to_string_lossy().into_owned();
    let mkv = ffmpeg_to_file(dir.path(), "clicks.mkv", &["-i", &fixture, "-c", "copy"]);
    let mkv = mkv.to_string_lossy().into_owned();
    let args = [
        "-i",
        &mkv,
        "-c",
        "copy",
        "-page_duration",
        "100000",
        "-f",
        "ogg",
    ];
    let copy = ffmpeg_to_file(dir.path(), "copy.ogg", &args);
    let (copied, fixtures) = (granules(&copy), granules(&clicks_path));
    assert_eq!(copied.len(), fixtures.len());
    assert!(
        copied[2..]
            .iter()
            .zip(&fixtures[2..])
            .all(|(copy, fixture)| copy > fixture)
    );
    let (_, packets) = clicks();
    let job = ogg_job(copy);

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    assert_at_mkvmerges_count(&job, &packets);
}

/// Asserts that the output of `job` holds `packets`, each a Vorbis packet
/// at 44.1 kHz with its block size, at mkvmerge's count from 0
/// (`src/output/p_vorbis.cpp`), to the tick of the output's scale
fn assert_at_mkvmerges_count(job: &Mux, packets: &[(Vec<u8>, u64)]) {
    let blocks: Vec<u64> = packets.iter().map(|(_, block)| *block).collect();
    let samples = mkvmerge_samples(&blocks);
    let (_, scale, written) = written(job);
    assert_eq!(written.len(), packets.len());
    let mut counted = 0;
    for (n, (packet, (bytes, _))) in written.iter().zip(packets).enumerate() {
        assert_eq!(&packet.bytes, bytes, "packet {n}");
        let expected = u128::from(counted * NANOS / 44_100);
        let off = packet.time.as_nanos().abs_diff(expected);
        assert!(off <= u128::from(scale / 2), "packet {n} lies {off} ns off");
        counted += samples[n];
    }
}

/// The times of the packets of ffmpeg's read of the file at `path`, in the
/// ticks of the stream's time base, as the linked ffprobe prints them
fn ffmpegs_packet_times(path: &Path) -> Vec<i64> {
    let path = path.to_string_lossy();
    let args = [
        "-v",
        "error",
        "-show_entries",
        "packet=pts",
        "-of",
        "csv=p=0",
        &path,
    ];
    let (printed, _) = run_tool(&ffprobe(), &args);
    let lines = printed.lines().filter(|line| !line.trim().is_empty());

    lines
        .map(|line| line.split(',').next().unwrap().trim().parse().unwrap())
        .collect()
}

/// The Ogg file at `path` with the granule position of each page that ends
/// audio, each one above 0, moved by `samples`
fn move_granules(path: &Path, samples: i64) {
    let mut pages = pages_with_packets(&std::fs::read(path).unwrap());
    for (_, granule, ..) in &mut pages {
        if *granule > 0 {
            *granule += samples;
        }
    }

    std::fs::write(path, written_pages(&pages).concat()).unwrap();
}

/// ffmpeg's copy of the fixture from 0.5 s, on pages of 100 ms, starts
/// inside a page. ffmpeg's read of the copy has its first packet before 0.
/// mkvmerge reads no granule position of a Vorbis stream. Every packet lies
/// at mkvmerge's count from 0
#[test]
fn a_vorbis_stream_cut_by_ffmpeg_lies_at_mkvmerges_count_from_0() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = clicks_in(dir.path()).to_string_lossy().into_owned();
    let args = [
        "-ss",
        "0.5",
        "-i",
        &fixture,
        "-c",
        "copy",
        "-page_duration",
        "100000",
        "-f",
        "ogg",
    ];
    let cut = ffmpeg_to_file(dir.path(), "cut.ogg", &args);
    let times = ffmpegs_packet_times(&cut);
    assert!(times[0] < 0, "{times:?}");
    let (_, packets) = vorbis_stream(&cut);
    let job = ogg_job(cut);

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    assert_at_mkvmerges_count(&job, &packets);
}

/// The fixture with each audio page's granule position 100 samples earlier.
/// mkvmerge reads no granule position of a Vorbis stream. ffmpeg's stream
/// has packet 0 before 0. Every packet lies at mkvmerge's count from 0, as
/// the fixture's do
#[test]
fn a_vorbis_stream_whose_granule_positions_lie_early_lies_at_mkvmerges_count() {
    let dir = tempfile::tempdir().unwrap();
    let path = clicks_in(dir.path());
    move_granules(&path, -100);
    let times = ffmpegs_packet_times(&path);
    assert!(times[0] < 0, "{times:?}");
    let (_, packets) = clicks();
    let job = ogg_job(path);

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    assert_at_mkvmerges_count(&job, &packets);
}

/// An Opus file whose granule positions lie 100 ms earlier than its samples
/// has its first packets before 0 in ffmpeg's stream. The read takes no
/// packet before 0 of an Opus or a FLAC stream, and fails by name. ffmpeg's
/// stream of such a FLAC file goes back in time after its first page
#[test]
fn an_opus_or_flac_packet_before_0_fails() {
    let dir = tempfile::tempdir().unwrap();
    let opus = ogg_tone(
        dir.path(),
        "early.opus",
        48_000,
        48_000,
        &["-c:a", "libopus"],
    );
    move_granules(&opus, -4800);
    assert!(ffmpegs_packet_times(&opus)[0] < 0);
    let flac = PathBuf::from(flac_tone(dir.path()));
    move_granules(&flac, -441_000);

    match run(&ogg_job(opus)) {
        Err(MuxError::Failed(reason)) => assert!(reason.contains("before 0"), "{reason}"),
        other => panic!("{other:?}"),
    }
    assert!(matches!(run(&ogg_job(flac)), Err(MuxError::Failed(_))));
}

/// ffmpeg states a SamplingFrequency of 8000 Hz, and the read leaves it out
/// of the entry, as mkvmerge writes it. An Audio master that states none is
/// at 8000 Hz (RFC 9559, 5.1.4.1.29.1). The frames of 1024 samples lie
/// 128 ms apart, and the last one lasts the 8000 - 7 × 1024 = 832 samples
/// left, 104 ms
#[test]
fn a_flac_stream_at_8_khz_lies_at_matroskas_default_rate() {
    let dir = tempfile::tempdir().unwrap();
    let codec = ["-c:a", "flac", "-frame_size", "1024"];
    let path = ogg_tone(dir.path(), "8k.oga", 8000, 8000, &codec);
    let job = ogg_job(path);

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    let (_, scale, packets) = written(&job);
    assert_eq!(packets.len(), 8);
    assert_counted(&packets, 1024, 8000, scale, Duration::ZERO);
    let lasts = packets.last().unwrap().duration.unwrap().as_nanos();
    assert!(
        lasts.abs_diff(104_000_000) <= u128::from(scale / 2),
        "{lasts}"
    );
}

/// Two seconds of a stereo tone at 44.1 kHz in FLAC, which the linked
/// ffmpeg encodes in frames of 4608 samples into the Ogg file `tone.oga`
/// in `dir`
fn flac_tone(dir: &Path) -> String {
    let codec = ["-ac", "2", "-c:a", "flac", "-frame_size", "4608"];
    let path = ogg_tone(dir, "tone.oga", 44_100, 88_200, &codec);

    path.to_string_lossy().into_owned()
}

/// ffmpeg's copy of a FLAC stream out of Matroska writes each page's
/// granule position from the frames' times in whole milliseconds. Its
/// frames keep their numbers, from 0. Each frame of 4608 samples lies at the
/// samples of the frames before it
#[test]
fn a_flac_copy_out_of_matroska_lies_at_its_frames_samples() {
    let dir = tempfile::tempdir().unwrap();
    let tone = flac_tone(dir.path());
    let mkv = ffmpeg_to_file(dir.path(), "tone.mkv", &["-i", &tone, "-c", "copy"]);
    let mkv = mkv.to_string_lossy().into_owned();
    let args = ["-i", &mkv, "-c", "copy", "-f", "ogg"];
    let copy = ffmpeg_to_file(dir.path(), "copy.oga", &args);
    let job = ogg_job(copy);

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    let (_, scale, packets) = written(&job);
    assert_eq!(packets.len(), 20);
    assert_counted(&packets, 4608, 44_100, scale, Duration::ZERO);
}

/// ffmpeg's copy from 1.3 s starts at the frame that holds 1.3 s, not at
/// frame 0. The read fails by name at the first frame
#[test]
fn a_flac_stream_that_does_not_start_at_frame_0_fails() {
    let dir = tempfile::tempdir().unwrap();
    let tone = flac_tone(dir.path());
    let args = ["-ss", "1.3", "-i", &tone, "-c", "copy", "-f", "ogg"];
    let cut = ffmpeg_to_file(dir.path(), "cut.oga", &args);

    match run(&ogg_job(cut)) {
        Err(MuxError::Failed(reason)) => {
            assert!(reason.contains("FLAC frame 0 has frame number"), "{reason}");
        }
        other => panic!("{other:?}"),
    }
}

/// The tone's granule positions moved 10 s later. Its frames are numbered from
/// 0, and its pages count the stream from 10 s. ffmpeg's stream has the
/// second page's first frame 10 s after the frames before it. mkvmerge times
/// the frames by the pages, from 10 s. The read fails by name
#[test]
fn a_flac_stream_whose_pages_count_from_another_start_fails() {
    let dir = tempfile::tempdir().unwrap();
    let path = PathBuf::from(flac_tone(dir.path()));
    move_granules(&path, 441_000);

    match run(&ogg_job(path)) {
        Err(MuxError::Failed(reason)) => {
            assert!(reason.contains("do not match its FLAC frames"), "{reason}")
        }
        other => panic!("{other:?}"),
    }
}
