use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, BufReader};
use std::ops::Range;
use std::path::Path;
use std::time::Duration;

use muxkit::ebml::{write_element, write_uint};
use muxkit::{Attachment, AttachmentData, Chapters, Head, Packet, Tags, TrackEntry, id};

use super::MuxError;
use super::pcm::PCM_BLOCK;
use super::sound_frames::access_units;
use crate::backends::mkvmerge::mp4_cover_name;
use crate::mp4::{
    Chapter, EditList, EntryError, FileOrderReader, MatroskaEntry, MediaFacts, Move, Movie,
    MovieHead, Mp4Error, Mp4Frame, Packing, READ_BUFFER, Track, TrackBlocks, TrackClock,
    UnreadText, buffer_of, lengthened_to_start_at_0,
};
use crate::probe::{mp4_cover_images, starts_with_a_major_sync};
use crate::watched::{Watch, Watched};

/// The nanoseconds of a second
const NANOS_PER_SECOND: f64 = 1e9;

/// TargetTypeValue and TargetType of a Tag that describes a whole film
const MOVIE_LEVEL: u64 = 50;
const MOVIE: &[u8] = b"MOVIE";

/// The language of a chapter's name where nothing states one, in ISO
/// 639-2 and in BCP 47
const UNDETERMINED: &[u8] = b"und";

/// The CodecID of TrueHD
const TRUEHD: &str = "A_TRUEHD";

/// What a mux says once of a fragmented file that ends inside a box, or
/// holds a `moof` that does not read
const ENDS_INSIDE_A_FRAGMENT: &str =
    "the source ends inside a fragment. Its tracks end with the fragment before it";

impl From<Mp4Error> for MuxError {
    fn from(error: Mp4Error) -> MuxError {
        match error {
            Mp4Error::Io(error) => error.into(),
            other => MuxError::Failed(other.to_string()),
        }
    }
}

/// A track of an MP4 file to read: its track_ID, and how a message names
/// it. A kept track is `track 1`. The track an encode or a bake is made of
/// is `video #0`
pub(super) struct Asked {
    pub(super) number: u64,
    pub(super) name: String,
}

/// One kept track of an MP4 file, as a reader of the mux.
///
/// An MP4 file's tables say where each block of a track lies. So a track
/// is read forward through a buffer of its own, and nothing of another
/// track is passed over. The mux's merge of its readers by time is the
/// merge of a file's tracks
pub(super) struct Mp4Track<'w, 'a, 'm> {
    blocks: FileOrderReader<'m, Watched<'w, 'a>>,
    /// The track_ID, which is the track's number in the plan
    number: u64,
    /// How a message names the track (`Asked::name`)
    name: String,
    entry: TrackEntry,
    /// Whether each packet says how long it lasts, as a subtitle's has to
    states_durations: bool,
    file_length: u64,
    /// Whether the file ended inside a block of the track
    cut_short: bool,
    warnings: Vec<String>,
    /// Whether the track is TrueHD, whose samples are cut into their
    /// access units
    truehd: bool,
    held: HeldUnits,
}

/// The access units of a TrueHD sample that are still to be handed out,
/// each a block of its own, and the sample's bytes
#[derive(Default)]
struct HeldUnits {
    bytes: Vec<u8>,
    units: VecDeque<HeldUnit>,
}

struct HeldUnit {
    range: Range<usize>,
    /// In nanoseconds
    time: i64,
    duration: u64,
    keyframe: bool,
}

impl HeldUnits {
    /// Holds the access units of `frame`, a TrueHD sample, where it holds
    /// whole units alone (`access_units`). They share its duration evenly,
    /// the first at its time. A unit is a key frame where it starts with a
    /// major sync. `false` for a sample of no whole units
    fn hold(&mut self, frame: &Mp4Frame) -> bool {
        let Some(units) = access_units(frame.data) else {
            return false;
        };
        let count = units.len() as u128;
        let time = |n: u128| frame.time + (u128::from(frame.duration) * n / count) as i64;
        self.bytes.clear();
        self.bytes.extend_from_slice(frame.data);
        self.units = (units.into_iter().zip(0..))
            .map(|(range, n)| HeldUnit {
                keyframe: starts_with_a_major_sync(&frame.data[range.clone()], "truehd"),
                time: time(n),
                duration: (time(n + 1) - time(n)) as u64,
                range,
            })
            .collect();

        true
    }

    /// The next unit as a packet. `None` once every unit is handed out
    fn next_packet(&mut self) -> Option<Packet<'_>> {
        let unit = self.units.pop_front()?;
        let time = Duration::from_nanos(unit.time.max(0).cast_unsigned());
        let mut packet = Packet::new(time, &self.bytes[unit.range]);
        packet.keyframe = unit.keyframe;
        packet.duration = Some(Duration::from_nanos(unit.duration));

        Some(packet)
    }
}

/// Track `number` of `movie`, the `moov` of a file that `input` reads, with
/// the entry and the clock the mux reads it by. A message names the track
/// `name` (`Asked::name`)
fn read_track<'m>(
    movie: &'m Movie,
    number: u64,
    name: &str,
    input: &mut BufReader<File>,
) -> Result<(&'m Track, MatroskaEntry, TrackClock<'m>), MuxError> {
    let gone = || MuxError::Failed(format!("the source no longer has {name}"));
    let refused = |why: String| MuxError::Failed(format!("{name} cannot be read: {why}"));
    let track_id = u32::try_from(number).ok();
    let track = track_id.and_then(|track_id| movie.track(track_id));
    let track = track.ok_or_else(gone)?;
    let entry = match MatroskaEntry::read(movie, track, input) {
        Ok(entry) => entry,
        Err(EntryError::Refused(refusal)) => return Err(refused(refusal.to_string())),
        Err(EntryError::Read(error)) => return Err(error.into()),
    };
    let clock = TrackClock::of(track, movie.timescale, entry.packing);
    let clock = clock.map_err(|refusal| refused(refusal.to_string()))?;

    Ok((track, entry, clock))
}

/// The move of the tracks of an MP4 file whose clocks are `clocks`, so that
/// the earliest of them starts at 0, as mkvmerge moves the tracks it reads
/// of a file (`r_qtmp4.cpp:363-406`)
fn move_of<'c, 'm: 'c>(clocks: impl IntoIterator<Item = &'c TrackClock<'m>>) -> Move {
    Move::of_starts(clocks.into_iter().filter_map(TrackClock::start))
}

/// The move `tracks_of` gives the tracks of the MP4 file at `path`, whose
/// `moov` is `movie`, where the tracks `numbers` count in it
/// (`Mux::numbers_in_the_move`)
pub(crate) fn mp4_move(movie: &Movie, path: &Path, numbers: &[u64]) -> Result<Move, MuxError> {
    let mut input = BufReader::new(File::open(path)?);
    let mut clocks = Vec::with_capacity(numbers.len());
    for number in numbers {
        let (_, _, clock) = read_track(movie, *number, &format!("track {number}"), &mut input)?;
        clocks.push(clock);
    }

    Ok(move_of(&clocks))
}

/// The entry `tracks_of` gives track `number` of the MP4 file at `path`,
/// whose `moov` is `movie`. A message names the track `name`
/// (`Asked::name`)
pub(super) fn entry_of(
    movie: &Movie,
    path: &Path,
    number: u64,
    name: &str,
) -> Result<TrackEntry, MuxError> {
    let mut input = BufReader::new(File::open(path)?);
    let (track, entry, clock) = read_track(movie, number, name, &mut input)?;

    track_entry(track, &entry, &clock)
}

/// The readers of the tracks `asked` of the MP4 file at `path`, whose
/// `moov` is `movie`, in the order asked. Each reads through a handle of
/// its own that `watch` hears.
///
/// The tracks are timed by their edit lists, then moved so that the
/// earliest of the tracks `in_the_move` starts at 0 (`mp4_move`). Those
/// are the output's tracks of the file, and they need not be read. A track
/// asked and not in the move is fed to an encode that is only extracted.
/// Its move is made longer where it would start before 0, so that its
/// extraction holds every block. The first audio track in the move, in the
/// file's order, is then moved earlier by the file's encoder delay
/// (`encoder_delay_nanos`), and its packets before 0 are left out. A chunk
/// of PCM goes out in blocks of `PCM_BLOCK`
pub(super) fn tracks_of<'w, 'a, 'm>(
    movie: &'m Movie,
    path: &Path,
    asked: &[Asked],
    in_the_move: &[u64],
    watch: &'w Watch<'a>,
) -> Result<Vec<Mp4Track<'w, 'a, 'm>>, MuxError> {
    let mut input = BufReader::new(File::open(path)?);
    let mut read = Vec::with_capacity(asked.len());
    for ask in asked {
        read.push(read_track(movie, ask.number, &ask.name, &mut input)?);
    }

    let moved = mp4_move(movie, path, in_the_move)?;
    let counts = |entry: &MatroskaEntry| in_the_move.contains(&u64::from(entry.track_id));
    let is_audio = |entry: &MatroskaEntry| matches!(entry.media, MediaFacts::Audio(_));
    let delayed = movie.tracks.iter().find_map(|of_file| {
        let track_id = of_file.header.track_id;
        let kept = read
            .iter()
            .find(|(track, ..)| track.header.track_id == track_id);
        kept.filter(|(_, entry, _)| is_audio(entry) && counts(entry))
            .map(|_| track_id)
    });

    // where the kept tracks hold most of the file, its readers together
    // read it through, and a track of small blocks reads its own from the
    // system's cache through a small buffer. Tracks of small blocks alone
    // read the file through, which a disk reads faster than their blocks.
    // Not a track whose blocks lie further apart than a buffer is long,
    // as a subtitle track's do: a full buffer for each block would read
    // the film for a few cues
    let kept_bytes: u64 = read.iter().map(|(_, _, clock)| clock.bytes()).sum();
    let read_through = kept_bytes > movie.file_length / 2;
    let far_apart = |clock: &TrackClock| {
        movie.file_length / u64::from(clock.block_count().max(1)) > READ_BUFFER as u64
    };
    let mut tracks = Vec::with_capacity(read.len());
    for (track, entry, clock) in &read {
        let delay = match delayed == Some(entry.track_id) {
            true => encoder_delay_nanos(movie, track, entry),
            false => 0,
        };
        let own = match counts(entry) {
            true => moved.nanos,
            false => lengthened_to_start_at_0(moved.nanos, clock.start()),
        };
        let moved = Move {
            nanos: own.saturating_sub(delay),
        };
        let blocks = TrackBlocks::cut_to(entry.track_id, clock, moved, entry.payload, PCM_BLOCK);
        let handle = Watched::new(File::open(path)?, watch);
        let buffer = match read_through || far_apart(clock) {
            true => buffer_of(clock),
            false => READ_BUFFER,
        };
        let blocks = FileOrderReader::with_buffer(handle, movie.file_length, vec![blocks], buffer);
        // the first of the file's kept tracks says it
        let cut_short =
            (movie.ends_inside_a_fragment && tracks.is_empty()).then_some(ENDS_INSIDE_A_FRAGMENT);
        let name = (asked
            .iter()
            .find(|ask| ask.number == u64::from(entry.track_id)))
        .map_or_else(
            || format!("track {}", entry.track_id),
            |ask| ask.name.clone(),
        );
        tracks.push(Mp4Track {
            blocks: blocks?,
            number: entry.track_id.into(),
            name,
            entry: track_entry(track, entry, clock)?,
            states_durations: matches!(entry.media, MediaFacts::Subtitles),
            file_length: movie.file_length,
            cut_short: false,
            warnings: cut_short.into_iter().map(str::to_owned).collect(),
            truehd: entry.codec_id == TRUEHD,
            held: HeldUnits::default(),
        });
    }

    Ok(tracks)
}

/// How far the encoder delay of `movie` moves `track` earlier, in
/// nanoseconds: the samples `iTunSMPB` states, at the rate of the track's
/// `entry`, as mkvmerge counts them (`r_qtmp4.cpp:409-415`). 0 for a file
/// that states none.
///
/// 0 too for a track whose edit list starts the media past its start. Such
/// an edit leaves the encoder's samples out itself, and mkvmerge takes
/// them off a second time
fn encoder_delay_nanos(movie: &Movie, track: &Track, entry: &MatroskaEntry) -> i64 {
    let MediaFacts::Audio(audio) = &entry.media else {
        return 0;
    };
    let starts_late = match track.edits {
        EditList::Media(edit) => edit.media_time > 0,
        EditList::Delayed { media, .. } => media.media_time > 0,
        EditList::Absent | EditList::Unsupported(_) => false,
    };
    let samples = movie.head.encoder_delay_samples.filter(|_| !starts_late);
    let rate = audio.sampling_frequency;
    if rate < 1.0 {
        return 0;
    }

    samples.map_or(0, |samples| {
        (samples as f64 * NANOS_PER_SECOND / rate) as i64
    })
}

/// How long each frame of an audio track lasts, where its tables give all
/// of them but the last one length. mkvmerge states that DefaultDuration
/// of AAC, AC-3, E-AC-3, MP3 and FLAC, from the codec's frame length, and
/// none of Opus, ALAC or TrueHD. `None` for a track of one block, and for
/// one whose blocks differ
fn constant_frame_duration(clock: &TrackClock) -> Option<Duration> {
    let mut durations = clock.blocks(Move::default()).map(|block| block.duration);
    let first = durations.next().filter(|nanos| *nanos > 0)?;
    let mut rest = durations.peekable();
    rest.peek()?;
    while let Some(nanos) = rest.next() {
        if nanos != first && rest.peek().is_some() {
            return None;
        }
    }

    Some(Duration::from_nanos(first))
}

/// The entry of `track` as the output takes it: what `entry` holds, under
/// the track_ID as its number, with the track's name and its enabled flag,
/// and with a DefaultDuration for audio of one frame length. PCM states
/// none: its blocks are cut from its chunks. Nor does TrueHD, whose samples
/// can hold several access units. mkvmerge takes the name from
/// the `trak`'s `udta/name`, without the white space around it, and the
/// flag from `tkhd` (`r_qtmp4.cpp:984-999, 1674, 2173`)
fn track_entry(
    track: &Track,
    entry: &MatroskaEntry,
    clock: &TrackClock,
) -> Result<TrackEntry, MuxError> {
    let data = entry.track_entry_data(entry.track_id.into());
    let mut output = TrackEntry::from_source(&data)?;
    let of_frames = matches!(entry.media, MediaFacts::Audio(_))
        && entry.packing == Packing::Samples
        && entry.codec_id != TRUEHD;
    if of_frames {
        output.set_default_duration(constant_frame_duration(clock));
    }
    let name = track.name.as_deref().map(String::from_utf8_lossy);
    let name = name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty());
    if name.is_some() {
        output.set_name(name);
    }
    if !track.header.is_enabled() {
        output.set_child(id::FLAG_ENABLED, Some(&[0]));
    }

    Ok(output)
}

impl Mp4Track<'_, '_, '_> {
    /// The track_ID
    pub(super) fn number(&self) -> u64 {
        self.number
    }

    pub(super) fn entry(&self) -> &TrackEntry {
        &self.entry
    }

    /// The bytes of the track's file
    pub(super) fn file_length(&self) -> u64 {
        self.file_length
    }

    pub(super) fn take_warnings(&mut self) -> Vec<String> {
        std::mem::take(&mut self.warnings)
    }

    /// The time of the packet `next_packet` gives next. `None` at the
    /// track's end. A block that the encoder delay puts before 0 is read
    /// and left out here
    pub(super) fn next_time(&mut self) -> Result<Option<Duration>, MuxError> {
        if let Some(unit) = self.held.units.front() {
            return Ok(Some(Duration::from_nanos(unit.time.max(0).cast_unsigned())));
        }

        loop {
            let next = self.blocks.next_time().filter(|_| !self.cut_short);
            match next {
                None => return Ok(None),
                Some(nanos) if nanos >= 0 => {
                    return Ok(Some(Duration::from_nanos(nanos.cast_unsigned())));
                }
                Some(_) => {}
            }

            if let Err(error) = self.blocks.next() {
                cut_short_or(error, &self.name, &mut self.cut_short, &mut self.warnings)?;
            }
        }
    }

    /// The track's next packet. `None` at the track's end, which is where
    /// the file ends when it ends inside a block of the track. A TrueHD
    /// sample of whole access units is handed out a unit to a packet. One
    /// of other bytes is one packet, key as the tables say
    pub(super) fn next_packet(&mut self) -> Result<Option<Packet<'_>>, MuxError> {
        if self.held.units.is_empty() && self.next_time()?.is_none() {
            return Ok(None);
        }

        if !self.held.units.is_empty() {
            return Ok(self.held.next_packet());
        }

        match self.blocks.next() {
            Ok(Some(frame)) if self.truehd && self.held.hold(&frame) => Ok(self.held.next_packet()),
            Ok(Some(frame)) => {
                let time = Duration::from_nanos(frame.time.max(0).cast_unsigned());
                let mut packet = Packet::new(time, frame.data);
                packet.keyframe = frame.keyframe;
                packet.duration = Some(Duration::from_nanos(frame.duration));
                packet.keep_duration = self.states_durations;

                Ok(Some(packet))
            }
            Ok(None) => Ok(None),
            Err(error) => {
                cut_short_or(error, &self.name, &mut self.cut_short, &mut self.warnings)?;
                Ok(None)
            }
        }
    }
}

/// What a failed read of a block makes of its track. A message names the
/// track `name` (`Asked::name`). A file that ends inside a block ends the
/// track there, with a warning, as a Matroska file that is cut short ends
/// its tracks. Any other failure fails the mux. A text the reader does not
/// read fails it by the track's name
fn cut_short_or(
    error: Mp4Error,
    name: &str,
    cut_short: &mut bool,
    warnings: &mut Vec<String>,
) -> Result<(), MuxError> {
    match error {
        Mp4Error::SampleOutsideFile { .. } => {
            *cut_short = true;
            warnings.push("the source ends inside a sample. Its tracks end there".to_owned());
            Ok(())
        }
        Mp4Error::UnreadText { .. } => Err(MuxError::Failed(format!("{name} {UnreadText}"))),
        other => Err(other.into()),
    }
}

/// The Chapters of `chapters`, as mkvmerge writes an MP4 file's: one
/// edition, and each chapter with a UID that is drawn, its start, and its
/// name (`src/common/chapters/chapters.cpp:251-354`). mkvmerge says of
/// each name that it is English, which its chapter parser falls back on
/// (`chapters.cpp:271-274`). An MP4 file does not say what language its
/// chapters are named in, so here the language is undetermined. `None`
/// without a chapter
pub(super) fn chapters_of(chapters: &[Chapter]) -> Result<Option<Chapters>, MuxError> {
    if chapters.is_empty() {
        return Ok(None);
    }

    let mut drawn: Vec<u64> = Vec::with_capacity(chapters.len());
    let mut edition = Vec::new();
    for chapter in chapters {
        // a ChapterUID is not 0, and no two chapters share one (RFC 9559,
        // 5.1.7.1.4.1)
        let uid = loop {
            let uid = getrandom::u64().map_err(io::Error::from)?;
            if uid != 0 && !drawn.contains(&uid) {
                break uid;
            }
        };
        drawn.push(uid);

        let mut display = Vec::new();
        write_element(&mut display, id::CHAP_STRING, chapter.name.as_bytes());
        write_element(&mut display, id::CHAP_LANGUAGE, UNDETERMINED);
        write_element(&mut display, id::CHAP_LANGUAGE_BCP47, UNDETERMINED);
        let mut atom = Vec::new();
        write_uint(&mut atom, id::CHAPTER_UID, uid);
        write_uint(&mut atom, id::CHAPTER_TIME_START, chapter.nanos);
        write_element(&mut atom, id::CHAPTER_DISPLAY, &display);
        write_element(&mut edition, id::CHAPTER_ATOM, &atom);
    }
    let mut data = Vec::new();
    write_element(&mut data, id::EDITION_ENTRY, &edition);

    Ok(Some(Chapters::from_source(&data)?))
}

/// A Tag of the whole file with the COMMENT and the ENCODER that the
/// `ilst` of an MP4 file states, as mkvmerge writes them
/// (`r_qtmp4.cpp:2180-2196`). `None` for a file that states neither
pub(super) fn tags_of(head: &MovieHead) -> Result<Option<Tags>, MuxError> {
    let stated = [("COMMENT", &head.comment), ("ENCODER", &head.encoder)];
    let stated: Vec<(&str, &str)> = (stated.iter())
        .filter_map(|(name, value)| Some((*name, value.as_deref()?)))
        .filter(|(_, value)| !value.is_empty())
        .collect();
    if stated.is_empty() {
        return Ok(None);
    }

    let mut targets = Vec::new();
    write_uint(&mut targets, id::TARGET_TYPE_VALUE, MOVIE_LEVEL);
    write_element(&mut targets, id::TARGET_TYPE, MOVIE);
    let mut tag = Vec::new();
    write_element(&mut tag, id::TARGETS, &targets);
    for (name, value) in stated {
        let mut simple = Vec::new();
        write_element(&mut simple, id::TAG_NAME, name.as_bytes());
        write_element(&mut simple, id::TAG_STRING, value.as_bytes());
        write_element(&mut tag, id::SIMPLE_TAG, &simple);
    }
    let mut data = Vec::new();
    write_element(&mut data, id::TAG, &tag);

    Ok(Some(Tags::from_source(&data)?))
}

/// Adds to `head` the covers of the MP4 file at `path` that `kept` names,
/// each by its place among the file's covers from 1, under the name
/// mkvmerge gives a cover of its format
pub(super) fn add_covers(head: &mut Head, path: &Path, kept: &[u64]) -> Result<(), MuxError> {
    if kept.is_empty() {
        return Ok(());
    }

    let unread = || MuxError::Failed("the source's covers cannot be read".to_owned());
    let images = mp4_cover_images(path).ok_or_else(unread)?;
    let kept_images = (images.into_iter().zip(1u64..)).filter(|(_, place)| kept.contains(place));
    for (image, _) in kept_images {
        let (name, media_type) = mp4_cover_name(image.fmt);
        head.add_attachment(Attachment {
            name: name.to_owned(),
            media_type: media_type.to_owned(),
            description: None,
            uid: None,
            data: AttachmentData::Bytes(image.data),
        })?;
    }

    Ok(())
}
