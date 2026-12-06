use std::fs::File;
use std::io::{self, BufReader, Read, Write};
use std::process::ChildStdin;
use std::sync::mpsc::Receiver;

use muxkit::{write_feed_frame, write_feed_start};

use super::picture_count::{NalScanner, PictureCount};
use super::{CHUNK, DecodedTrack};
use crate::dovi::{
    Av1Source, Failure, IvfReader, Mp4Movie, Progress, Source, StreamBuf, StreamFormat, is_irap,
};
use crate::spec::VideoCodec;

/// Why the feed stopped short
#[derive(Debug)]
pub(crate) enum FeedFailure {
    /// The source could not be read, or it holds what the decode cannot
    /// handle
    Source(Failure),
    /// The decoder stopped taking the feed
    Write,
}

impl From<Failure> for FeedFailure {
    fn from(failure: Failure) -> FeedFailure {
        FeedFailure::Source(failure)
    }
}

impl From<io::Error> for FeedFailure {
    fn from(error: io::Error) -> FeedFailure {
        FeedFailure::Source(error.into())
    }
}

impl From<muxkit::Error> for FeedFailure {
    fn from(error: muxkit::Error) -> FeedFailure {
        FeedFailure::Source(error.into())
    }
}

/// Feeds `track` to `stdin`, and counts its pictures. A Matroska track goes
/// as a Matroska stream of its own, under the entry remuxkit's reader gives
/// of it. So does an MP4 track, under the entry remuxkit's MP4 reader makes
/// of it. Each frame of an MP4 track is a sample as the file stores it. A
/// bare stream goes as it is, and an IVF file frame by frame. `stdin` is
/// dropped at the end, which closes a child's stdin
pub(crate) fn feed(
    track: &DecodedTrack,
    stdin: impl Write,
    progress: &(dyn Fn(f32) + Sync),
) -> Result<PictureCount, FeedFailure> {
    let mut report = |share| progress(share);
    let mut count = PictureCount::default();
    match (track.format, track.codec) {
        (StreamFormat::Matroska, VideoCodec::Hevc) => {
            let (source, entry) = Source::matroska_feed(track.input, track.track)?;
            feed_hevc_blocks(source, &entry, track.name, stdin, &mut count, &mut report)?
        }
        (StreamFormat::Matroska, VideoCodec::Av1) => {
            let (source, entry) = Av1Source::matroska_feed(track.input, track.track)?;
            feed_av1_blocks(source, &entry, stdin, &mut count, &mut report)?
        }
        (StreamFormat::Mp4, VideoCodec::Hevc) => {
            let movie = Mp4Movie::open(track.input)?;
            let (source, entry) = movie.hevc_feed(track.track)?;
            feed_hevc_blocks(source, &entry, track.name, stdin, &mut count, &mut report)?
        }
        (StreamFormat::Mp4, VideoCodec::Av1) => {
            let movie = Mp4Movie::open(track.input)?;
            let (source, entry) = movie.av1_feed(track.track)?;
            feed_av1_blocks(source, &entry, stdin, &mut count, &mut report)?
        }
        (StreamFormat::Raw, _) => feed_stream(track, stdin, &mut count, &mut report)?,
        (StreamFormat::Ivf, _) => feed_ivf(track, stdin, &mut count, &mut report)?,
    }

    Ok(count)
}

/// Feeds the blocks of the HEVC `source` one frame a cluster, after the
/// TrackEntry data `entry`. `name` is how a message names the track. The
/// warnings of the read go into `count`
fn feed_hevc_blocks(
    mut source: Source<'_>,
    entry: &[u8],
    name: &str,
    mut stdin: impl Write,
    count: &mut PictureCount,
    report: &mut dyn FnMut(f32),
) -> Result<(), FeedFailure> {
    let mut bytes = Vec::new();
    write_feed_start(&mut bytes, source.timestamp_scale(), entry, crate::APP)?;
    let mut progress = Progress::new(source.len(), report);

    while let Some(block) = source.next()? {
        for nal in &block.nals {
            count.nal(nal, name)?;
        }

        let keyframe = is_irap(&block.nals);
        write_feed_frame(&mut bytes, block.timestamp, block.frame, keyframe);
        stdin.write_all(&bytes).map_err(|_| FeedFailure::Write)?;
        bytes.clear();
        progress.at(source.bytes_read());
    }

    count.read_warnings = source.take_warnings();

    Ok(())
}

/// Feeds the blocks of the AV1 `source` one frame a cluster, after the
/// TrackEntry data `entry`. Each block is one temporal unit. A block keeps
/// its keyframe flag, which the decoders of AV1 do not read. The warnings
/// of the read go into `count`
fn feed_av1_blocks(
    mut source: Av1Source<'_>,
    entry: &[u8],
    mut stdin: impl Write,
    count: &mut PictureCount,
    report: &mut dyn FnMut(f32),
) -> Result<(), FeedFailure> {
    let mut bytes = Vec::new();
    write_feed_start(&mut bytes, source.timestamp_scale(), entry, crate::APP)?;
    let mut progress = Progress::new(source.len(), report);

    while let Some(block) = source.next()? {
        count.temporal_unit();
        write_feed_frame(&mut bytes, block.timestamp, block.unit, block.keyframe);
        stdin.write_all(&bytes).map_err(|_| FeedFailure::Write)?;
        bytes.clear();
        progress.at(source.bytes_read());
    }

    count.read_warnings = source.take_warnings();

    Ok(())
}

/// Feeds the AV1 IVF file `track` one frame at a time, each frame as the
/// file holds it. Each frame is one temporal unit. The file header counts
/// no frames, as a writer that cannot seek leaves it. ffmpeg's demuxer
/// does not need the count
fn feed_ivf(
    track: &DecodedTrack,
    mut stdin: impl Write,
    count: &mut PictureCount,
    report: &mut dyn FnMut(f32),
) -> Result<(), FeedFailure> {
    let input = File::open(track.input)?;
    let len = input.metadata()?.len();
    let mut reader = IvfReader::new(BufReader::with_capacity(CHUNK, input))?;
    let mut bytes = reader.header().file_header();
    let mut progress = Progress::new(len, report);

    while let Some(frame) = reader.next_frame()? {
        count.temporal_unit();
        frame.write_to(&mut bytes);
        stdin.write_all(&bytes).map_err(|_| FeedFailure::Write)?;
        bytes.clear();
        progress.at(reader.bytes_read());
    }

    Ok(())
}

/// Feeds the bare stream `track` as it is, a chunk at a time
fn feed_stream(
    track: &DecodedTrack,
    mut stdin: impl Write,
    count: &mut PictureCount,
    report: &mut dyn FnMut(f32),
) -> Result<(), FeedFailure> {
    let mut input = File::open(track.input)?;
    let len = input.metadata()?.len();
    let mut progress = Progress::new(len, report);
    let mut scanner = NalScanner::default();
    let mut chunk = vec![0; CHUNK];
    let mut read = 0;

    loop {
        let n = input.read(&mut chunk)?;
        if n == 0 {
            break;
        }

        count_pictures(&mut scanner, count, &chunk[..n], track.name)?;
        stdin
            .write_all(&chunk[..n])
            .map_err(|_| FeedFailure::Write)?;
        read += n as u64;
        progress.at(read);
    }

    Ok(())
}

/// Feeds the bare stream sent in `chunks` and counts its pictures. The
/// stream ends when the sender of `chunks` is dropped. `name` is how a
/// message names the stream
pub(super) fn feed_sent_stream(
    name: &str,
    chunks: Receiver<StreamBuf>,
    mut stdin: ChildStdin,
) -> Result<PictureCount, FeedFailure> {
    let mut count = PictureCount::default();
    let mut scanner = NalScanner::default();
    for chunk in chunks {
        count_pictures(&mut scanner, &mut count, &chunk, name)?;
        stdin.write_all(&chunk).map_err(|_| FeedFailure::Write)?;
    }

    Ok(count)
}

/// Counts the pictures of `chunk`, the next bytes of a bare stream that
/// `scanner` reads. `name` is how a message names the stream
fn count_pictures(
    scanner: &mut NalScanner,
    count: &mut PictureCount,
    chunk: &[u8],
    name: &str,
) -> Result<(), Failure> {
    let mut counted = Ok(());
    scanner.scan(chunk, |nal| {
        if counted.is_ok() {
            counted = count.nal(nal, name);
        }
    });

    counted
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};

    use muxkit::ebml::{Header, children, find_child, uint_child};
    use muxkit::testing::{Element, block_group, cluster, simple_block, track_entry};
    use muxkit::{FrameBuf, id};

    use super::*;
    use crate::dovi::{
        Nal, NalBuf, TemporalUnitBuf, av1c, delimiter, file_of, hevc_entry, hidden, show_existing,
        shown, trail, unit,
    };
    use crate::extract::compressed;
    use crate::testing::av1::{IVF_HEADER, matroska_av1, write_ivf};
    use crate::testing::{
        Mp4Edit, Mp4File, Mp4Sample, Mp4Track, esds, hevc_frame, hvcc, mp4_box, sound_entry,
        visual_entry,
    };

    /// Where the file header of IVF counts its frames
    const IVF_FRAME_COUNT: std::ops::Range<usize> = 24..28;

    /// The `mdhd` timescale of the built MP4 video tracks
    const TIMESCALE: u32 = 24_000;

    /// A frame of 23.976 fps in `TIMESCALE` ticks
    const FRAME_TICKS: u32 = 1001;

    /// The duration of each AV1 unit of `av1_mp4`, in `TIMESCALE` ticks
    const AV1_UNIT_TICKS: u32 = 1000;

    /// `ticks` of `TIMESCALE` in whole nanoseconds, rounded toward 0
    fn nanos(ticks: u64) -> u64 {
        ticks * 1_000_000_000 / u64::from(TIMESCALE)
    }

    /// What a feed holds, read back as Matroska
    struct FedMatroska {
        timestamp_scale: u64,
        /// The data of the one TrackEntry
        entry: Vec<u8>,
        blocks: Vec<FedBlock>,
    }

    /// A block of a feed, read back
    #[derive(Debug, PartialEq)]
    struct FedBlock {
        time: u64,
        keyframe: bool,
        frame: FrameBuf,
    }

    impl FedMatroska {
        /// What `fed` holds. A feed is the EBML header, a Segment of unknown
        /// size, Info, Tracks, then clusters of one SimpleBlock each
        fn read(fed: &[u8]) -> FedMatroska {
            let ebml = Header::parse(fed).unwrap();
            let segment_at = ebml.len() + ebml.size.unwrap() as usize;
            let segment = Header::parse(&fed[segment_at..]).unwrap();
            assert_eq!((segment.id, segment.size), (id::SEGMENT, None));
            let top = children(&fed[segment_at + segment.len()..]).unwrap();

            let info = children(find_child(&top, id::INFO).unwrap().data).unwrap();
            let timestamp_scale = uint_child(&info, id::TIMESTAMP_SCALE).unwrap().unwrap();
            let tracks = children(find_child(&top, id::TRACKS).unwrap().data).unwrap();
            let [entry] = &tracks[..] else {
                panic!("one TrackEntry, got {}", tracks.len());
            };
            let clusters = top.iter().filter(|child| child.header.id == id::CLUSTER);
            let blocks = clusters.map(|cluster| {
                let fields = children(cluster.data).unwrap();
                let time = uint_child(&fields, id::TIMESTAMP).unwrap().unwrap();
                let block = find_child(&fields, id::SIMPLE_BLOCK).unwrap().data;
                // track 1 in one byte, the relative time 0 in two, the flags
                let [0x81, 0, 0, flags, ref frame @ ..] = *block else {
                    panic!("a SimpleBlock of track 1 at its cluster's time");
                };

                FedBlock {
                    time,
                    keyframe: flags & 0x80 != 0,
                    frame: frame.to_vec(),
                }
            });

            FedMatroska {
                timestamp_scale,
                entry: entry.data.to_vec(),
                blocks: blocks.collect(),
            }
        }

        /// The data of the field `field_id` of the TrackEntry
        fn entry_field(&self, field_id: u32) -> Vec<u8> {
            let fields = children(&self.entry).unwrap();
            let field = find_child(&fields, field_id);

            field
                .unwrap_or_else(|| panic!("no field {field_id:X}"))
                .data
                .to_vec()
        }
    }

    /// A key unit, a unit that hides two frames before it shows a third,
    /// and two units that each show a frame hidden before
    fn av1_units() -> Vec<TemporalUnitBuf> {
        vec![
            unit(&[delimiter(), shown()]),
            unit(&[delimiter(), hidden(), hidden(), shown()]),
            unit(&[delimiter(), show_existing()]),
            unit(&[delimiter(), show_existing()]),
        ]
    }

    /// The AV1 track of `input`, in `format`
    fn av1_track(input: &Path, format: StreamFormat) -> DecodedTrack<'_> {
        DecodedTrack {
            input,
            format,
            codec: VideoCodec::Av1,
            track: None,
            name: "video #0",
            uncropped: false,
            size: None,
        }
    }

    /// What the feed of `track` counts and writes
    fn fed(track: &DecodedTrack) -> (PictureCount, Vec<u8>) {
        let mut bytes = Vec::new();
        let count = feed(track, &mut bytes, &|_| {}).expect("the feed takes the track");

        (count, bytes)
    }

    /// An MP4 file of `av1_units`, a unit each `AV1_UNIT_TICKS`, written
    /// into `dir`. The first unit alone is a sync sample
    fn av1_mp4(dir: &Path) -> PathBuf {
        let samples = (av1_units().iter().enumerate())
            .map(|(n, unit)| Mp4Sample {
                sync: n == 0,
                ..Mp4Sample::new(unit, AV1_UNIT_TICKS)
            })
            .collect();
        let entry = visual_entry(b"av01", 64, 32, &[mp4_box(b"av1C", &av1c(0, &[]))]);
        let track = Mp4Track::new(1, b"vide", entry, TIMESCALE, samples);
        let path = dir.join("in.mp4");
        fs::write(&path, Mp4File::new(vec![track]).bytes()).unwrap();

        path
    }

    #[test]
    fn an_av1_track_counts_one_picture_a_temporal_unit_in_matroska_ivf_and_mp4() {
        let dir = tempfile::tempdir().unwrap();
        let matroska = dir.path().join("in.mkv");
        fs::write(&matroska, matroska_av1(&av1c(0, &[]), &av1_units())).unwrap();
        let ivf = dir.path().join("in.ivf");
        write_ivf(&ivf, IVF_HEADER, &av1_units());
        let mp4 = av1_mp4(dir.path());

        for (input, format) in [
            (&matroska, StreamFormat::Matroska),
            (&ivf, StreamFormat::Ivf),
            (&mp4, StreamFormat::Mp4),
        ] {
            let (count, _) = fed(&av1_track(input, format));
            assert_eq!((count.pictures, count.leading), (4, 0), "{format:?}");
        }

        // IVF goes as the file holds it, but for the frame count
        let (_, bytes) = fed(&av1_track(&ivf, StreamFormat::Ivf));
        let mut file = fs::read(&ivf).unwrap();
        file[IVF_FRAME_COUNT].fill(0);
        assert!(bytes == file, "the fed IVF differs from the file");

        // an MP4 track goes as Matroska, each sample a block that keeps its
        // time and its sync flag
        let (_, bytes) = fed(&av1_track(&mp4, StreamFormat::Mp4));
        let read_back = FedMatroska::read(&bytes);
        assert_eq!(read_back.entry_field(id::CODEC_ID), b"V_AV1");
        assert_eq!(read_back.entry_field(id::CODEC_PRIVATE), av1c(0, &[]));
        let expected: Vec<FedBlock> = (av1_units().into_iter().enumerate())
            .map(|(n, unit)| FedBlock {
                time: nanos(n as u64 * u64::from(AV1_UNIT_TICKS)),
                keyframe: n == 0,
                frame: unit,
            })
            .collect();
        assert_eq!(read_back.blocks, expected);
    }

    /// A unit of header `kind`, then a byte. A slice's byte starts its
    /// picture
    fn unit_of(kind: u8) -> NalBuf {
        vec![kind << 1, 0x01, 0xAA]
    }

    /// The samples of an HEVC video in decode order, each with its
    /// composition offset in ticks: an IDR, a P picture two frames on, the
    /// B picture between them, then a CRA. The IDR is shown a frame after
    /// its decode time
    fn hevc_samples() -> Vec<Mp4Sample> {
        let ticks = |frames: i32| frames * FRAME_TICKS as i32;
        let pictures = [(19, ticks(1)), (1, ticks(2)), (0, ticks(0)), (21, ticks(1))];

        (pictures.into_iter())
            .map(|(slice, offset)| {
                let units = [unit_of(35), unit_of(slice)];
                let units: Vec<Nal> = units.iter().map(Vec::as_slice).collect();
                Mp4Sample {
                    composition_offset: offset,
                    sync: is_irap(&units),
                    ..Mp4Sample::new(&hevc_frame(&units), FRAME_TICKS)
                }
            })
            .collect()
    }

    /// The `hvcC` of `hevc_mp4`'s video
    fn hevc_record() -> Vec<u8> {
        hvcc(&[
            &[0x40, 0x01, 0x0C],
            &[0x42, 0x01, 0x01],
            &[0x44, 0x01, 0xC0],
        ])
    }

    /// An MP4 file of an AAC track numbered 1 and of an HEVC track numbered
    /// 2 of `samples`, written into `dir`. `edits` is the video's edit list
    fn hevc_mp4(dir: &Path, samples: Vec<Mp4Sample>, edits: Option<Vec<Mp4Edit>>) -> PathBuf {
        let entry = visual_entry(b"hvc1", 64, 32, &[mp4_box(b"hvcC", &hevc_record())]);
        let mut video = Mp4Track::new(2, b"vide", entry, TIMESCALE, samples);
        video.edits = edits;
        video.ctts_version = 1;
        let aac = sound_entry(
            b"mp4a",
            0,
            2,
            16,
            48_000,
            &[esds(0x40, Some(&[0x11, 0x90]))],
        );
        let audio = Mp4Track::new(1, b"soun", aac, 48_000, vec![Mp4Sample::new(&[1; 3], 1024)]);
        let path = dir.join("in.mp4");
        fs::write(&path, Mp4File::new(vec![audio, video]).bytes()).unwrap();

        path
    }

    /// The HEVC MP4 track `track` of `input`
    fn hevc_track(input: &Path, track: Option<u64>) -> DecodedTrack<'_> {
        DecodedTrack {
            input,
            format: StreamFormat::Mp4,
            codec: VideoCodec::Hevc,
            track,
            name: "video #1",
            uncropped: false,
            size: None,
        }
    }

    /// The blocks of a feed of `hevc_samples` whose first shown frame is at
    /// 0: the samples in decode order, each at the time it is shown, an
    /// IRAP a keyframe. Each time is truncated to the nanosecond
    fn hevc_blocks_from_0() -> Vec<FedBlock> {
        let shown_at = [0, 2, 1, 3].map(|frames: u64| nanos(frames * u64::from(FRAME_TICKS)));

        (shown_at.into_iter().zip(hevc_samples()))
            .map(|(time, sample)| FedBlock {
                time,
                keyframe: sample.sync,
                frame: sample.bytes,
            })
            .collect()
    }

    /// The feed of an MP4 track is a Matroska stream of the entry remuxkit's
    /// reader makes of the track, at a timestamp scale of 1. Its blocks are
    /// the samples in decode order, at their times after the edit in
    /// nanoseconds, an IRAP a keyframe. The feed counts the track's pictures
    #[test]
    fn an_mp4_track_goes_as_a_matroska_stream_under_the_readers_entry() {
        let dir = tempfile::tempdir().unwrap();
        // one media edit starts the video at its first shown frame
        let edit = Mp4Edit::new(167, FRAME_TICKS.into());
        let input = hevc_mp4(dir.path(), hevc_samples(), Some(vec![edit]));
        for track in [Some(2), None] {
            let (count, bytes) = fed(&hevc_track(&input, track));
            assert_eq!((count.pictures, count.leading), (4, 0), "{track:?}");

            let read_back = FedMatroska::read(&bytes);
            assert_eq!(read_back.timestamp_scale, 1);
            let entry = children(&read_back.entry).unwrap();
            assert_eq!(uint_child(&entry, id::TRACK_NUMBER).unwrap(), Some(1));
            assert_eq!(uint_child(&entry, id::TRACK_UID).unwrap(), Some(2));
            assert_eq!(read_back.entry_field(id::CODEC_ID), b"V_MPEGH/ISO/HEVC");
            assert_eq!(read_back.entry_field(id::CODEC_PRIVATE), hevc_record());
            assert_eq!(read_back.blocks, hevc_blocks_from_0(), "{track:?}");
        }
    }

    /// An MP4 track whose earliest frame lies before 0 is moved to put that
    /// frame at 0, and fed
    #[test]
    fn an_mp4_track_that_starts_before_0_is_fed_from_0() {
        let dir = tempfile::tempdir().unwrap();
        // no edit list, and each picture shown two frames earlier than in
        // `hevc_samples`: the IDR a frame before 0
        let earlier = 2 * FRAME_TICKS as i32;
        let samples = (hevc_samples().into_iter())
            .map(|sample| Mp4Sample {
                composition_offset: sample.composition_offset - earlier,
                ..sample
            })
            .collect();
        let input = hevc_mp4(dir.path(), samples, None);

        let (count, bytes) = fed(&hevc_track(&input, None));
        assert_eq!((count.pictures, count.leading), (4, 0));
        assert_eq!(FedMatroska::read(&bytes).blocks, hevc_blocks_from_0());
    }

    /// An IDR slice that starts its picture
    const IDR: Nal = &[0x26, 0x01, 0xAF];

    /// A trailing picture's slice that starts its picture
    const TRAIL: Nal = &[0x02, 0x01, 0xD0];

    /// The HEVC track of the Matroska file `input`
    fn matroska_hevc_track(input: &Path) -> DecodedTrack<'_> {
        DecodedTrack {
            format: StreamFormat::Matroska,
            ..hevc_track(input, None)
        }
    }

    /// A Matroska track goes as remuxkit's reader gives it, under the entry
    /// that reader gives. The reader undoes header stripping. The frames go
    /// whole, under an entry without ContentEncodings, and the feed counts
    /// the pictures of the whole frames
    #[test]
    fn a_matroska_track_goes_decoded_under_the_entry_of_the_reader() {
        let dir = tempfile::tempdir().unwrap();
        let frames = [hevc_frame(&[IDR]), hevc_frame(&[TRAIL])];
        // every frame starts with the length's two zero bytes, which go
        let stripping = compressed(1, 3, &[0, 0]);
        let stripped = (frames.iter().zip([0, 40]))
            .map(|(frame, timecode)| simple_block(1, timecode, &frame[2..]))
            .collect();
        let input = dir.path().join("in.mkv");
        let file = file_of(
            vec![hevc_entry(1, vec![stripping])],
            vec![cluster(0, stripped)],
        );
        fs::write(&input, file).unwrap();

        let (count, bytes) = fed(&matroska_hevc_track(&input));
        assert_eq!(count.pictures, 2);
        let read_back = FedMatroska::read(&bytes);
        let entry = children(&read_back.entry).unwrap();
        assert!(find_child(&entry, id::CONTENT_ENCODINGS).is_none());
        let fed_frames: Vec<FrameBuf> = (read_back.blocks.into_iter())
            .map(|block| block.frame)
            .collect();
        assert_eq!(fed_frames, frames);
    }

    /// A block in a BlockGroup is a keyframe where the group names no
    /// ReferenceBlock, and the feed of an AV1 track flags it so.
    /// matroska-demuxer 0.8.1 states no flag of such a block, which the feed
    /// took for no keyframe [measured]
    #[test]
    fn the_feed_of_an_av1_track_flags_a_block_group_without_a_reference_block_as_a_keyframe() {
        let dir = tempfile::tempdir().unwrap();
        let av1 = track_entry(
            1,
            101,
            vec![
                Element::uint(id::TRACK_TYPE, 1),
                Element::Data(id::CODEC_ID, b"V_AV1".to_vec()),
                Element::Data(id::CODEC_PRIVATE, av1c(0, &[])),
            ],
        );
        let frame = unit(&[delimiter(), shown()]);
        let referring = Element::Data(id::REFERENCE_BLOCK, (-40_i8).to_be_bytes().to_vec());
        let blocks = vec![
            block_group(1, 0, &frame, Vec::new()),
            block_group(1, 40, &frame, vec![referring]),
        ];
        let input = dir.path().join("in.mkv");
        fs::write(&input, file_of(vec![av1], vec![cluster(0, blocks)])).unwrap();

        let (_, bytes) = fed(&av1_track(&input, StreamFormat::Matroska));
        let keyframes: Vec<bool> = (FedMatroska::read(&bytes).blocks.iter())
            .map(|block| block.keyframe)
            .collect();
        assert_eq!(keyframes, [true, false]);
    }

    /// A file that ends inside a block is fed up to that block, and the feed
    /// keeps the warning of its read. matroska-demuxer failed the feed
    /// [measured]
    #[test]
    fn a_file_cut_inside_a_block_is_fed_up_to_it_with_the_warning_of_the_read() {
        let dir = tempfile::tempdir().unwrap();
        let blocks = vec![
            simple_block(1, 0, &hevc_frame(&[IDR])),
            simple_block(1, 40, &hevc_frame(&[TRAIL])),
            simple_block(1, 80, &hevc_frame(&[&trail(0xD1)])),
        ];
        let whole = file_of(vec![hevc_entry(1, Vec::new())], vec![cluster(0, blocks)]);
        let input = dir.path().join("in.mkv");
        fs::write(&input, &whole[..whole.len() - 2]).unwrap();

        let (count, bytes) = fed(&matroska_hevc_track(&input));
        assert_eq!(count.pictures, 2);
        assert_eq!(FedMatroska::read(&bytes).blocks.len(), 2);
        assert_eq!(count.read_warnings.len(), 1, "{:?}", count.read_warnings);
    }

    /// An AV1 file that ends inside a block is fed up to that block, and the
    /// feed keeps the warning of its read. matroska-demuxer failed the feed
    /// [measured]
    #[test]
    fn an_av1_file_cut_inside_a_block_is_fed_up_to_it_with_the_warning_of_the_read() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.mkv");
        let whole = matroska_av1(&av1c(0, &[]), &av1_units());
        fs::write(&input, &whole[..whole.len() - 2]).unwrap();

        let (count, bytes) = fed(&av1_track(&input, StreamFormat::Matroska));
        assert_eq!(count.pictures, 3);
        assert_eq!(FedMatroska::read(&bytes).blocks.len(), 3);
        assert_eq!(count.read_warnings.len(), 1, "{:?}", count.read_warnings);
    }
}
