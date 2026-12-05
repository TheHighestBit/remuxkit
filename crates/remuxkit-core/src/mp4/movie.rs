use std::collections::HashSet;
use std::io::{Read, Seek, SeekFrom};

use super::Mp4Error;
use super::boxes::{BoxPath, Container, Fields, FourCc, checked_children};
use super::clock::{Move, Packing, TrackClock};
use super::edits::{EditList, EditRefusal, Timescales, parse_elst};
use super::fragments::{add_fragment, parse_mvex};
use super::head::{Chapter, MOST_CHAPTER_NAME_BYTES, MovieHead, chapters};
use super::sample_entry::{SampleDescriptions, SampleEntry, parse_stsd};
use super::sample_tables::{SampleTables, parse_stbl};
use super::top_level::{TopLevel, read_top_level};

/// The `moov` of an MP4 file: its tracks and how they are timed, with the
/// samples of the file's fragments
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Movie {
    /// From `mvhd`: the ticks a second of track and edit durations
    pub(crate) timescale: u32,
    /// In the `mvhd` timescale
    pub(crate) duration: u64,
    /// From `mvhd`, in the layout of `TrackHeader::matrix`. A track's
    /// picture is turned by its own matrix, then by this one
    pub(crate) matrix: [i32; 9],
    /// In `moov` order. A chapter track is left out
    pub(crate) tracks: Vec<Track>,
    /// The first track that another names as its chapters
    chapter_track: Option<Track>,
    /// What `udta` says of the whole file
    pub(crate) head: MovieHead,
    /// In bytes
    pub(crate) file_length: u64,
    /// The `moov` has an `mvex`, or the file a `moof`
    pub(crate) fragmented: bool,
    /// The file ends inside a `moof`, or holds a `moof` that does not
    /// read. The tracks have the samples of the fragments ahead of it. A
    /// fragmented file that ends inside a box's header counts: the box
    /// after a fragment's `mdat` is the next `moof` as a rule
    pub(crate) ends_inside_a_fragment: bool,
}

/// From a `trak`
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Track {
    pub(crate) header: TrackHeader,
    pub(crate) media: MediaHeader,
    /// From `hdlr`: `vide`, `soun`, `sbtl`, `text`, `subt`, `subp` and others
    pub(crate) handler: FourCc,
    /// The body of `udta/name`, the track's name as bare text
    pub(crate) name: Option<Vec<u8>>,
    /// The body of `tref`, whose boxes fit in it. It stays one buffer, so a
    /// forged `tref` of many small boxes costs no more than its bytes
    references: Vec<u8>,
    pub(crate) edits: EditList,
    /// The entry of `stsd` the track's samples use: the one every run of
    /// `stsc` names. The others are not parsed. A track whose chunks use
    /// more than one is refused, and has the first
    pub(crate) entry: SampleEntry,
    /// The number of `entry` in the `stsd`, from 1
    pub(crate) description: u32,
    pub(crate) tables: SampleTables,
    /// Why the reader serves none of the track's samples
    pub(crate) refusal: Option<Refusal>,
}

/// From `tkhd`
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TrackHeader {
    /// The track's key. Never 0, and no two tracks share one
    pub(crate) track_id: u32,
    /// 0x1 enabled, 0x2 in the movie, 0x4 in the preview
    pub(crate) flags: u32,
    /// In the `mvhd` timescale
    pub(crate) duration: u64,
    /// a, b, u, c, d, v, x, y, w: u, v and w in 2.30 fixed point, the rest
    /// in 16.16
    pub(crate) matrix: [i32; 9],
    /// In 16.16 fixed point
    pub(crate) width: u32,
    /// In 16.16 fixed point
    pub(crate) height: u32,
}

/// From `mdhd`
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MediaHeader {
    /// Ticks a second of the track's sample times. Never 0
    pub(crate) timescale: u32,
    /// In the `mdhd` timescale
    pub(crate) duration: u64,
    /// ISO 639-2/T in three 5-bit letters, each less 0x60. Values below
    /// 0x400 are Macintosh language codes
    pub(crate) language: u16,
}

/// One kind of reference from `tref`
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TrackReference<'a> {
    /// `chap`, `vdep`, `hint` and others
    pub(crate) kind: FourCc,
    /// The box's body: 32-bit track ids
    ids: &'a [u8],
}

impl<'a> TrackReference<'a> {
    /// The track ids the reference names. A trailing part of an id is left
    /// out
    pub(crate) fn track_ids(self) -> impl Iterator<Item = u32> + 'a {
        (self.ids.as_chunks::<4>().0.iter())
            .copied()
            .map(u32::from_be_bytes)
    }
}

impl Track {
    /// The references of the track's `tref`, in file order
    pub(crate) fn references(&self) -> impl Iterator<Item = TrackReference<'_>> {
        references_in(&self.references)
    }
}

impl TrackHeader {
    /// Whether the flags mark the track enabled
    pub(crate) fn is_enabled(&self) -> bool {
        self.flags & 0x1 != 0
    }
}

/// The references in the body of a `tref` whose boxes fit in it
fn references_in(tref: &[u8]) -> impl Iterator<Item = TrackReference<'_>> {
    checked_children(tref).map(|reference| TrackReference {
        kind: reference.kind,
        ids: reference.body,
    })
}

/// Why the reader serves none of a track's samples
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    #[error("the track is encrypted")]
    Encrypted,
    /// A track of several sample descriptions whose chunks do not use one
    /// alone
    #[error("the track has {count} sample descriptions, and its chunks use {used} of them")]
    SampleDescriptions { count: u32, used: u32 },
    /// A track of several sample descriptions whose chunks use one its
    /// `stsd` does not hold
    #[error("the track's chunks use sample description {0}, which it does not have")]
    MissingSampleDescription(u32),
    /// A dual-track Dolby Vision profile 7 file's enhancement layer, which
    /// names its base layer in `tref vdep`
    #[error("the track is an enhancement layer of track {base}")]
    EnhancementLayer { base: u32 },
    /// The edit refusal's message goes on from "the track's edit list"
    #[error("the track's edit list {0}")]
    Edits(EditRefusal),
    /// A `tfdt` that lies before the end of the track's samples so far.
    /// Such a fragment holds frames twice, or out of order
    #[error("a fragment of the track starts before the fragment ahead of it ends")]
    FragmentOverlap,
    /// A `tfhd` or the `trex` names another sample description than the
    /// one the track's chunks use
    #[error("a fragment of the track uses sample description {0}")]
    FragmentDescription(u32),
    #[error("the track's own sample tables disagree, and fragments follow them")]
    FragmentsAfterMismatch,
    /// A fragment that decodes past the 292 years a time in nanoseconds
    /// counts
    #[error("a fragment of the track decodes later than the reader counts")]
    FragmentTime,
    /// More samples than a track holds, or more sizes or sync samples than
    /// the reader lists
    #[error("the track's fragments hold more samples than the reader reads")]
    FragmentsTooLarge,
}

impl Movie {
    /// Reads the `moov` of the MP4 file on `input`
    pub(crate) fn read<R: Read + Seek>(input: &mut R) -> Result<Movie, Mp4Error> {
        let top_level = read_top_level(input)?;

        parse_moov(&top_level)
    }

    /// The track keyed `track_id`
    pub(crate) fn track(&self, track_id: u32) -> Option<&Track> {
        (self.tracks.iter()).find(|track| track.header.track_id == track_id)
    }

    /// The file's chapters, in the order of their times: those of `chpl`,
    /// and without any the names of its chapter track, which are read from
    /// `input`. mkvmerge takes them in that order too
    /// (`r_qtmp4.cpp:1007-1037, 1191-1228`).
    ///
    /// A chapter of the track starts where the track's clock puts its
    /// sample, after the track's edit list. One that the edit starts
    /// before 0 starts at 0, and one that it ends there is left out.
    /// mkvmerge counts each sample's own time. So does this where the
    /// clock does not read the edit list. A sample of two bytes or fewer,
    /// one of more bytes than a name takes, and one that does not read
    /// whole make no chapter
    pub(crate) fn chapters<R: Read + Seek>(&self, input: &mut R) -> Result<Vec<Chapter>, Mp4Error> {
        let listed = self.head.chapter_list();
        let Some(track) = self.chapter_track.as_ref().filter(|_| listed.is_empty()) else {
            return Ok(listed);
        };

        let unedited;
        let track = match track.refusal {
            Some(Refusal::Edits(_)) => {
                unedited = Track {
                    edits: EditList::Absent,
                    refusal: None,
                    ..track.clone()
                };
                &unedited
            }
            _ => track,
        };
        let Ok(clock) = TrackClock::of(track, self.timescale, Packing::Samples) else {
            return Ok(listed);
        };

        let mut names = Vec::new();
        for block in clock.blocks(Move::default()) {
            let ends = block.offset.saturating_add(block.size);
            if block.size <= 2 || block.size > MOST_CHAPTER_NAME_BYTES || ends > self.file_length {
                continue;
            }

            let shown_until = block.time.saturating_add_unsigned(block.duration);
            if block.time < 0 && shown_until <= 0 {
                continue;
            }

            let mut sample = vec![0; block.size as usize];
            input.seek(SeekFrom::Start(block.offset))?;
            input.read_exact(&mut sample)?;
            // the name's length in two bytes, then the name
            let length = usize::from(u16::from_be_bytes([sample[0], sample[1]]));
            if let Some(name) = sample.get(2..2 + length) {
                names.push((block.time.max(0).cast_unsigned(), name.to_vec()));
            }
        }

        Ok(chapters(
            names.iter().map(|(nanos, name)| (*nanos, name.as_slice())),
        ))
    }
}

fn parse_moov(top_level: &TopLevel) -> Result<Movie, Mp4Error> {
    let path = BoxPath::top(b"moov");
    let moov = Container::read(&top_level.movie, &path)?;
    let mvhd_path = path.child(b"mvhd");
    let mut mvhd = Fields::new(moov.required(b"mvhd")?, &mvhd_path);
    let (version, _) = mvhd.version_and_flags()?;
    mvhd.skip_creation_and_modification_times(version)?;
    let timescale = mvhd.u32()?;
    let duration = mvhd.u32_or_u64(version)?;
    // the rate, the volume and reserved
    mvhd.skip(4 + 2 + 10)?;
    let matrix = mvhd.matrix()?;
    if timescale == 0 {
        return Err(mvhd_path.malformed("its timescale is 0"));
    }

    let mut tracks = Vec::new();
    for (n, body) in moov.all(b"trak").enumerate() {
        let path = path.nth_child(b"trak", n + 1);
        tracks.push(parse_trak(body, &path, top_level, timescale)?);
    }

    let mut keys = HashSet::new();
    for track in &tracks {
        let track_id = track.header.track_id;
        if !keys.insert(track_id) {
            return Err(path.malformed(format!("two tracks have track_ID {track_id}")));
        }
    }

    // the samples of `moov` come first, and each fragment's follow them.
    // A `moof` that does not read ends the tracks at the one before it,
    // as a file that a recorder left cut short ends them
    let defaults = match moov.first(b"mvex") {
        Some(mvex) => parse_mvex(mvex, &path.child(b"mvex"))?,
        None => Default::default(),
    };
    let mut ends_inside_a_fragment = false;
    for (moof_at, moof) in &top_level.fragments {
        let added = add_fragment(
            &mut tracks,
            &defaults,
            *moof_at,
            moof,
            top_level.file_length,
        );
        match added {
            Ok(()) => {}
            Err(Mp4Error::Malformed { .. }) => {
                ends_inside_a_fragment = true;
                break;
            }
            Err(error) => return Err(error),
        }
    }
    let fragmented = moov.first(b"mvex").is_some() || !top_level.fragments.is_empty();

    // mkvmerge and ffmpeg leave a chapter track out of the tracks they
    // read (`r_qtmp4.cpp:325`; `mov.c:9920-9965`). Only the ids of tracks
    // are kept, so a forged `chap` of many ids costs nothing
    let chapters: HashSet<u32> = (tracks.iter())
        .flat_map(Track::references)
        .filter(|reference| &reference.kind.0 == b"chap")
        .flat_map(TrackReference::track_ids)
        .filter(|track_id| keys.contains(track_id))
        .collect();
    let is_chapters = |track: &Track| chapters.contains(&track.header.track_id);
    let chapter_track = tracks.iter().find(|track| is_chapters(track)).cloned();
    tracks.retain(|track| !is_chapters(track));
    let head = moov.first(b"udta").map(MovieHead::read);

    Ok(Movie {
        timescale,
        duration,
        matrix,
        tracks,
        chapter_track,
        head: head.unwrap_or_default(),
        file_length: top_level.file_length,
        fragmented,
        ends_inside_a_fragment: ends_inside_a_fragment
            || top_level.ends_inside_a_moof
            || (fragmented && top_level.ends_inside_a_header),
    })
}

/// The track in the body of a `trak`, of a movie of `movie_timescale`
fn parse_trak(
    body: &[u8],
    path: &BoxPath,
    top_level: &TopLevel,
    movie_timescale: u32,
) -> Result<Track, Mp4Error> {
    let trak = Container::read(body, path)?;
    let header = parse_tkhd(trak.required(b"tkhd")?, &path.child(b"tkhd"))?;
    let mdia_path = path.child(b"mdia");
    let mdia = Container::read(trak.required(b"mdia")?, &mdia_path)?;
    let media = parse_mdhd(mdia.required(b"mdhd")?, &mdia_path.child(b"mdhd"))?;
    let timescales = Timescales {
        movie: movie_timescale,
        media: media.timescale,
    };
    let edits = match trak.first(b"edts") {
        Some(body) => parse_edts(body, &path.child(b"edts"), timescales)?,
        None => EditList::Absent,
    };
    let references = match trak.first(b"tref") {
        Some(body) => parse_tref(body, &path.child(b"tref"))?,
        None => Vec::new(),
    };
    let name = match trak.first(b"udta") {
        Some(body) => parse_udta_name(body, &path.child(b"udta"))?,
        None => None,
    };

    let handler = parse_hdlr(mdia.required(b"hdlr")?, &mdia_path.child(b"hdlr"))?;

    let minf_path = mdia_path.child(b"minf");
    let minf = Container::read(mdia.required(b"minf")?, &minf_path)?;
    let stbl_path = minf_path.child(b"stbl");
    let stbl = Container::read(minf.required(b"stbl")?, &stbl_path)?;
    let stsd_path = stbl_path.child(b"stsd");
    let quicktime = top_level.quicktime;
    let tables = parse_stbl(&stbl, top_level.file_length)?;
    let named = tables.descriptions();
    let stsd = stbl.required(b"stsd")?;
    let descriptions = parse_stsd(stsd, &stsd_path, handler, quicktime, named)?;

    let refusal = track_refusal(&descriptions, named, &references, edits);

    Ok(Track {
        header,
        media,
        handler,
        name,
        references,
        edits,
        entry: descriptions.in_use,
        description: descriptions.number,
        tables,
        refusal,
    })
}

/// Why the reader serves none of a track's samples, when it does not.
/// `named` holds the sample descriptions the runs of `stsc` name.
/// `references` is the body of the track's `tref`
fn track_refusal(
    descriptions: &SampleDescriptions,
    named: &[u32],
    references: &[u8],
    edits: EditList,
) -> Option<Refusal> {
    let count = descriptions.count;
    let missing = (named.iter()).find(|number| !(1..=count).contains(*number));
    let base_layer = references_in(references)
        .find(|reference| &reference.kind.0 == b"vdep")
        .and_then(|reference| reference.track_ids().next());

    if descriptions.encrypted {
        Some(Refusal::Encrypted)
    } else if let Some(&number) = missing.filter(|_| count != 1) {
        Some(Refusal::MissingSampleDescription(number))
    } else if count != 1 && named.len() != 1 {
        let used = named.len() as u32;
        Some(Refusal::SampleDescriptions { count, used })
    } else if let Some(base) = base_layer {
        Some(Refusal::EnhancementLayer { base })
    } else if let EditList::Unsupported(refusal) = edits {
        Some(Refusal::Edits(refusal))
    } else {
        None
    }
}

fn parse_tkhd(body: &[u8], path: &BoxPath) -> Result<TrackHeader, Mp4Error> {
    let mut fields = Fields::new(body, path);
    let (version, flags) = fields.version_and_flags()?;
    fields.skip_creation_and_modification_times(version)?;
    let track_id = fields.u32()?;
    fields.skip(4)?;
    let duration = fields.u32_or_u64(version)?;
    // reserved, the layer, the alternate group, the volume and reserved
    fields.skip(8 + 2 + 2 + 2 + 2)?;
    let matrix = fields.matrix()?;
    let width = fields.u32()?;
    let height = fields.u32()?;
    if track_id == 0 {
        return Err(path.malformed("its track_ID is 0"));
    }

    Ok(TrackHeader {
        track_id,
        flags,
        duration,
        matrix,
        width,
        height,
    })
}

fn parse_mdhd(body: &[u8], path: &BoxPath) -> Result<MediaHeader, Mp4Error> {
    let mut fields = Fields::new(body, path);
    let (version, _) = fields.version_and_flags()?;
    fields.skip_creation_and_modification_times(version)?;
    let timescale = fields.u32()?;
    let duration = fields.u32_or_u64(version)?;
    let language = fields.u16()?;
    if timescale == 0 {
        return Err(path.malformed("its timescale is 0"));
    }

    Ok(MediaHeader {
        timescale,
        duration,
        language,
    })
}

/// The handler type in the body of an `hdlr`
fn parse_hdlr(body: &[u8], path: &BoxPath) -> Result<FourCc, Mp4Error> {
    let mut fields = Fields::new(body, path);
    fields.version_and_flags()?;
    // QuickTime's component type
    fields.skip(4)?;

    fields.fourcc()
}

/// The edit list in the body of an `edts`. An `edts` without an `elst`
/// has none
fn parse_edts(body: &[u8], path: &BoxPath, timescales: Timescales) -> Result<EditList, Mp4Error> {
    match Container::read(body, path)?.first(b"elst") {
        Some(body) => parse_elst(body, &path.child(b"elst"), timescales),
        None => Ok(EditList::Absent),
    }
}

/// The body of the `name` in the body of a `udta`
fn parse_udta_name(body: &[u8], path: &BoxPath) -> Result<Option<Vec<u8>>, Mp4Error> {
    let udta = Container::read(body, path)?;

    Ok(udta.first(b"name").map(<[u8]>::to_vec))
}

/// The body of a `tref`, once its boxes are found to fit in it
fn parse_tref(body: &[u8], path: &BoxPath) -> Result<Vec<u8>, Mp4Error> {
    Container::read(body, path)?;

    Ok(body.to_vec())
}
