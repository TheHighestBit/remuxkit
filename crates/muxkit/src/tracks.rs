use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;
use std::time::Duration;

use super::ebml::{
    Child, Header, Rebuilt, children, first_child, read_uint, rebuild, rebuild_to_end, uint_child,
    write_element, write_uint, write_uint_like,
};
use super::flac::{self, FlacTotals};
use super::id::{self, Id};
use super::{Edit, Error, Language, TrackFlag};

/// The TrackType of a video track
const VIDEO_TRACK_TYPE: u64 = 1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutputTrack {
    /// A track of the input, copied or rewritten
    Kept(KeptTrack),
    /// A track of an encoded stream
    Spliced(SplicedTrack),
}

impl OutputTrack {
    /// The track, when it is one of the input's
    pub fn kept(&self) -> Option<&KeptTrack> {
        match self {
            OutputTrack::Kept(kept) => Some(kept),
            OutputTrack::Spliced(_) => None,
        }
    }

    /// The track, when an encode makes it
    pub fn spliced(&self) -> Option<&SplicedTrack> {
        match self {
            OutputTrack::Spliced(spliced) => Some(spliced),
            OutputTrack::Kept(_) => None,
        }
    }
}

/// A track that an encode makes of an input track. The copy adds it to the
/// output
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SplicedTrack {
    /// The input number of the track the encode reads. That track's entry
    /// gives the language and the flags
    pub from: u64,
    /// The track's number in the encoded stream, from 1
    pub number: u64,
    /// The input track's UID, for a track that replaces it. `None` for a
    /// derived track. The copy draws its UID when it opens
    pub uid: Option<u64>,
    /// Whether the track is added beside the track the encode reads,
    /// instead of replacing it. A derived track has its default flag off
    /// and no name
    pub derived: bool,
    /// The block addition mappings of the track's entry. The entry gets
    /// none of the mappings of the track the encode reads
    pub mappings: Vec<BlockAdditionMapping>,
    pub entry: EntryEdits,
}

/// What the copy holds of a spliced track
#[derive(Debug)]
struct Spliced {
    /// Its place in the output's tracks
    place: usize,
    uid: u64,
    /// The data of its entry in the encoded stream, once the copy has
    /// taken it
    encoded_entry: Option<Vec<u8>>,
    /// The DefaultDuration of its entry in the encoded stream. Zero when
    /// the entry has none
    default_duration: Duration,
    /// Whether the track its encode reads is a video track, once Tracks
    /// is read
    is_video: bool,
}

/// What the copy needs of a spliced track to write one of its blocks
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct SplicedOutput {
    /// The track's number in the output
    pub(super) number: u64,
    pub(super) uid: u64,
    /// How long a block without a BlockDuration lasts. Zero when the
    /// encoded stream does not say
    pub(super) default_duration: Duration,
    pub(super) is_video: bool,
}

/// A track the copy keeps
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeptTrack {
    /// Its number in the source
    pub number: u64,
    /// Checked against the entry. A mismatch fails the copy
    pub uid: u64,
    /// Its blocks are handed out and their frames replaced
    pub rewritten: bool,
    pub mappings: MappingEdits,
    pub codec_private: CodecPrivateEdit,
    pub entry: EntryEdits,
}

/// What the copy sets in a track's entry. Each field set is written,
/// whatever its value, in place of the entry's own
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EntryEdits {
    pub flags: BTreeMap<TrackFlag, bool>,
    pub name: Edit<String>,
    /// Written as LanguageBCP47 and as the legacy Language element
    pub language: Option<Language>,
}

impl EntryEdits {
    /// Whether an edit replaces or removes the entry's field `id`
    pub(super) fn replaces(&self, id: Id) -> bool {
        let flag = self.flags.keys().any(|flag| flag_id(*flag) == id);
        let name = id == id::NAME && self.name != Edit::Keep;
        let language = matches!(id, id::LANGUAGE | id::LANGUAGE_BCP47) && self.language.is_some();

        flag || name || language
    }

    /// Writes the fields the edits set
    pub(super) fn write(&self, out: &mut Vec<u8>) {
        for (_, field) in self.fields() {
            out.extend(field);
        }
    }

    /// The fields the edits set, each with its ID
    pub(super) fn fields(&self) -> Vec<(Id, Vec<u8>)> {
        let text = |id, value: &str| {
            let mut field = Vec::new();
            write_element(&mut field, id, value.as_bytes());
            (id, field)
        };
        let mut fields: Vec<(Id, Vec<u8>)> = (self.flags.iter())
            .map(|(&flag, &set)| {
                let mut field = Vec::new();
                write_uint(&mut field, flag_id(flag), u64::from(set));
                (flag_id(flag), field)
            })
            .collect();
        if let Edit::Set(name) = &self.name {
            fields.push(text(id::NAME, name));
        }

        if let Some(language) = &self.language {
            fields.push(text(id::LANGUAGE, &language.iso_639_2));
            fields.push(text(id::LANGUAGE_BCP47, &language.bcp47));
        }

        fields
    }
}

/// The element of `flag` in a TrackEntry
fn flag_id(flag: TrackFlag) -> Id {
    match flag {
        TrackFlag::Default => id::FLAG_DEFAULT,
        TrackFlag::Forced => id::FLAG_FORCED,
        TrackFlag::HearingImpaired => id::FLAG_HEARING_IMPAIRED,
        TrackFlag::VisualImpaired => id::FLAG_VISUAL_IMPAIRED,
        TrackFlag::Commentary => id::FLAG_COMMENTARY,
        TrackFlag::Original => id::FLAG_ORIGINAL,
        TrackFlag::TextDescriptions => id::FLAG_TEXT_DESCRIPTIONS,
    }
}

/// What the copy changes of a kept track's CodecPrivate. The copy writes
/// Tracks before it reads a block, so an edit reads the old CodecPrivate
/// alone
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CodecPrivateEdit {
    /// The CodecPrivate stays byte for byte
    #[default]
    Keep,
    /// The CodecPrivate becomes what the caller's `CodecPrivateOf` gives
    /// for it. A message it gives instead fails the copy
    FromCaller,
}

/// Gives the CodecPrivate a track gets, from the track's number in the
/// source and the CodecPrivate its entry holds. Or the message the copy
/// fails with
pub type CodecPrivateOf = fn(u64, &[u8]) -> Result<Vec<u8>, String>;

impl CodecPrivateEdit {
    /// The CodecPrivate of track `number` with the edit made, where
    /// `from_caller` gives it. `None` when it stays as it is
    fn edited(
        self,
        number: u64,
        codec_private: &[u8],
        from_caller: CodecPrivateOf,
    ) -> Result<Option<Vec<u8>>, Error> {
        match self {
            CodecPrivateEdit::Keep => Ok(None),
            CodecPrivateEdit::FromCaller => {
                let edited = from_caller(number, codec_private).map_err(Error::Format)?;
                Ok((edited != codec_private).then_some(edited))
            }
        }
    }
}

/// What the copy changes of a track's block addition mappings.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MappingEdits {
    /// The mappings of these BlockAddIDTypes are removed, with their
    /// BlockAdditions
    pub remove: Vec<u64>,
    /// Added after the entry's last field
    pub add: Vec<BlockAdditionMapping>,
    pub max_block_addition_id: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockAdditionMapping {
    /// BlockAddIDValue: the BlockAddID of the BlockMores the mapping is
    /// for. `None` for a mapping that says something of the track as a
    /// whole
    pub id_value: Option<u64>,
    pub name: Option<String>,
    pub id_type: u64,
    /// Written when it holds a byte
    pub extra_data: Vec<u8>,
}

impl BlockAdditionMapping {
    pub fn write(&self, out: &mut Vec<u8>) {
        let mut data = Vec::new();
        if let Some(value) = self.id_value {
            write_uint(&mut data, id::BLOCK_ADD_ID_VALUE, value);
        }
        if let Some(name) = &self.name {
            write_element(&mut data, id::BLOCK_ADD_ID_NAME, name.as_bytes());
        }
        write_uint(&mut data, id::BLOCK_ADD_ID_TYPE, self.id_type);
        if !self.extra_data.is_empty() {
            write_element(&mut data, id::BLOCK_ADD_ID_EXTRA_DATA, &self.extra_data);
        }
        write_element(out, id::BLOCK_ADDITION_MAPPING, &data);
    }
}

/// What a rewritten track's entry says of how its frames are read
#[derive(Debug)]
pub(super) struct FrameCodec {
    pub(super) codec_id: Option<Vec<u8>>,
    pub(super) codec_private: Option<Vec<u8>>,
}

/// The output's tracks, and what the copy makes of the input's others
#[derive(Debug)]
pub(super) struct TrackSet {
    /// In output order. Output track n is the nth, as mkvmerge numbers
    /// tracks
    tracks: Vec<OutputTrack>,
    /// Each kept track's place in `tracks`, by its number in the source.
    /// The copy looks a track up for every block, so the maps by a track's
    /// number are the kind that is quickest for a handful of small keys
    places: BTreeMap<u64, usize>,
    /// The spliced tracks, each by the source track its encode reads and
    /// its number in the encoded stream
    spliced: HashMap<(u64, u64), Spliced>,
    /// Of every track of the output
    uids: HashSet<u64>,
    /// The source's entry of each track an encode reads, by the track's
    /// source number. `None` until Tracks is read
    fed: BTreeMap<u64, Option<Vec<u8>>>,
    /// Whether the output has a video track, once Tracks is read. A spliced
    /// track counts when the track its encode reads is a video track
    has_video: bool,
    /// The BlockAddIDs of the removed mappings, once Tracks is
    /// read
    removed_additions: BTreeMap<u64, HashSet<u64>>,
    /// The kept tracks' DefaultDurations, once Tracks is read
    default_durations: BTreeMap<u64, Duration>,
    /// The rewritten tracks' CodecIDs and CodecPrivates, once Tracks is
    /// read
    frame_codecs: BTreeMap<u64, FrameCodec>,
    /// What gives the CodecPrivate of a track whose edit is `FromCaller`
    codec_private_of: CodecPrivateOf,
}

impl TrackSet {
    /// The set of `tracks`, with `fed` the source numbers of the tracks
    /// the encodes read. The track a spliced track is made of is fed
    /// whether `fed` names it or not
    pub(super) fn new(
        tracks: Vec<OutputTrack>,
        fed: &[u64],
        codec_private_of: CodecPrivateOf,
    ) -> Result<TrackSet, Error> {
        let mut fed: BTreeMap<u64, Option<Vec<u8>>> =
            fed.iter().map(|number| (*number, None)).collect();
        let mut places = BTreeMap::new();
        let mut uids = HashSet::new();
        for (place, track) in tracks.iter().enumerate() {
            match track {
                OutputTrack::Kept(kept) => {
                    if places.insert(kept.number, place).is_some() {
                        return Err(Error::Format(format!(
                            "track {} is kept twice",
                            kept.number
                        )));
                    }
                    uids.insert(kept.uid);
                }
                OutputTrack::Spliced(track) => uids.extend(track.uid),
            }
        }

        let mut spliced = HashMap::new();
        for (place, track) in tracks.iter().enumerate() {
            let OutputTrack::Spliced(track) = track else {
                continue;
            };
            // a derived track is new to the file, so its UID is drawn
            let uid = match track.uid {
                Some(uid) => uid,
                None => new_uid(&uids)?,
            };
            uids.insert(uid);

            let held = Spliced {
                place,
                uid,
                encoded_entry: None,
                default_duration: Duration::ZERO,
                is_video: false,
            };
            if spliced.insert((track.from, track.number), held).is_some() {
                return Err(Error::Format(format!(
                    "track {} of the encode of track {} is taken twice",
                    track.number, track.from
                )));
            }
            fed.entry(track.from).or_default();
        }

        Ok(TrackSet {
            tracks,
            places,
            spliced,
            uids,
            fed,
            has_video: false,
            removed_additions: BTreeMap::new(),
            default_durations: BTreeMap::new(),
            frame_codecs: BTreeMap::new(),
            codec_private_of,
        })
    }

    /// The UIDs of the output's tracks
    pub(super) fn uids(&self) -> &HashSet<u64> {
        &self.uids
    }

    /// The UID of source track `number`. `None` when it is dropped
    pub(super) fn uid(&self, number: u64) -> Option<u64> {
        self.kept(number).map(|track| track.uid)
    }

    /// The output number of source track `number`. `None` when it is
    /// dropped
    pub(super) fn output(&self, number: u64) -> Option<u64> {
        self.places.get(&number).map(|place| *place as u64 + 1)
    }

    pub(super) fn rewritten(&self, number: u64) -> bool {
        self.kept(number).is_some_and(|track| track.rewritten)
    }

    /// Source track `number`, when the copy keeps it
    fn kept(&self, number: u64) -> Option<&KeptTrack> {
        self.tracks.get(*self.places.get(&number)?)?.kept()
    }

    /// The source numbers of the tracks the encodes read, lowest number
    /// first
    pub(super) fn fed(&self) -> impl Iterator<Item = u64> {
        self.fed.keys().copied()
    }

    /// The data of the source's entry of fed track `number`. `None` until
    /// Tracks is read
    pub(super) fn fed_entry(&self, number: u64) -> Option<&[u8]> {
        self.fed.get(&number)?.as_deref()
    }

    /// Whether fed track `number` is a video track. False until Tracks is
    /// read
    pub(super) fn fed_is_video(&self, number: u64) -> bool {
        let track_type = (self.fed_entry(number))
            .and_then(|entry| children(entry).ok())
            .and_then(|fields| uint_child(&fields, id::TRACK_TYPE).ok().flatten());

        track_type == Some(VIDEO_TRACK_TYPE)
    }

    /// How many tracks of encoded streams the output has
    pub(super) fn spliced_count(&self) -> usize {
        self.spliced.len()
    }

    /// The source track each encode reads and the number of each track of
    /// its stream that the output takes, in the order of the two numbers
    pub(super) fn spliced_tracks(&self) -> Vec<(u64, u64)> {
        let mut tracks: Vec<(u64, u64)> = self.spliced.keys().copied().collect();
        tracks.sort_unstable();
        tracks
    }

    /// What the output makes of track `number` of the encoded stream of
    /// source track `from`. `None` for a track the output does not take
    pub(super) fn spliced_output(&self, from: u64, number: u64) -> Option<SplicedOutput> {
        let spliced = self.spliced.get(&(from, number))?;

        Some(SplicedOutput {
            number: spliced.place as u64 + 1,
            uid: spliced.uid,
            default_duration: spliced.default_duration,
            is_video: spliced.is_video,
        })
    }

    /// The bytes the edits of the spliced tracks' entries add at most
    pub(super) fn spliced_edits_len(&self) -> u64 {
        let spliced = self.tracks.iter().filter_map(|track| match track {
            OutputTrack::Spliced(track) => Some(&track.entry),
            OutputTrack::Kept(_) => None,
        });
        let mut written = Vec::new();
        for entry in spliced {
            entry.write(&mut written);
        }

        written.len() as u64
    }

    /// How many spliced tracks are made of a video track. 0 until Tracks
    /// is read
    pub(super) fn spliced_video_count(&self) -> usize {
        self.spliced.values().filter(|s| s.is_video).count()
    }

    /// Whether the output has a video track, kept or spliced. `false`
    /// until Tracks is read
    pub(super) fn has_video(&self) -> bool {
        self.has_video
    }

    /// The UIDs of the spliced tracks, in output order
    pub(super) fn spliced_uids(&self) -> Vec<u64> {
        let spliced = self.tracks.iter().filter_map(|track| match track {
            OutputTrack::Spliced(track) => Some(self.spliced[&(track.from, track.number)].uid),
            OutputTrack::Kept(_) => None,
        });

        spliced.collect()
    }

    /// Takes `entry`, the data of the entry that track `number` has in the
    /// encoded stream of source track `from`. Returns the UID the track
    /// has in the output, and whether it is FLAC. A track the output does
    /// not take fails
    pub(super) fn take_encoded_entry(
        &mut self,
        from: u64,
        number: u64,
        entry: &[u8],
    ) -> Result<(u64, bool), Error> {
        let Some(spliced) = self.spliced.get_mut(&(from, number)) else {
            return Err(Error::Format(format!(
                "the encode of track {from} wrote a track {number}, which the output does not take"
            )));
        };
        let fields = children(entry)?;
        let default_duration = uint_child(&fields, id::DEFAULT_DURATION)?;
        spliced.default_duration = Duration::from_nanos(default_duration.unwrap_or(0));
        spliced.encoded_entry = Some(entry.to_vec());

        Ok((spliced.uid, flac::is_flac(&fields)))
    }

    /// The BlockAddIDs whose BlockMores source track `number` loses.
    pub(super) fn removed_additions(&self, number: u64) -> Option<&HashSet<u64>> {
        self.removed_additions.get(&number)
    }

    /// Kept track `number`'s DefaultDuration. Zero when it has none
    pub(super) fn default_duration(&self, number: u64) -> Duration {
        self.default_durations
            .get(&number)
            .copied()
            .unwrap_or_default()
    }

    /// Rewritten track `number`'s CodecID and CodecPrivate
    pub(super) fn frame_codec(&self, number: u64) -> Option<&FrameCodec> {
        self.frame_codecs.get(&number)
    }

    /// Checks Tracks' `data` against the plan. Notes the kept tracks'
    /// DefaultDurations, the rewritten tracks' CodecIDs and CodecPrivates,
    /// and the BlockAddIDs of the mappings to remove. Keeps the entry of
    /// each track an encode reads, for its feed and for the spliced tracks
    /// made of it. Notes for each spliced track whether the track its
    /// encode reads is video
    pub(super) fn read_tracks(&mut self, data: &[u8]) -> Result<(), Error> {
        let entries = self.entries(data)?;
        for (number, fed_entry) in &mut self.fed {
            let entry = entries.get(number).ok_or_else(|| {
                Error::Format(format!("the source has no track {number} to encode"))
            })?;
            *fed_entry = Some(entry.data.to_vec());
        }

        for ((from, _), spliced) in &mut self.spliced {
            let fields = children(entries[from].data)?;
            spliced.is_video = uint_child(&fields, id::TRACK_TYPE)? == Some(VIDEO_TRACK_TYPE);
            self.has_video |= spliced.is_video;
        }

        for track in &self.tracks {
            let Some(track) = track.kept() else {
                continue;
            };
            let fields = children(entries[&track.number].data)?;
            self.has_video |= uint_child(&fields, id::TRACK_TYPE)? == Some(VIDEO_TRACK_TYPE);
            if let Some(nanoseconds) = uint_child(&fields, id::DEFAULT_DURATION)? {
                let duration = Duration::from_nanos(nanoseconds);
                self.default_durations.insert(track.number, duration);
            }

            if track.rewritten {
                let data_of = |field_id| {
                    let field = fields.iter().find(|f| f.header.id == field_id);
                    field.map(|field| field.data.to_vec())
                };
                let codec = FrameCodec {
                    codec_id: data_of(id::CODEC_ID),
                    codec_private: data_of(id::CODEC_PRIVATE),
                };
                self.frame_codecs.insert(track.number, codec);
            }

            let mut ids = HashSet::new();
            for mapping in fields {
                if mapping.header.id != id::BLOCK_ADDITION_MAPPING
                    || !track.mappings.remove.contains(&mapping_type(mapping.data)?)
                {
                    continue;
                }
                let fields = children(mapping.data)?;
                ids.extend(uint_child(&fields, id::BLOCK_ADD_ID_VALUE)?);
            }
            if !ids.is_empty() {
                self.removed_additions.insert(track.number, ids);
            }
        }

        Ok(())
    }

    /// Tracks with the entries of the output's tracks in output order,
    /// where the first entry was, each with its output number.
    ///
    /// The copy meets Tracks before ffmpeg has written anything, so it
    /// first writes the kept entries alone. `None` for `flac_totals` writes
    /// those. Once the encoded streams have ended, the copy writes Tracks
    /// again with the spliced entries. `flac_totals` then holds the totals
    /// of the FLAC tracks among them, by UID
    pub(super) fn write_tracks(
        &self,
        out: &mut Vec<u8>,
        header: Header,
        data: &[u8],
        flac_totals: Option<&HashMap<u64, FlacTotals>>,
    ) -> Result<(), Error> {
        let entries = self.entries(data)?;
        let mut first = true;
        rebuild(out, header, data, |out, child| {
            match child.header.id {
                id::TRACK_ENTRY if first => {
                    first = false;
                    for (place, track) in self.tracks.iter().enumerate() {
                        let number = place as u64 + 1;
                        match (track, flac_totals) {
                            (OutputTrack::Kept(track), _) => {
                                let entry = &entries[&track.number];
                                self.write_entry(out, entry, number, track)?;
                            }
                            (OutputTrack::Spliced(track), Some(flac_totals)) => {
                                self.write_spliced_entry(out, track, flac_totals)?;
                            }
                            (OutputTrack::Spliced(_), None) => {}
                        }
                    }
                }
                id::TRACK_ENTRY => {}
                _ => out.extend_from_slice(child.bytes),
            }
            Ok(())
        })
    }

    /// The entry of the spliced track `track`. Its codec fields are the
    /// ones ffmpeg wrote. Its language, its flags and its name are those
    /// of the source track the encode reads, since ffmpeg writes none. It
    /// is enabled, as mkvmerge writes an encoded track. A derived track has
    /// its default flag off and no name. A video track's Video master takes
    /// fields from both entries. The entry's mappings are `track.mappings`,
    /// after every other field
    fn write_spliced_entry(
        &self,
        out: &mut Vec<u8>,
        track: &SplicedTrack,
        flac_totals: &HashMap<u64, FlacTotals>,
    ) -> Result<(), Error> {
        let SplicedTrack { from, number, .. } = *track;
        let Spliced {
            place,
            uid,
            encoded_entry,
            ..
        } = &self.spliced[&(from, number)];
        let (Some(encoded), Some(fed)) = (encoded_entry, self.fed_entry(from)) else {
            return Err(Error::Format(format!(
                "the encode of track {from} wrote no track {number}"
            )));
        };

        let mut data = Vec::new();
        write_uint(&mut data, id::TRACK_NUMBER, *place as u64 + 1);
        write_uint(&mut data, id::TRACK_UID, *uid);
        let fed_fields = children(fed)?;
        for field in &fed_fields {
            match field.header.id {
                field_id if track.entry.replaces(field_id) => {}
                id::FLAG_DEFAULT | id::NAME if track.derived => {}
                id::FLAG_DEFAULT
                | id::FLAG_FORCED
                | id::FLAG_HEARING_IMPAIRED
                | id::FLAG_VISUAL_IMPAIRED
                | id::FLAG_TEXT_DESCRIPTIONS
                | id::FLAG_ORIGINAL
                | id::FLAG_COMMENTARY
                | id::NAME
                | id::LANGUAGE
                | id::LANGUAGE_BCP47 => data.extend_from_slice(field.bytes),
                _ => {}
            }
        }

        if track.derived && !track.entry.replaces(id::FLAG_DEFAULT) {
            // an entry without the flag has it on
            write_uint(&mut data, id::FLAG_DEFAULT, 0);
        }

        track.entry.write(&mut data);

        let fed_video = fed_fields.iter().find(|f| f.header.id == id::VIDEO);
        let fed_video = fed_video.map(|video| video.data);
        let fields = children(encoded)?;
        let is_flac = flac::is_flac(&fields);
        let totals = flac_totals.get(uid);
        for field in fields {
            match (field.header.id, totals) {
                (id::VIDEO, _) => write_spliced_video(&mut data, field.data, fed_video)?,
                (id::CODEC_PRIVATE, Some(totals)) => {
                    let finished = totals.finished_codec_private(field.data)?;
                    write_element(&mut data, id::CODEC_PRIVATE, &finished);
                }
                // ffmpeg writes a BitDepth of 32 for a lossy codec. A lossy
                // codec's samples have no bit depth
                (id::AUDIO, _) if !is_flac => {
                    rebuild(&mut data, field.header, field.data, |out, child| {
                        if child.header.id != id::BIT_DEPTH {
                            out.extend_from_slice(child.bytes);
                        }
                        Ok(())
                    })?;
                }
                (
                    id::TRACK_TYPE
                    | id::FLAG_LACING
                    | id::CODEC_ID
                    | id::CODEC_PRIVATE
                    | id::CODEC_DELAY
                    | id::SEEK_PRE_ROLL
                    | id::DEFAULT_DURATION
                    | id::AUDIO,
                    _,
                ) => data.extend_from_slice(field.bytes),
                _ => {}
            }
        }

        for mapping in &track.mappings {
            mapping.write(&mut data);
        }

        write_element(out, id::TRACK_ENTRY, &data);

        Ok(())
    }

    /// The entries of Tracks' `data` by number. A kept track without an
    /// entry, or whose entry has another UID, fails
    fn entries<'a>(&self, data: &'a [u8]) -> Result<HashMap<u64, Child<'a>>, Error> {
        let mut entries = HashMap::new();
        let mut uids = HashMap::new();
        for entry in children(data)? {
            if entry.header.id != id::TRACK_ENTRY {
                continue;
            }
            let fields = children(entry.data)?;
            let number = uint_child(&fields, id::TRACK_NUMBER)?
                .ok_or_else(|| Error::Format("a track entry has no TrackNumber".to_owned()))?;
            if entries.insert(number, entry).is_some() {
                return Err(Error::Format(format!(
                    "two track entries have number {number}"
                )));
            }
            uids.insert(number, uint_child(&fields, id::TRACK_UID)?);
        }

        for track in &self.tracks {
            let OutputTrack::Kept(track) = track else {
                continue;
            };
            match uids.get(&track.number) {
                Some(uid) if *uid == Some(track.uid) => {}
                Some(_) => {
                    return Err(Error::Format(format!(
                        "the entry of track {} does not have UID {}",
                        track.number, track.uid
                    )));
                }
                None => {
                    return Err(Error::Format(format!(
                        "the source has no track {}",
                        track.number
                    )));
                }
            }
        }
        Ok(entries)
    }

    /// `entry`, the entry of the kept `track`, with its output number and
    /// the track's mapping, CodecPrivate and entry edits made. A
    /// TrackOperation that names a dropped track is left out
    fn write_entry(
        &self,
        out: &mut Vec<u8>,
        entry: &Child,
        number: u64,
        track: &KeptTrack,
    ) -> Result<(), Error> {
        let mappings = &track.mappings;
        let fields = children(entry.data)?;
        let has_max = (fields.iter()).any(|f| f.header.id == id::MAX_BLOCK_ADDITION_ID);

        let mut body = Vec::new();
        let header = rebuild_to_end(&mut body, entry.header, entry.data, |out, rebuilt| {
            let Rebuilt::Child(field) = rebuilt else {
                if let (false, Some(max)) = (has_max, mappings.max_block_addition_id) {
                    write_uint(out, id::MAX_BLOCK_ADDITION_ID, max);
                }
                for mapping in &mappings.add {
                    mapping.write(out);
                }
                track.entry.write(out);
                return Ok(());
            };

            match (field.header.id, mappings.max_block_addition_id) {
                (field_id, _) if track.entry.replaces(field_id) => {}
                (id::TRACK_NUMBER, _) => write_uint_like(out, &field, number),
                (id::TRACK_OPERATION, _) if !self.names_kept(field.data)? => {}
                (id::MAX_BLOCK_ADDITION_ID, Some(max)) => write_uint_like(out, &field, max),
                (id::BLOCK_ADDITION_MAPPING, _)
                    if mappings.remove.contains(&mapping_type(field.data)?) => {}
                (id::CODEC_PRIVATE, _) => {
                    let (edit, from_caller) = (track.codec_private, self.codec_private_of);
                    match edit.edited(track.number, field.data, from_caller)? {
                        Some(edited) => write_element(out, id::CODEC_PRIVATE, &edited),
                        None => out.extend_from_slice(field.bytes),
                    }
                }
                _ => out.extend_from_slice(field.bytes),
            }
            Ok(())
        })?;
        header.write(out);
        out.extend(body);

        Ok(())
    }

    /// Whether every track a TrackOperation's `data` names is kept
    fn names_kept(&self, data: &[u8]) -> Result<bool, Error> {
        operation_names_kept(data, &|uid| self.uids.contains(&uid))
    }

    /// Chapters without the dropped tracks: their UIDs are removed from
    /// every ChapterTrack that names a kept track. One that names dropped
    /// tracks alone stays as it is, since without it the chapter would
    /// apply to every track
    pub(super) fn write_chapters(
        &self,
        out: &mut Vec<u8>,
        header: Header,
        data: &[u8],
    ) -> Result<(), Error> {
        let kept = |uid| self.uids.contains(&uid);

        rebuild(out, header, data, |out, child| {
            write_chapter_child(out, child, &kept)
        })
    }
}

/// Whether every track a TrackOperation's `data` names is one `kept`
/// takes
pub(super) fn operation_names_kept(data: &[u8], kept: &dyn Fn(u64) -> bool) -> Result<bool, Error> {
    for child in children(data)? {
        let names_kept = match child.header.id {
            id::TRACK_COMBINE_PLANES | id::TRACK_PLANE | id::TRACK_JOIN_BLOCKS => {
                operation_names_kept(child.data, kept)?
            }
            id::TRACK_PLANE_UID | id::TRACK_JOIN_UID => kept(read_uint(child.data)?),
            _ => true,
        };
        if !names_kept {
            return Ok(false);
        }
    }

    Ok(true)
}

/// `child`, a child of Chapters, of an EditionEntry or of a ChapterAtom,
/// without the tracks `kept` does not take: their UIDs are removed from
/// every ChapterTrack that names a kept track. One that names dropped
/// tracks alone stays as it is, since without it the chapter would apply
/// to every track
pub(super) fn write_chapter_child(
    out: &mut Vec<u8>,
    child: Child,
    kept: &dyn Fn(u64) -> bool,
) -> Result<(), Error> {
    match child.header.id {
        id::EDITION_ENTRY | id::CHAPTER_ATOM => {
            rebuild(out, child.header, child.data, |out, child| {
                write_chapter_child(out, child, kept)
            })
        }
        id::CHAPTER_TRACK => {
            let mut track = Vec::new();
            let mut names_kept = false;
            rebuild(&mut track, child.header, child.data, |out, field| {
                if field.header.id == id::CHAPTER_TRACK_UID {
                    if !kept(read_uint(field.data)?) {
                        return Ok(());
                    }
                    names_kept = true;
                }
                out.extend_from_slice(field.bytes);
                Ok(())
            })?;
            match names_kept {
                true => out.extend(track),
                false => out.extend_from_slice(child.bytes),
            }
            Ok(())
        }
        _ => {
            out.extend_from_slice(child.bytes);
            Ok(())
        }
    }
}

/// `child`, a child of Chapters, of an EditionEntry or of a ChapterAtom,
/// with each ChapterTrackUID of `from` naming `to`
pub(super) fn write_retargeted_chapter_child(
    out: &mut Vec<u8>,
    child: Child,
    from: u64,
    to: u64,
) -> Result<(), Error> {
    match child.header.id {
        id::EDITION_ENTRY | id::CHAPTER_ATOM | id::CHAPTER_TRACK => {
            rebuild(out, child.header, child.data, |out, child| {
                write_retargeted_chapter_child(out, child, from, to)
            })
        }
        id::CHAPTER_TRACK_UID if read_uint(child.data)? == from => {
            write_uint(out, id::CHAPTER_TRACK_UID, to);
            Ok(())
        }
        _ => {
            out.extend_from_slice(child.bytes);
            Ok(())
        }
    }
}

/// The Video master of a spliced video track's entry. `encoded` is the
/// data of the master ffmpeg wrote. `fed` is the data of the master of
/// the track the encode reads.
///
/// The pixel size is ffmpeg's. The input's PixelCrop fields are left out,
/// since ffmpeg took that crop off the picture it encoded. The display
/// size is the input's when ffmpeg's pixel size is the input's and the
/// input crops nothing. Otherwise it is ffmpeg's. Every other field is
/// the input's, so the output keeps the input's colour fields
fn write_spliced_video(out: &mut Vec<u8>, encoded: &[u8], fed: Option<&[u8]>) -> Result<(), Error> {
    const PIXEL_SIZE: [Id; 2] = [id::PIXEL_WIDTH, id::PIXEL_HEIGHT];
    const DISPLAY_SIZE: [Id; 3] = [id::DISPLAY_WIDTH, id::DISPLAY_HEIGHT, id::DISPLAY_UNIT];
    const PIXEL_CROP: [Id; 4] = [
        id::PIXEL_CROP_BOTTOM,
        id::PIXEL_CROP_TOP,
        id::PIXEL_CROP_LEFT,
        id::PIXEL_CROP_RIGHT,
    ];

    let encoded = children(encoded)?;
    let fed = fed.map(children).transpose()?.unwrap_or_default();
    let pixel_size = |fields: &[Child]| {
        let width = uint_child(fields, id::PIXEL_WIDTH)?;
        let height = uint_child(fields, id::PIXEL_HEIGHT)?;
        Ok::<_, Error>((width, height))
    };
    let mut cropped = false;
    for field in fed.iter().filter(|f| PIXEL_CROP.contains(&f.header.id)) {
        cropped |= read_uint(field.data)? > 0;
    }
    let kept_size = !cropped && pixel_size(&encoded)? == pixel_size(&fed)?;
    let display_size_from = if kept_size { &fed } else { &encoded };

    let mut data = Vec::new();
    let mut copy_fields = |fields: &[Child], ids: &[Id]| {
        for field in fields.iter().filter(|f| ids.contains(&f.header.id)) {
            data.extend_from_slice(field.bytes);
        }
    };
    copy_fields(&encoded, &PIXEL_SIZE);
    copy_fields(display_size_from, &DISPLAY_SIZE);
    for field in &fed {
        let field_id = field.header.id;
        let replaced = PIXEL_SIZE.contains(&field_id) || DISPLAY_SIZE.contains(&field_id);
        // a CRC-32 of the input's master is not true of the new one
        if !replaced && !PIXEL_CROP.contains(&field_id) && field_id != id::CRC_32 {
            data.extend_from_slice(field.bytes);
        }
    }

    write_element(out, id::VIDEO, &data);

    Ok(())
}

/// The CodecPrivate of `entry`, the data of a TrackEntry. `None` when the
/// entry has none
pub fn codec_private(entry: &[u8]) -> Result<Option<&[u8]>, Error> {
    let found = first_child(entry, id::CODEC_PRIVATE)?;

    Ok(found.map(|field| field.data))
}

/// The CodecID of `entry`, the data of a TrackEntry. `None` when the entry
/// has none
pub fn codec_id(entry: &[u8]) -> Result<Option<&[u8]>, Error> {
    let found = first_child(entry, id::CODEC_ID)?;

    Ok(found.map(|field| field.data))
}

/// `entry`, the data of a TrackEntry, with `codec_private` in place of its
/// CodecPrivate
pub fn with_codec_private(entry: &[u8], codec_private: &[u8]) -> Result<Vec<u8>, Error> {
    let mut written = Vec::with_capacity(entry.len() + 16);
    for field in children(entry)? {
        match field.header.id {
            id::CODEC_PRIVATE => write_element(&mut written, id::CODEC_PRIVATE, codec_private),
            _ => written.extend_from_slice(field.bytes),
        }
    }

    Ok(written)
}

/// A track UID no track in `taken` has, drawn at random
fn new_uid(taken: &HashSet<u64>) -> Result<u64, Error> {
    loop {
        let mut bytes = [0; 8];
        getrandom::fill(&mut bytes).map_err(io::Error::from)?;
        let uid = u64::from_be_bytes(bytes);
        // a UID is never 0
        if uid != 0 && !taken.contains(&uid) {
            return Ok(uid);
        }
    }
}

/// The BlockAddIDType of a BlockAdditionMapping's `data`
fn mapping_type(data: &[u8]) -> Result<u64, Error> {
    Ok(uint_child(&children(data)?, id::BLOCK_ADD_ID_TYPE)?.unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::first_two_bytes;
    use crate::testing::{Element, track_entry};

    fn kept(order: &[u64]) -> TrackSet {
        let tracks = order.iter().map(|&number| OutputTrack::Kept(track(number)));
        TrackSet::new(tracks.collect(), &[], first_two_bytes).unwrap()
    }

    /// Track `number` kept as it is
    fn track(number: u64) -> KeptTrack {
        KeptTrack {
            number,
            uid: uid(number),
            rewritten: false,
            mappings: MappingEdits::default(),
            codec_private: CodecPrivateEdit::Keep,
            ..Default::default()
        }
    }

    fn uid(number: u64) -> u64 {
        100 + number
    }

    fn written(
        write: impl Fn(&mut Vec<u8>, Header, &[u8]) -> Result<(), Error>,
        element: &Element,
    ) -> Result<Vec<u8>, Error> {
        let bytes = element.bytes();
        let header = Header::parse(&bytes)?;
        let mut out = Vec::new();
        write(&mut out, header, &bytes[header.len()..])?;
        Ok(out)
    }

    /// A TrackOperation joining the blocks of the tracks `numbers` name
    fn joined(numbers: &[u64]) -> Element {
        let uids = numbers
            .iter()
            .map(|n| Element::uint(id::TRACK_JOIN_UID, uid(*n)));
        Element::Master(
            id::TRACK_OPERATION,
            vec![Element::Master(id::TRACK_JOIN_BLOCKS, uids.collect())],
        )
    }

    #[test]
    fn an_entrys_codec_private_is_replaced_and_its_other_fields_kept() {
        let entry = track_entry(
            1,
            uid(1),
            vec![Element::Data(id::CODEC_PRIVATE, vec![1, 2])],
        );
        let entry = entry.bytes();
        let data = &entry[Header::parse(&entry).unwrap().len()..];

        let replaced = with_codec_private(data, &[7, 8, 9]).unwrap();
        assert_eq!(codec_private(&replaced).unwrap(), Some(&[7, 8, 9][..]));
        let field_ids = |data: &[u8]| -> Vec<u32> {
            let fields = children(data).unwrap();
            fields.iter().map(|field| field.header.id).collect()
        };
        assert_eq!(field_ids(&replaced), field_ids(data));
    }

    #[test]
    fn a_kept_tracks_codec_private_is_what_its_edit_makes_of_it() {
        use CodecPrivateEdit::{FromCaller, Keep};
        let long = vec![1, 2, 3];
        let tracks_with = |codec_private: Vec<u8>| {
            let entry = track_entry(
                1,
                uid(1),
                vec![Element::Data(id::CODEC_PRIVATE, codec_private)],
            );
            Element::Master(id::TRACKS, vec![entry])
        };
        // the written Tracks, and the CodecPrivate of its one entry
        let edited = |edit: CodecPrivateEdit, input: &[u8]| {
            let track = KeptTrack {
                codec_private: edit,
                ..track(1)
            };
            let tracks =
                TrackSet::new(vec![OutputTrack::Kept(track)], &[], first_two_bytes).unwrap();
            let write = |o: &mut Vec<u8>, h, d: &[u8]| tracks.write_tracks(o, h, d, None);
            let out = written(write, &tracks_with(input.to_vec()))?;
            let entries = children(&out[Header::parse(&out)?.len()..])?;
            let written = codec_private(entries[0].data)?.map(<[u8]>::to_vec);

            Ok::<_, Error>((out, written))
        };

        let short = vec![1, 2];
        let (_, rewritten) = edited(FromCaller, &long).unwrap();
        assert_eq!(rewritten, Some(short.clone()));
        // without the edit, or with nothing to change, Tracks stays byte
        // for byte
        let (kept, _) = edited(Keep, &long).unwrap();
        assert_eq!(kept, tracks_with(long).bytes());
        let (unchanged, _) = edited(FromCaller, &short).unwrap();
        assert_eq!(unchanged, tracks_with(short).bytes());
        // a message the caller gives fails the edit, word for word
        let failed = edited(FromCaller, &[1]);
        let message = "the CodecPrivate of track 1 has fewer than two bytes";
        assert!(
            matches!(&failed, Err(Error::Format(given)) if given == message),
            "got: {failed:?}"
        );
    }

    #[test]
    fn the_kept_entries_go_out_in_output_order_with_their_new_numbers() {
        let private = || Element::Data(id::CODEC_PRIVATE, vec![1, 2]);
        let input = Element::Checked(
            id::TRACKS,
            vec![
                track_entry(1, uid(1), vec![private(), joined(&[3])]),
                track_entry(2, uid(2), Vec::new()),
                track_entry(3, uid(3), vec![joined(&[1, 2])]),
            ],
        );

        // track 2 is dropped, and so is the operation that names it
        let tracks = kept(&[3, 1]);
        let output = written(|o, h, d| tracks.write_tracks(o, h, d, None), &input);
        let expected = Element::Checked(
            id::TRACKS,
            vec![
                track_entry(1, uid(3), Vec::new()),
                track_entry(2, uid(1), vec![private(), joined(&[3])]),
            ],
        );
        assert_eq!(output.unwrap(), expected.bytes());
        assert_eq!(tracks.output(3), Some(1));
        assert_eq!(tracks.output(2), None);
    }

    #[test]
    fn an_entry_that_differs_from_the_plan_fails() {
        let input = Element::Master(
            id::TRACKS,
            vec![
                track_entry(1, uid(1), Vec::new()),
                track_entry(2, 7, Vec::new()),
            ],
        );
        let refused = |order: &[u64], reason: &str| {
            let tracks = kept(order);
            let output = written(|o, h, d| tracks.write_tracks(o, h, d, None), &input);
            matches!(output, Err(Error::Format(r)) if r.contains(reason))
        };

        assert!(refused(
            &[1, 2],
            "the entry of track 2 does not have UID 102"
        ));
        assert!(refused(&[1, 3], "the source has no track 3"));
        assert!(matches!(
            TrackSet::new(vec![OutputTrack::Kept(track(1)); 2], &[], first_two_bytes),
            Err(Error::Format(_))
        ));
    }

    /// What the entry of source track 2 says of the track, apart from its
    /// codec
    fn described() -> Vec<Element> {
        vec![
            Element::Data(id::NAME, b"Main".to_vec()),
            Element::Data(id::LANGUAGE, b"ger".to_vec()),
            Element::Data(id::LANGUAGE_BCP47, b"de".to_vec()),
            Element::uint(id::FLAG_DEFAULT, 1),
            Element::uint(id::FLAG_COMMENTARY, 1),
        ]
    }

    /// Track 1, and track 2 as `described`
    fn source() -> Element {
        let codec = Element::Data(id::CODEC_ID, b"A_TRUEHD".to_vec());
        Element::Master(
            id::TRACKS,
            vec![
                track_entry(1, uid(1), Vec::new()),
                track_entry(2, uid(2), [described(), vec![codec]].concat()),
            ],
        )
    }

    /// The codec fields of an AC-3 entry. ffmpeg writes a BitDepth, which
    /// the copy leaves out
    fn ac3_fields(depth: bool) -> Vec<Element> {
        let depth = depth.then(|| Element::uint(id::BIT_DEPTH, 32));
        let audio = [Element::uint(id::CHANNELS, 6)].into_iter().chain(depth);
        vec![
            Element::uint(id::FLAG_LACING, 0),
            Element::Data(id::CODEC_ID, b"A_AC3".to_vec()),
            Element::uint(id::CODEC_DELAY, 5_804_989),
            Element::uint(id::TRACK_TYPE, 2),
            Element::uint(id::DEFAULT_DURATION, 32_000_000),
            Element::Master(id::AUDIO, audio.collect()),
        ]
    }

    /// The data of the entry ffmpeg writes for the only track of an encoded
    /// stream: a UID and a language of its own, the default flag off, then
    /// `codec`
    fn ffmpeg_entry(codec: Vec<Element>) -> Vec<u8> {
        let own = vec![
            Element::Data(id::LANGUAGE, b"und".to_vec()),
            Element::uint(id::FLAG_DEFAULT, 0),
        ];
        track_entry(1, 999, [own, codec].concat()).data()
    }

    /// The output's Tracks of `source`, once the encoded streams have ended
    fn with_spliced(tracks: &TrackSet, flac: &HashMap<u64, FlacTotals>) -> Result<Vec<u8>, Error> {
        written(
            |o, h, d| tracks.write_tracks(o, h, d, Some(flac)),
            &source(),
        )
    }

    #[test]
    fn a_spliced_entry_has_ffmpegs_codec_fields_and_describes_its_source_track() {
        let replaced = SplicedTrack {
            from: 2,
            number: 1,
            uid: Some(uid(2)),
            derived: false,
            mappings: Vec::new(),
            ..Default::default()
        };
        let set = vec![OutputTrack::Kept(track(1)), OutputTrack::Spliced(replaced)];
        let mut tracks = TrackSet::new(set, &[], first_two_bytes).unwrap();
        tracks.read_tracks(&source().data()).unwrap();
        let taken = tracks.take_encoded_entry(2, 1, &ffmpeg_entry(ac3_fields(true)));
        assert_eq!(taken.unwrap(), (uid(2), false), "its UID, and not FLAC");

        // the UID, the name, the language and the flags of track 2
        let expected = Element::Master(
            id::TRACKS,
            vec![
                track_entry(1, uid(1), Vec::new()),
                track_entry(2, uid(2), [described(), ac3_fields(false)].concat()),
            ],
        );
        let output = with_spliced(&tracks, &HashMap::new()).unwrap();
        assert_eq!(output, expected.bytes());
        assert_eq!(tracks.spliced_uids(), [uid(2)]);

        // when the copy meets Tracks, the kept entries alone go out
        let first = written(|o, h, d| tracks.write_tracks(o, h, d, None), &source());
        let kept = Element::Master(id::TRACKS, vec![track_entry(1, uid(1), Vec::new())]);
        assert_eq!(first.unwrap(), kept.bytes());
    }

    #[test]
    fn a_derived_entry_has_a_drawn_uid_no_name_and_its_default_flag_off() {
        let derived = SplicedTrack {
            from: 2,
            number: 1,
            uid: None,
            derived: true,
            mappings: Vec::new(),
            ..Default::default()
        };
        let set = vec![
            OutputTrack::Kept(track(1)),
            OutputTrack::Kept(track(2)),
            OutputTrack::Spliced(derived),
        ];
        let mut tracks = TrackSet::new(set, &[], first_two_bytes).unwrap();
        tracks.read_tracks(&source().data()).unwrap();
        let entry = ffmpeg_entry(ac3_fields(true));
        let (drawn, _) = tracks.take_encoded_entry(2, 1, &entry).unwrap();
        assert!(drawn != 0 && drawn != uid(1) && drawn != uid(2));
        assert_eq!(tracks.spliced_uids(), [drawn]);
        assert!(tracks.uids().contains(&drawn));

        let own = vec![
            Element::Data(id::LANGUAGE, b"ger".to_vec()),
            Element::Data(id::LANGUAGE_BCP47, b"de".to_vec()),
            Element::uint(id::FLAG_COMMENTARY, 1),
            Element::uint(id::FLAG_DEFAULT, 0),
        ];
        let Element::Master(_, mut entries) = source() else {
            unreachable!()
        };
        entries.push(track_entry(3, drawn, [own, ac3_fields(false)].concat()));
        let output = with_spliced(&tracks, &HashMap::new()).unwrap();
        assert_eq!(output, Element::Master(id::TRACKS, entries).bytes());
    }

    #[test]
    fn a_flac_entry_keeps_its_bit_depth_and_gets_its_totals() {
        let mut private = b"fLaC".to_vec();
        private.extend([0x80, 0x00, 0x00, 0x22]);
        private.extend([0; 34]);
        let flac_fields = |private: &[u8]| {
            let audio = vec![
                Element::uint(id::CHANNELS, 2),
                Element::uint(id::BIT_DEPTH, 24),
            ];
            vec![
                Element::Data(id::CODEC_ID, b"A_FLAC".to_vec()),
                Element::Master(id::AUDIO, audio),
                Element::Data(id::CODEC_PRIVATE, private.to_vec()),
            ]
        };
        let replaced = SplicedTrack {
            from: 1,
            number: 1,
            uid: Some(uid(1)),
            derived: false,
            mappings: Vec::new(),
            ..Default::default()
        };
        let mut tracks =
            TrackSet::new(vec![OutputTrack::Spliced(replaced)], &[], first_two_bytes).unwrap();
        tracks.read_tracks(&source().data()).unwrap();
        let taken = tracks.take_encoded_entry(1, 1, &ffmpeg_entry(flac_fields(&private)));
        assert_eq!(taken.unwrap(), (uid(1), true));

        // one frame of 4608 samples in 16 bytes
        let mut totals = FlacTotals::default();
        let mut frame = vec![0xFF, 0xF8, 0x59, 0x18, 0x00];
        frame.resize(16, 0);
        totals.add(&frame).unwrap();
        let mut finished = private.clone();
        finished[12..18].copy_from_slice(&[0, 0, 16, 0, 0, 16]);
        finished[22..26].copy_from_slice(&[0, 0, 0x12, 0]);

        let output = with_spliced(&tracks, &HashMap::from([(uid(1), totals)]));
        let entry = track_entry(1, uid(1), flac_fields(&finished));
        let expected = Element::Master(id::TRACKS, vec![entry]);
        assert_eq!(output.unwrap(), expected.bytes());
    }

    #[test]
    fn a_spliced_track_needs_its_source_entry_and_its_encoded_entry() {
        let spliced = |from| {
            OutputTrack::Spliced(SplicedTrack {
                from,
                number: 1,
                uid: None,
                derived: true,
                mappings: Vec::new(),
                ..Default::default()
            })
        };
        let refused = |result: Result<(), Error>, reason: &str| matches!(result, Err(Error::Format(r)) if r == reason);
        let entry = ffmpeg_entry(ac3_fields(true));

        let mut tracks = TrackSet::new(
            vec![OutputTrack::Kept(track(1)), spliced(7)],
            &[],
            first_two_bytes,
        )
        .unwrap();
        let read = tracks.read_tracks(&source().data());
        assert!(refused(read, "the source has no track 7 to encode"));

        let mut tracks = TrackSet::new(
            vec![OutputTrack::Kept(track(1)), spliced(2)],
            &[],
            first_two_bytes,
        )
        .unwrap();
        tracks.read_tracks(&source().data()).unwrap();
        let taken = tracks.take_encoded_entry(2, 2, &entry).map(|_| ());
        assert!(refused(
            taken,
            "the encode of track 2 wrote a track 2, which the output does not take"
        ));
        let output = with_spliced(&tracks, &HashMap::new()).map(|_| ());
        assert!(refused(output, "the encode of track 2 wrote no track 1"));

        assert!(TrackSet::new(vec![spliced(2), spliced(2)], &[], first_two_bytes).is_err());
    }

    #[test]
    fn a_track_loses_and_gains_mappings() {
        const DVCC: u64 = 0x6476_6343;
        const DVVC: u64 = 0x6476_7643;
        const T35: u64 = 4;
        let mapping = |id_type, value: Option<u64>| {
            let value = value.map(|v| Element::uint(id::BLOCK_ADD_ID_VALUE, v));
            let fields = value.into_iter().chain([
                Element::uint(id::BLOCK_ADD_ID_TYPE, id_type),
                Element::Data(id::BLOCK_ADD_ID_EXTRA_DATA, vec![1, 2]),
            ]);
            Element::Master(id::BLOCK_ADDITION_MAPPING, fields.collect())
        };
        let private = || Element::Data(id::CODEC_PRIVATE, vec![1, 2]);
        let input = Element::Master(
            id::TRACKS,
            vec![
                track_entry(
                    1,
                    uid(1),
                    vec![
                        Element::uint(id::MAX_BLOCK_ADDITION_ID, 4),
                        mapping(DVCC, None),
                        mapping(T35, Some(4)),
                        private(),
                    ],
                ),
                track_entry(2, uid(2), vec![mapping(DVCC, None)]),
            ],
        );

        let dolby_vision = BlockAdditionMapping {
            id_value: None,
            name: Some("Dolby Vision configuration".to_owned()),
            id_type: DVVC,
            extra_data: vec![3],
        };
        let one = KeptTrack {
            mappings: MappingEdits {
                remove: vec![DVCC, DVVC, T35],
                add: vec![dolby_vision.clone()],
                max_block_addition_id: Some(1),
            },
            ..track(1)
        };
        // track 2 keeps its mapping, and gets its MaxBlockAdditionID last
        let two = KeptTrack {
            mappings: MappingEdits {
                add: vec![dolby_vision],
                max_block_addition_id: Some(1),
                ..MappingEdits::default()
            },
            ..track(2)
        };
        let both = [one, two].map(OutputTrack::Kept).to_vec();
        let mut tracks = TrackSet::new(both, &[], first_two_bytes).unwrap();
        let output = written(|o, h, d| tracks.write_tracks(o, h, d, None), &input);

        let added = Element::Master(
            id::BLOCK_ADDITION_MAPPING,
            vec![
                Element::Data(
                    id::BLOCK_ADD_ID_NAME,
                    b"Dolby Vision configuration".to_vec(),
                ),
                Element::uint(id::BLOCK_ADD_ID_TYPE, DVVC),
                Element::Data(id::BLOCK_ADD_ID_EXTRA_DATA, vec![3]),
            ],
        );
        let max = Element::uint(id::MAX_BLOCK_ADDITION_ID, 1);
        let expected = Element::Master(
            id::TRACKS,
            vec![
                track_entry(1, uid(1), vec![max.clone(), private(), added.clone()]),
                track_entry(2, uid(2), vec![mapping(DVCC, None), max, added]),
            ],
        );
        assert_eq!(output.unwrap(), expected.bytes());

        // the BlockMores of track 1's T.35 mapping go with it
        let bytes = input.bytes();
        let data = &bytes[Header::parse(&bytes).unwrap().len()..];
        tracks.read_tracks(data).unwrap();
        assert_eq!(tracks.removed_additions(1), Some(&HashSet::from([4])));
        assert_eq!(tracks.removed_additions(2), None);
    }

    #[test]
    fn a_dropped_track_leaves_the_chapters_that_name_it() {
        let chapter_track = |numbers: &[u64]| {
            let uids = numbers
                .iter()
                .map(|n| Element::uint(id::CHAPTER_TRACK_UID, uid(*n)));
            Element::Master(id::CHAPTER_TRACK, uids.collect())
        };
        let atom = |children: Vec<Element>| Element::Checked(id::CHAPTER_ATOM, children);
        let chapters = |one: Vec<Element>, two: Vec<Element>, nested: Vec<Element>| {
            let edition = Element::Master(
                id::EDITION_ENTRY,
                vec![atom(one), atom([two, vec![atom(nested)]].concat())],
            );
            Element::Master(id::CHAPTERS, vec![edition])
        };
        let input = chapters(
            vec![chapter_track(&[2])],
            vec![chapter_track(&[2, 3])],
            vec![Element::Data(id::VOID, vec![0; 2]), chapter_track(&[2])],
        );

        // a chapter of track 2 alone keeps naming it, so it applies to no
        // kept track
        let tracks = kept(&[1, 3]);
        let output = written(|o, h, d| tracks.write_chapters(o, h, d), &input);
        let expected = chapters(
            vec![chapter_track(&[2])],
            vec![chapter_track(&[3])],
            vec![Element::Data(id::VOID, vec![0; 2]), chapter_track(&[2])],
        );
        assert_eq!(output.unwrap(), expected.bytes());

        // with every track kept, the chapters are the same bytes
        let tracks = kept(&[1, 2, 3]);
        let output = written(|o, h, d| tracks.write_chapters(o, h, d), &input);
        assert_eq!(output.unwrap(), input.bytes());
    }

    /// No rule orders a master's children, so the order is this crate's
    /// choice. It is pinned so that the bytes an edit writes do not change
    /// when the variants of `TrackFlag` are put in another order
    #[test]
    fn an_entrys_flags_are_written_in_one_order_each_as_its_own_element() {
        let set_last_first = [
            TrackFlag::TextDescriptions,
            TrackFlag::Original,
            TrackFlag::Commentary,
            TrackFlag::VisualImpaired,
            TrackFlag::HearingImpaired,
            TrackFlag::Forced,
            TrackFlag::Default,
        ];
        let edits = EntryEdits {
            flags: set_last_first
                .into_iter()
                .map(|flag| (flag, true))
                .collect(),
            ..EntryEdits::default()
        };

        let written: Vec<Id> = edits.fields().into_iter().map(|(id, _)| id).collect();
        let expected = [
            id::FLAG_DEFAULT,
            id::FLAG_FORCED,
            id::FLAG_HEARING_IMPAIRED,
            id::FLAG_VISUAL_IMPAIRED,
            id::FLAG_COMMENTARY,
            id::FLAG_ORIGINAL,
            id::FLAG_TEXT_DESCRIPTIONS,
        ];
        assert_eq!(written, expected);
    }
}
