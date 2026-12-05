use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::panic;
use std::path::Path;

use muxkit::{Frame, FrameBuf};

use super::av1::av1_track_start;
use super::mkvmerge_codecs::{
    mkvmerge_packetizes_audio, mkvmerge_packetizes_video, mkvmerge_pcm_type, mkvmerge_reads_as_pcm,
};
use super::mp4_answers::{MkvmergeMislabel, Mp4Facts, Mp4Refusal, UnreadByMkvmerge};
use super::types::FragmentedTrack;
use super::{
    FfprobeMembers, FfprobeValue, MediaInfo, ProjectionPose, RpuInfo, Track, TrackHeader,
    TrackStart, member,
};
use crate::dovi::hevc_start_of_record;
use crate::mp4::{
    self, Colour, EditList, EntryError, EntryRefusal, MatroskaEntry, MediaFacts, Move, Movie,
    Mp4Error, Packing, PayloadChange, Refusal, TrackClock, colr_colour, display_size,
    projection_pose, specified_colour,
};
use crate::spec::VideoCodec;

/// The most bytes of a video track's first frame the probe reads
const MOST_FIRST_FRAME_BYTES: u64 = 64 << 20;

/// The bytes of a `tx3g` or QuickTime `text` sample of no text: its 16-bit
/// length alone.
/// mkvmerge drops such a sample, as it drops one whose length is 0
/// (`timed_text_to_text_utf8_converter.cpp:28-37`)
const EMPTY_TEXT_BYTES: u64 = 2;

/// What the probe reads of one track of an MP4 file itself
#[derive(Debug)]
pub(super) struct Mp4TrackRead {
    /// The `tkhd` track_ID
    track_id: u32,
    /// The Matroska CodecID of the track's entry. `None` for a track whose
    /// entry the reader refuses
    codec_id: Option<&'static str>,
    /// The blocks the track's edit keeps. A `tx3g` or QuickTime `text`
    /// sample of 2 bytes or fewer makes none. The probe does not read the
    /// samples' bytes. So a
    /// `tx3g` text of blanks and line breaks alone counts, though the
    /// reader and mkvmerge make no block of it. `None` for a track the
    /// reader refuses
    frames: Option<u64>,
    /// From `udta/name`
    title: Option<String>,
    /// From `tkhd`'s matrix times the movie's
    pose: Option<ProjectionPose>,
    /// From the `colr` of the track's sample entry
    colour: Option<Colour>,
    /// The entry's (`VideoFacts::display_size`), or else `tkhd`'s width and
    /// height (`mp4::display_size`)
    display_size: Option<(u32, u32)>,
    /// What the reader serves of the track
    facts: Mp4Facts,
    /// Where the track's first kept block lies, and what the start of an
    /// HEVC or AV1 track's stream says
    start: TrackStart,
    /// The track's file is fragmented
    of_fragmented_file: bool,
}

/// Where the first block an MP4 track's edit keeps lies. The probe reads
/// the track's first frame from it
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct FirstKeptBlock {
    /// Where the block's bytes start in the file
    pub(super) offset: u64,
    /// The middle of the block's display in the track's media, in
    /// nanoseconds. `None` for the track's first block
    pub(super) middle_in_media_nanos: Option<i64>,
}

/// Each track of the MP4 file `input` as remuxkit's reader reads it. Fails
/// with the reader's error when it reads none of them
pub(super) fn read_mp4_tracks(input: &Path) -> Result<Vec<Mp4TrackRead>, Mp4Error> {
    read_tracks_from(&mut File::open(input)?)
}

/// Each track of the MP4 file on `input`, as `read_mp4_tracks` reads them
pub(super) fn read_tracks_from<R: Read + Seek>(
    input: &mut R,
) -> Result<Vec<Mp4TrackRead>, Mp4Error> {
    let movie = Movie::read(input)?;

    (movie.tracks.iter())
        .map(|track| read_track(&movie, track, input))
        .collect()
}

/// What the probe reads of `track`, a track of `movie`, out of the file
/// `input`. Fails when the file cannot be read
fn read_track<R: Read + Seek>(
    movie: &Movie,
    track: &mp4::Track,
    input: &mut R,
) -> Result<Mp4TrackRead, Mp4Error> {
    let entry = match MatroskaEntry::read(movie, track, input) {
        Ok(entry) => Ok(entry),
        Err(EntryError::Refused(refusal)) => Err(refusal),
        Err(EntryError::Read(error)) => return Err(error),
    };
    // mkvmerge may mux a track that has no entry. It turns the one size
    // `stsz` gives every sample into a size a sample, but for a size of 1
    // and for sound of its PCM types (`r_qtmp4.cpp:2600-2611`). It reads a
    // chunk at a time of those (`r_qtmp4.cpp:2809-2813`)
    let read_by_chunks = |size| size == 1 || mkvmerge_reads_as_pcm(track);
    let refused_entry_packing = match track.tables.constant_size() {
        Some(size) if read_by_chunks(size) => Packing::Chunks { sample_bytes: size },
        _ => Packing::Samples,
    };
    let packing = entry
        .as_ref()
        .map_or(refused_entry_packing, |entry| entry.packing);
    let clock = TrackClock::of(track, movie.timescale, packing);
    let entry = entry.as_ref();
    let codec = entry.ok().and_then(video_codec);
    let start = match (codec, entry) {
        (Some(codec), Ok(entry)) => {
            let first_frame = first_frame(track, clock.as_ref().ok(), movie.file_length, input)?;
            // a panic of the stream's parsers costs the track its start
            // alone. Each Matroska track's start is read in a task of its own
            let read = panic::catch_unwind(|| stream_start(codec, entry, first_frame.as_deref()));
            read.unwrap_or_default()
        }
        _ => TrackStart::default(),
    };
    let start = TrackStart {
        first_block: first_kept_block(track, clock.as_ref().ok()),
        ..start
    };
    let frames = clock
        .as_ref()
        .ok()
        .map(|clock| match entry.map(|entry| entry.payload) {
            Ok(PayloadChange::TimedText | PayloadChange::QuickTimeText) => {
                (clock.blocks(Move::default()))
                    .filter(|block| block.size > EMPTY_TEXT_BYTES)
                    .count() as u64
            }
            _ => clock.block_count().into(),
        });
    let rpu = start.rpu;

    Ok(Mp4TrackRead {
        track_id: track.header.track_id,
        codec_id: entry.ok().map(|entry| entry.codec_id),
        frames,
        title: track.name.as_deref().and_then(track_name),
        pose: projection_pose(&track.header.matrix, &movie.matrix),
        colour: colr_colour(&track.entry),
        display_size: match entry.map(|entry| &entry.media) {
            Ok(MediaFacts::Video(video)) => video.display_size,
            _ => display_size(track),
        },
        facts: mp4_facts(track, entry, clock.as_ref(), codec, rpu),
        start,
        of_fragmented_file: movie.fragmented,
    })
}

/// The codec of the video track of `entry`, when the pass reads it
fn video_codec(entry: &MatroskaEntry) -> Option<VideoCodec> {
    if !matches!(entry.media, MediaFacts::Video(_)) {
        return None;
    }

    (VideoCodec::ALL.into_iter()).find(|codec| codec.codec_id() == entry.codec_id)
}

/// The track's first frame: the first block its edit keeps, else its
/// first sample. `clock` is the track's clock, and `file_length` the
/// length of the file `input` reads. `None` for a track of no samples, and
/// for a frame past the file's end or larger than `MOST_FIRST_FRAME_BYTES`
fn first_frame<R: Read + Seek>(
    track: &mp4::Track,
    clock: Option<&TrackClock>,
    file_length: u64,
    input: &mut R,
) -> Result<Option<FrameBuf>, Mp4Error> {
    let first = match clock {
        Some(clock) => {
            (clock.blocks(Move::default()).next()).map(|block| (block.offset, block.size))
        }
        None => (track.tables.samples().next()).map(|sample| (sample.offset, sample.size.into())),
    };
    let Some((offset, size)) = first else {
        return Ok(None);
    };
    if size > MOST_FIRST_FRAME_BYTES || offset.saturating_add(size) > file_length {
        return Ok(None);
    }

    // the size is below `MOST_FIRST_FRAME_BYTES`, so it fits a usize
    let mut frame = vec![0; size as usize];
    input.seek(SeekFrom::Start(offset))?;
    input.read_exact(&mut frame)?;

    Ok(Some(frame))
}

/// Where the first block that the edit of `track` keeps lies. `clock` is
/// the track's clock. `None` for a track the reader does not time, and for
/// one of no samples. `None` too for a track without an edit list. ffmpeg
/// reads the first sample of such a track first, which is the reader's
/// first block
fn first_kept_block(track: &mp4::Track, clock: Option<&TrackClock>) -> Option<FirstKeptBlock> {
    if track.edits == EditList::Absent {
        return None;
    }

    let clock = clock?;
    let first = clock.blocks(Move::default()).next()?;

    Some(FirstKeptBlock {
        offset: first.offset,
        middle_in_media_nanos: clock.first_block_middle_in_media(),
    })
}

/// What the start of the stream of a track of `codec` says. `entry` is the
/// track's entry, and `first_frame` its first frame
fn stream_start(
    codec: VideoCodec,
    entry: &MatroskaEntry,
    first_frame: Option<Frame>,
) -> TrackStart {
    let codec_private = entry.codec_private.as_deref();
    match codec {
        VideoCodec::Hevc => {
            hevc_start_of_record(codec_private.unwrap_or_default(), first_frame).into()
        }
        VideoCodec::Av1 => av1_track_start(codec_private, first_frame),
    }
}

/// What the reader serves of `track`, whose entry is `entry` and whose
/// clock is `clock`. `codec` is the track's when the pass reads it, and
/// `rpu` the track's first RPU. The track's refusal goes before its
/// entry's
fn mp4_facts(
    track: &mp4::Track,
    entry: Result<&MatroskaEntry, &EntryRefusal>,
    clock: Result<&TrackClock, &Refusal>,
    codec: Option<VideoCodec>,
    rpu: Option<RpuInfo>,
) -> Mp4Facts {
    let extraction = match (clock, entry) {
        (Err(refusal), _) => Err(Mp4Refusal::Track(*refusal)),
        (_, Err(refusal)) => Err(Mp4Refusal::Entry(*refusal)),
        (Ok(_), Ok(_)) => Ok(()),
    };
    let video = match codec {
        Some(_) => Ok(()),
        None => Err(Mp4Refusal::NotHevcOrAv1),
    };
    let pass = extraction.and(video);
    let carry_edit = match clock.ok().and_then(TrackClock::carry_edit_refusal) {
        Some(refusal) => Err(Mp4Refusal::CarryEdit(refusal)),
        None => Ok(()),
    };
    // ffmpeg's encode has frames past the durations that the reader leaves
    // out
    let timed_samples = match track.tables.mismatch() {
        Some(counts) if counts.durations_run_short() => Err(Mp4Refusal::FewerDurations(counts)),
        _ => Ok(()),
    };
    let carry = pass.and(carry_edit).and(timed_samples);
    // the bake composes the layers of profile 7, which is HEVC's
    let layered = rpu.is_some_and(|rpu| rpu.profile == 7 && rpu.el_units);
    let layers = if codec == Some(VideoCodec::Hevc) && layered {
        Ok(())
    } else {
        Err(Mp4Refusal::NoEnhancementLayer)
    };
    let bake = pass.and(layers);

    let first_block = clock
        .ok()
        .and_then(|clock| clock.blocks(Move::default()).next());
    // mkvmerge writes nothing of a track it does not read. Of a track
    // whose sizes are in `stz2` it reads nothing but the sizes. The
    // mislabel of such a track's entry sends it through a scratch file
    let unread = unread_by_mkvmerge(track, entry);
    let entry_read = matches!(unread, None | Some(UnreadByMkvmerge::CompactSampleSizes));
    let mislabel = entry_read.then(|| mkvmerge_mislabel(track, entry));

    Mp4Facts {
        start_nanos: clock.ok().and_then(TrackClock::start),
        first_block_nanos: first_block.map(|block| block.time),
        end_nanos: clock.ok().and_then(TrackClock::end),
        timed: clock.is_ok(),
        extraction: extraction.into(),
        pass: pass.into(),
        carry: carry.into(),
        bake: bake.into(),
        table_mismatch: track.tables.mismatch(),
        unread_by_mkvmerge: unread,
        mkvmerge_mislabel: mislabel.flatten(),
        enabled: track.header.is_enabled(),
    }
}

/// What `track`, whose entry is `entry`, holds that mkvmerge does not
/// read. `None` when mkvmerge reads it. mkvmerge passes the sound and the
/// video of any entry through (`r_qtmp4.cpp:2123`, `2159`). A subtitle
/// track it reads is one the reader has an entry of. QuickTime `text` is no
/// such track.
///
/// mkvmerge reads no `stz2` (`r_qtmp4.cpp:1280-1305`). It takes a track
/// without `stsz` for one whose samples are all of a size of 0. It then
/// indexes no sample of it, or stops the mux on a track of several
/// durations (`r_qtmp4.cpp:2612-2623`)
fn unread_by_mkvmerge(
    track: &mp4::Track,
    entry: Result<&MatroskaEntry, &EntryRefusal>,
) -> Option<UnreadByMkvmerge> {
    if track.tables.has_compact_sizes() {
        return Some(UnreadByMkvmerge::CompactSampleSizes);
    }

    let handler = &track.handler.0;
    if matches!(handler, b"soun" | b"vide") {
        return None;
    }

    let named = match entry {
        _ if &track.entry.fourcc.0 == b"text" => Some(UnreadByMkvmerge::QuickTimeText),
        Err(EntryRefusal::WebVtt) => Some(UnreadByMkvmerge::WebVtt),
        Err(EntryRefusal::Ttml) => Some(UnreadByMkvmerge::Ttml),
        _ => None,
    };
    if named.is_some() {
        return named;
    }

    match (handler, entry) {
        (b"text" | b"subp" | b"sbtl", Ok(_)) => None,
        (b"text" | b"subp" | b"sbtl", Err(_)) => {
            Some(UnreadByMkvmerge::SubtitleEntry(track.entry.fourcc))
        }
        _ => Some(UnreadByMkvmerge::Handler(track.handler)),
    }
}

/// How mkvmerge would write `track`, whose entry is `entry`, under a CodecID
/// or a byte order its samples do not have. `None` when mkvmerge writes it
/// right.
///
/// mkvmerge passes the frames of a video it has no packetizer of through as
/// `V_QUICKTIME` (`mkvmerge_packetizes_video`). Dolby Vision AVC and AV1
/// (`dva1`, `dvav`, `dav1`) are among them.
///
/// mkvmerge has a packetizer of its own for few audio codecs. TrueHD, AMR,
/// A-law and mu-law are not among them. mkvmerge passes the samples of
/// any other audio through as `A_QUICKTIME` (`r_qtmp4.cpp:2018-2029`,
/// `2128-2159`). mkvmerge's PCM
/// packetizer takes `twos`, `sowt`, `raw `, `lpcm` and `in24`. The PCM
/// packetizer swaps the samples of `twos`. The PCM packetizer swaps the
/// integers of an `lpcm` entry that says they are big-endian
/// (`r_qtmp4.cpp:3891-3896`, `p_pcm.cpp:49-54`). The PCM packetizer writes
/// every other sample as it is, as little-endian
fn mkvmerge_mislabel(
    track: &mp4::Track,
    entry: Result<&MatroskaEntry, &EntryRefusal>,
) -> Option<MkvmergeMislabel> {
    if &track.handler.0 == b"vide" {
        let passed_through = !mkvmerge_packetizes_video(track);
        return passed_through.then_some(MkvmergeMislabel::QuickTimeVideo);
    }

    if &track.handler.0 == b"soun" && !mkvmerge_packetizes_audio(track.entry.fourcc) {
        return Some(MkvmergeMislabel::QuickTimeAudio);
    }

    let Ok(entry) = entry else {
        return None;
    };
    if entry.codec_id == "A_TRUEHD" {
        return Some(MkvmergeMislabel::QuickTimeAudio);
    }
    if !entry.codec_id.starts_with("A_PCM/") {
        return None;
    }

    if !mkvmerge_pcm_type(track.entry.fourcc) {
        return Some(MkvmergeMislabel::QuickTimeAudio);
    }
    // the reader flips the sign bit of signed 8-bit samples
    if matches!(entry.payload, PayloadChange::SignFlipped) {
        return Some(MkvmergeMislabel::SignedAsUnsigned);
    }

    // the reader swaps every big-endian sample
    let big_endian = matches!(entry.payload, PayloadChange::ByteSwapped { .. });
    let swapped_by_mkvmerge = match &track.entry.fourcc.0 {
        b"twos" => true,
        b"lpcm" => entry.codec_id != "A_PCM/FLOAT/IEEE",
        _ => false,
    };

    (big_endian && !swapped_by_mkvmerge).then_some(MkvmergeMislabel::UnswappedBigEndian)
}

/// The text of a `udta/name` body as mkvmerge takes it, with blanks, tabs,
/// line ends and NULs taken off both ends (`r_qtmp4.cpp:993-994`). `None`
/// when no text is left
pub(super) fn track_name(body: &[u8]) -> Option<String> {
    let padding = |byte: &u8| matches!(byte, 0 | b' ' | b'\t' | b'\r' | b'\n');
    let first = body.iter().position(|byte| !padding(byte))?;
    let last = body.iter().rposition(|byte| !padding(byte))?;

    Some(String::from_utf8_lossy(&body[first..=last]).into_owned())
}

/// Gives each track of `info`, the probe of an MP4 file, what remuxkit's
/// reader read of it: `read`, or the reason the reader read none of the
/// file. A track ties to the reader's by ffprobe's stream id, which is the
/// `tkhd` track_ID (`libavformat/mov.c:5617`). Returns what the reader read
/// of the start of each video track, by the track's place among the video
/// tracks
pub(super) fn attach_mp4_tracks(
    info: &mut MediaInfo,
    read: Result<Vec<Mp4TrackRead>, String>,
) -> Vec<(usize, TrackStart)> {
    let mut read = match read {
        Ok(read) => read,
        Err(reason) => {
            info.container.mp4_reader_failure = Some(reason);
            return Vec::new();
        }
    };
    if read.iter().any(|track| track.of_fragmented_file) {
        attach_fragmented_tracks(info, read);
        return Vec::new();
    }

    let mut starts = Vec::new();
    let mut nth_video = 0;
    for track in &mut info.tracks {
        let is_video = matches!(track, Track::Video(_));
        if let Some(start) = attach_track(track, &mut read)
            && is_video
        {
            starts.push((nth_video, start));
        }

        nth_video += usize::from(is_video);
    }

    starts
}

/// Gives each track of `info`, the probe of a fragmented MP4 file, what
/// the reader says of it, apart from what the plan reads of a flat file's
/// track (`TrackCommon::fragmented`). Every part of the plan but the muxer
/// takes the file as one whose tracks the reader does not serve
fn attach_fragmented_tracks(info: &mut MediaInfo, read: Vec<Mp4TrackRead>) {
    info.container.mp4_fragmented = true;
    for track in &mut info.tracks {
        let Some(common) = track.common_mut() else {
            continue;
        };
        let track_id = stream_track_id(common.ffprobe.as_deref());
        let tied = read.iter().find(|read| Some(read.track_id) == track_id);
        common.fragmented = tied.map(|read| FragmentedTrack {
            track_id: read.track_id,
            codec_id: read.codec_id,
            facts: read.facts,
        });
    }
}

/// Gives `track` what the reader read of its own track among `read`, and
/// takes that out of `read`. Returns what the reader read of the track's
/// start. A track the reader has none of is refused for every feature
fn attach_track(track: &mut Track, read: &mut Vec<Mp4TrackRead>) -> Option<TrackStart> {
    let common = track.common_mut()?;
    let place = stream_track_id(common.ffprobe.as_deref())
        .and_then(|id| read.iter().position(|read| read.track_id == id));
    let Some(place) = place else {
        common.mp4 = Some(Mp4Facts::refused(Mp4Refusal::NoTrack));
        return None;
    };

    let tied = read.swap_remove(place);
    common.number = Some(tied.track_id.into());
    common.codec_id = tied.codec_id.map(str::to_owned);
    common.frames = tied.frames;
    common.title = tied.title.or(common.title.take());
    common.mp4 = Some(tied.facts);
    if let Track::Video(video) = track {
        video.pose = tied.pose;
        video.display_size = tied.display_size;
        video.header = Some(colr_header(tied.colour));
    }

    Some(tied.start)
}

/// The header of an MP4 video whose `colr` holds `colour`. It holds the
/// colour mkvmerge writes of the track: the primaries, the transfer
/// characteristics and the matrix coefficients, each but a value that
/// leaves it unspecified. mkvmerge writes no range of an MP4 track
/// (`r_qtmp4.cpp:2981-2991`)
fn colr_header(colour: Option<Colour>) -> TrackHeader {
    let specified = |field: fn(Colour) -> u16| colour.map(field).and_then(specified_colour);

    TrackHeader {
        color_primaries: specified(|colour| colour.primaries),
        color_transfer_characteristics: specified(|colour| colour.transfer),
        color_matrix_coefficients: specified(|colour| colour.matrix),
        ..TrackHeader::default()
    }
}

/// The track_ID of a stream ffprobe printed as `stream`. ffprobe prints
/// an MP4 stream's id in hexadecimal, as `0x1`
pub(super) fn stream_track_id(stream: Option<&FfprobeMembers>) -> Option<u32> {
    let FfprobeValue::Scalar(serde_json::Value::String(id)) = member(stream?, "id")? else {
        return None;
    };

    u32::from_str_radix(id.strip_prefix("0x")?, 16).ok()
}
