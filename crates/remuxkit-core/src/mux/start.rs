use std::fs::File;
use std::io::BufReader;
use std::num::NonZeroU64;
use std::time::Duration;

use muxkit::ebml::children;
use muxkit::encoding::{ContentEncoding, unread_encoding};
use muxkit::{
    ChapterUids, Chapters, DocType, Head, MatroskaFile, MuxerOptions, Tags, TimestampScale,
    TrackEntry, id,
};

use super::attachments::attachments;
use super::encoder_tags::{OF_THE_ENCODER, settings_tag};
use super::feed::fed_entry;
use super::mp4;
use super::piped::PipedFile;
use super::reading::{Given, ReadBy, Reader, Reading, fed_by, reader_of};
use super::sync::{SyncedPackets, stretched_nanos};
use super::tap::Tap;
use super::written::vpx_codec;
use super::{
    How, Input, Mux, MuxError, MuxedChapters, MuxedTrack, T35_BLOCK_ADD_ID, Written, of_source,
};
use crate::extract::subtitle_blocks_counted;
use crate::probe::TrackKind;
use crate::spec::Edit;

/// The CodecID of a track of DVD subtitle pictures
const VOBSUB_CODEC_ID: &[u8] = b"S_VOBSUB";

/// The CodecID of an Opus track
const OPUS_CODEC_ID: &[u8] = b"A_OPUS";

/// A track the output keeps, as the mux of its packets needs it
pub(super) struct Kept<'a> {
    pub(super) planned: &'a MuxedTrack,
    /// The reader that gives its packets, by its place among the readers
    pub(super) reader: usize,
    /// Its lane among that reader's
    pub(super) lane: usize,
    /// What makes its packets the output's, where it is synced
    pub(super) synced: Option<SyncedPackets>,
    pub(super) written: Written,
}

/// What a job's output starts with
pub(super) struct Start<'a> {
    pub(super) head: Head,
    pub(super) tracks: Vec<Kept<'a>>,
    /// Of what was left out
    pub(super) warnings: Vec<String>,
}

/// `error` of a track's entry that the output does not take, with the
/// track named by the label the job has for it
fn of_entry(track: &MuxedTrack, error: muxkit::Error) -> MuxError {
    match error {
        muxkit::Error::Format(why) => MuxError::Failed(format!("track {}: {why}", track.label)),
        other => other.into(),
    }
}

/// What the tags, the chapters and the entries of `source` name its kept
/// tracks by, each with the TrackUID the output gives that track
fn named_tracks(job: &Mux, source: usize) -> Vec<(u64, u64)> {
    let of_source = job
        .tracks
        .iter()
        .filter(|track| job.takes_from(track, source));

    of_source
        .filter_map(|track| Some((track.named?, track.uid)))
        .collect()
}

/// What the head that `reader` read names the tracks of its file by, each
/// with the TrackUID the output gives that track. The head of ffmpeg's
/// stream names the tracks of that stream alone, by the UIDs ffmpeg gave
/// them
fn named_by(job: &Mux, reader: &Reader<'_, '_, '_>) -> Vec<(u64, u64)> {
    let Some(file) = reader.file.piped() else {
        return named_tracks(job, reader.source);
    };
    let of_source = job
        .tracks
        .iter()
        .filter(|track| job.takes_from(track, reader.source));
    // an encode's track takes the place of the track it is fed
    let in_its_file = |track: &MuxedTrack| match job.encoding(track.source) {
        Some(encoding) => encoding.fed_number,
        None => track.number,
    };

    of_source
        .filter_map(|track| Some((file.uid_in_stream(in_its_file(track))?, track.uid)))
        .collect()
}

/// The head of `job`'s output, read from `readers`: the title, the kept
/// tracks' entries under the plan's edits, the input's chapters and tags
/// without what names a dropped track, the tags of each extra's kept
/// tracks, and the attachments. `input` is the job's input. `how` says
/// which files no reader goes through by the cue points
pub(super) fn start<'a, 'w, 'p>(
    job: &'a Mux,
    readers: &mut [Reader<'w, 'p, '_>],
    input: Input<'_, 'w, 'p, '_>,
    how: &How,
) -> Result<Start<'a>, MuxError> {
    let mut warnings = Vec::new();
    let no_input = || MuxError::Failed("the job has no input".to_owned());
    // the input's title, and the scale of a Matroska input
    let (own_title, own_scale) = match &input {
        Input::Mp4(movie) => (movie.head.title.clone(), None),
        Input::Alone(file) => (file.info().title.clone(), Some(file.info().timestamp_scale)),
        Input::OfAReader => {
            let reader = readers.iter().find(|reader| reader.source == 0);
            match reader.map(|reader| &reader.file) {
                Some(Reading::Matroska(file)) => {
                    let info = file.info();
                    (info.title.clone(), Some(info.timestamp_scale))
                }
                // ffmpeg's stream counts in milliseconds, whatever the
                // file counts in
                Some(Reading::Piped(file)) => (file.info().title.clone(), None),
                Some(Reading::Mp4(_) | Reading::OneTrack(_) | Reading::Encoded(_)) | None => {
                    return Err(no_input());
                }
            }
        }
        Input::Unread => (None, None),
    };
    let mut options = MuxerOptions::new(crate::APP);
    let title = match &job.title {
        Edit::Keep => own_title,
        Edit::Set(title) => Some(title.clone()),
        Edit::Clear => None,
    };
    options.title = title.filter(|title| !title.is_empty());
    // a Matroska input's own scale, so that every time of its tracks
    // passes unchanged. An extra's times round to it. A WebM file counts
    // in milliseconds, and the times of a finer source round to them. The
    // output of any other input takes its scale by its tracks, as mkvmerge
    // gives it one
    if job.webm {
        options.doc_type = DocType::WebM;
    } else if let Some(scale) = own_scale.and_then(NonZeroU64::new) {
        options.timestamp_scale = TimestampScale::Nanos(scale);
    }
    let mut head = Head::new(options);

    // a track whose encodings the reader cannot undo stays as it is
    // stored. The plan warns of an encoding the probe names
    // (`Warning::KeptEncoded`), and of no other
    for reader in readers.iter_mut() {
        let read_by = (reader.source, reader.read_by);
        let Some(file) = reader.file.matroska_mut() else {
            continue;
        };
        let own: Vec<&MuxedTrack> = (job.tracks.iter().enumerate())
            .filter(|(place, _)| reader_of(job, *place) == read_by)
            .map(|(_, track)| track)
            .collect();
        let mut numbers: Vec<u64> = own.iter().map(|track| track.number).collect();
        // a fed track is read whether the output keeps it or not
        let fed = fed_by(job, read_by.0, read_by.1);
        numbers.extend(fed.iter().map(|(number, _)| number));
        file.read_tracks(&numbers);
        let mut as_stored = Vec::new();
        for (number, reason) in file.refused_encodings() {
            // ffmpeg is fed the frames as the reader gives them
            if let Some((_, encode)) = fed.iter().find(|(fed, _)| *fed == number) {
                let label = job.label_of_made(*encode);
                return Err(MuxError::Failed(format!(
                    "{label} is stored with a compression that remuxkit does not undo, so it cannot be \
                     encoded"
                )));
            }
            let planned = own.iter().find(|t| t.number == number);
            let Some(track) = planned else {
                continue;
            };
            as_stored.push(number);
            let mut entries = file.tracks().iter();
            let entry = entries.find(|e| e.number() == Some(number));
            let encodings = entry.and_then(|entry| entry.child(id::CONTENT_ENCODINGS));
            let encodings = encodings.and_then(|data| ContentEncoding::read_all(data).ok());
            let named = encodings.unwrap_or_default();
            let named = named
                .iter()
                .any(|e| unread_encoding(e.kind, e.algorithm).is_some());
            if !named {
                warnings.push(format!(
                    "track {} {reason}. The output holds it as it is stored",
                    track.label
                ));
            }
        }
        file.keep_encodings(&as_stored);

        // a reader of tracks by themselves goes straight to their blocks
        // where the file's cue points list each one
        if read_by.1 != ReadBy::TheFile && !how.walked.contains(&read_by.0) {
            let counted = own.iter().map(|track| {
                let mut entries = file.tracks().iter();
                let entry = entries.find(|entry| entry.number() == Some(track.number))?;
                Some((track.number, subtitle_blocks_counted(file, entry)?))
            });
            let counted: Option<Vec<(u64, u64)>> = counted.collect();
            if let Some(counted) = counted.filter(|counted| !counted.is_empty()) {
                let by_cues = file.read_by_cues(&counted);
                reader.by_cues = by_cues.map_err(|error| of_source(job, read_by.0, error))?;
            }
        }
    }

    let mut tracks = Vec::with_capacity(job.tracks.len());
    for (track_place, track) in job.tracks.iter().enumerate() {
        let of_track =
            |reader: &Reader| (reader.source, reader.read_by) == reader_of(job, track_place);
        let gone = || MuxError::Failed(format!("the source no longer has track {}", track.label));
        let place = readers.iter().position(of_track).ok_or_else(gone)?;
        let lane = readers[place].lanes.lane_of(track.sync);
        // the entry of a bake's track is known, and the head holds it. A
        // picture is not stretched (`TrackSync::can_stretch`)
        let ahead = match &readers[place].file {
            Reading::Encoded(read) => read.entry_ahead_of_the_head(track_place).cloned(),
            _ => None,
        };
        if let Some(entry) = ahead {
            let number = head.add_track(entry.clone());
            let number = number.map_err(|error| of_entry(track, error))?;
            if head.track_uid(number) != Some(track.uid) {
                return Err(MuxError::Failed(format!(
                    "track {} does not have the TrackUID it had when the job was planned",
                    track.label
                )));
            }

            let ivf_rate = job.baking(track.source).and_then(|baking| baking.ivf_rate);
            let tap = match &track.tap {
                Some(path) => Some(Tap::open_encoded(path, &track.label, &entry, ivf_rate)?),
                None => None,
            };
            if let Reading::Encoded(read) = &mut readers[place].file {
                read.number_track(track_place, number.get());
            }

            tracks.push(Kept {
                planned: track,
                reader: place,
                lane,
                synced: track.sync.map(SyncedPackets::new),
                written: Written {
                    number,
                    label: track.label.clone(),
                    unmapped_t35: false,
                    vpx: vpx_codec(&entry),
                    entry,
                    given: Given::default(),
                    tap,
                },
            });
            continue;
        }

        // the entry of an encode's track comes with ffmpeg's, into the room
        // the head keeps for it
        let fed = match &readers[place].file {
            Reading::Encoded(read) => {
                let number = job
                    .encoding(track.source)
                    .map(|encoding| encoding.fed_number);
                let fed_file = |fed: usize| &readers[fed].file;
                let fed_file = read.fed_reader.map(fed_file);
                let entry =
                    (number.zip(fed_file)).and_then(|(number, file)| fed_entry(file, number));
                Some(entry.map(|(entry, _)| entry).ok_or_else(gone)?)
            }
            _ => None,
        };
        if let (Reading::Encoded(read), Some(fed)) = (&mut readers[place].file, fed) {
            let picture = job.encoding(track.source).map(|encoding| encoding.run.kind);
            let picture = picture == Some(TrackKind::Video);
            let rooms = read.rooms(picture, &fed)?;
            let room = rooms
                .iter()
                .find(|(at, _)| *at == track_place)
                .map(|(_, room)| *room);
            let room = room.unwrap_or_default();
            let number = head.reserve_track(room, Some(track.uid), picture);
            let number = number.map_err(|error| of_entry(track, error))?;
            if head.track_uid(number) != Some(track.uid) {
                return Err(MuxError::Failed(format!(
                    "track {} does not have the TrackUID it had when the job was planned",
                    track.label
                )));
            }
            read.number_track(track_place, number.get());
            tracks.push(Kept {
                planned: track,
                reader: place,
                lane,
                synced: track.sync.map(SyncedPackets::new),
                written: Written {
                    number,
                    label: track.label.clone(),
                    unmapped_t35: false,
                    vpx: None,
                    entry: TrackEntry::from_source(&[])?,
                    given: Given::default(),
                    tap: None,
                },
            });
            continue;
        }
        let reader = &readers[place];
        // a WebM file's entries do not say what the BlockMores of
        // BlockAddID 4 hold, and a reader of one does not ask
        let from_webm = reader.file.matroska().map(MatroskaFile::doc_type) == Some(DocType::WebM);
        let mut entry = match &reader.file {
            Reading::Matroska(file) => {
                let mut entries = file.tracks().iter();
                let entry = entries.find(|entry| entry.number() == Some(track.number));
                entry.cloned().ok_or_else(gone)?
            }
            Reading::Mp4(of_track) => of_track.entry().clone(),
            Reading::Piped(file) => file.entry(track.number).cloned().ok_or_else(gone)?,
            Reading::OneTrack(file) => file.entry().clone(),
            Reading::Encoded(_) => return Err(gone()),
        };
        // a converted track's packets hold the frames of its pass, under
        // the entry the conversion makes
        if let Some(conversion) = &track.conversion {
            let reader = &mut readers[place];
            let ahead = reader.file.frames_left_out_at_its_start();
            let converted = reader.stage.add_track(track, conversion, &entry, ahead);
            entry = converted.map_err(|error| of_source(job, track.source, error))?;
        }
        // the file of the track's packets holds them under the entry its
        // reader gives
        let tap = match &track.tap {
            Some(path) => {
                let ivf_rate = readers[place].file.ivf_rate();
                Some(Tap::open(path, &track.label, &entry, ivf_rate)?)
            }
            None => None,
        };

        for (flag, set) in &track.entry.flags {
            entry.set_flag(*flag, *set);
        }
        match &track.entry.name {
            Edit::Set(name) => entry.set_name(Some(name)),
            Edit::Clear => entry.set_name(None),
            Edit::Keep => {}
        }
        if let Some(language) = &track.entry.language {
            entry.set_language(language);
        }
        // a TrackOperation names tracks by their UIDs. One that names a
        // track the output has under another UID goes, as one that names
        // a dropped track does
        let under_their_own: Vec<u64> = (named_tracks(job, track.source).iter())
            .filter(|(named, given)| named == given)
            .map(|(named, _)| *named)
            .collect();
        entry.retain_operation_tracks(&under_their_own)?;
        // a stretch lengthens each frame, and so what a frame lasts where
        // its block does not say
        if let Some(sync) = track.sync.filter(|sync| sync.stretch.is_some())
            && let Some(default) = entry.default_duration()
        {
            let nanos = i128::try_from(default.as_nanos()).unwrap_or(i128::MAX);
            let stretched = u64::try_from(stretched_nanos(sync, nanos)).ok();
            entry.set_default_duration(stretched.map(Duration::from_nanos));
        }
        if track.drawn() {
            entry.set_uid(track.uid);
        }

        let number = head.add_track(entry.clone());
        let number = number.map_err(|error| of_entry(track, error))?;
        // verify expects the plan's UID of each track
        if head.track_uid(number) != Some(track.uid) {
            return Err(MuxError::Failed(format!(
                "track {} does not have the TrackUID it had when the job was planned",
                track.label
            )));
        }
        let unmapped_t35 = from_webm && !job.webm && !entry.maps_block_add_id(T35_BLOCK_ADD_ID);
        let codec_id = entry.child(id::CODEC_ID).unwrap_or_default();
        let codec_id = codec_id.strip_suffix(b"\0").unwrap_or(codec_id);
        let synced = track.sync.map(|sync| match codec_id {
            VOBSUB_CODEC_ID => SyncedPackets::of_vobsub(sync),
            OPUS_CODEC_ID => SyncedPackets::of_opus(sync),
            _ => SyncedPackets::new(sync),
        });
        tracks.push(Kept {
            planned: track,
            reader: place,
            lane,
            synced,
            written: Written {
                number,
                label: track.label.clone(),
                unmapped_t35,
                vpx: vpx_codec(&entry),
                entry,
                given: Given::default(),
                tap,
            },
        });
    }

    // an extra gives its tracks, and what else it holds stays behind. The
    // tags of its kept tracks come with them
    let mut tags_of_extras = Vec::new();
    for source in 1..job.sources.len() {
        let reader = readers.iter().find(|reader| reader.source == source);
        let file = reader.and_then(|reader| reader.file.matroska());
        if let Some(tags) = file.and_then(MatroskaFile::tags) {
            tags_of_extras.push((source, named_tracks(job, source), tags.clone()));
        }
    }
    // each read of a file by ffmpeg has the tags of its own tracks. The
    // first read of the input gives the input's tags, further down
    for (place, reader) in readers.iter().enumerate() {
        let first_of_input = reader.source == 0 && readers[..place].iter().all(|r| r.source != 0);
        let tags = reader.file.piped().and_then(PipedFile::tags);
        if let Some(tags) = tags.filter(|_| !first_of_input) {
            tags_of_extras.push((reader.source, named_by(job, reader), tags.clone()));
        }
    }

    // the chapters and the tags of an input that ffmpeg reads, which the
    // first read of it has ahead of its packets
    let of_input = readers.iter().find(|reader| reader.source == 0);
    let named_in_input = of_input.map(|reader| named_by(job, reader));
    let piped = of_input.and_then(|reader| reader.file.piped());
    let of_pipe = piped.map(|file| (file.chapters().cloned(), file.tags().cloned()));
    let (chapters_of_pipe, tags_of_pipe) = of_pipe.unwrap_or_default();
    let (mut input, movie) = match input {
        Input::Alone(file) => (Some(file), None),
        Input::Mp4(movie) => (None, Some(movie)),
        Input::OfAReader if piped.is_some() => (None, None),
        Input::OfAReader => {
            let reader = readers.iter_mut().find(|reader| reader.source == 0);
            let file = reader.and_then(|reader| reader.file.matroska_mut());
            (Some(file.ok_or_else(no_input)?), None)
        }
        Input::Unread => (None, None),
    };
    let kept_files = attachments(job, input.as_deref_mut(), &mut head, &mut warnings)?;
    if movie.is_some() {
        mp4::add_covers(&mut head, job.input(), &job.kept_attachments)?;
    }

    // what names a track names it by the UID it has in its file. A track
    // whose UID the output changes is named by the new one
    let named = named_in_input.unwrap_or_else(|| named_tracks(job, 0));
    let kept_uids: Vec<u64> = named.iter().map(|(named, _)| *named).collect();
    let changed = |named: &[(u64, u64)]| -> Vec<(u64, u64)> {
        let changed = named.iter().filter(|(named, given)| named != given);
        changed.copied().collect()
    };
    // the tracks whose frames an encode or a bake wrote, by the UIDs the
    // output gives them
    let encoded = job
        .tracks
        .iter()
        .filter(|track| job.made_of(track.source).is_some());
    let encoded: Vec<u64> = encoded.map(|track| track.uid).collect();
    // chapters that do not read whole are left out, and so is each tag
    // that does not, as the reader leaves out what it cannot read beside
    // the clusters
    let reads_chapters = matches!(job.chapters, MuxedChapters::Keep | MuxedChapters::List(_));
    let of_movie = match movie.filter(|_| reads_chapters) {
        Some(movie) => {
            let mut file = BufReader::new(File::open(job.input())?);
            mp4::chapters_of(&movie.chapters(&mut file)?)?
        }
        None => None,
    };
    let of_file = input.as_deref().and_then(MatroskaFile::chapters);
    let of_file = of_file.or(chapters_of_pipe.as_ref());
    let of_input = of_file.filter(|_| reads_chapters).cloned().or(of_movie);
    // the editions and the chapters whose tags stay. `None` leaves every
    // tag of the input's chapters as it is
    let mut tagged = None;
    let chapters = match &job.chapters {
        MuxedChapters::Keep => of_input,
        MuxedChapters::Drop => {
            tagged = Some(ChapterUids::default());
            None
        }
        MuxedChapters::List(rows) => match Chapters::of_rows(of_input.as_ref(), rows) {
            Ok(list) => {
                tagged = Some(ChapterUids::default());
                Some(list)
            }
            Err(error) => {
                warnings.push(format!(
                    "the list of chapters cannot be written, and the input's are kept: {error}"
                ));
                of_input
            }
        },
        MuxedChapters::Element(chapters) => {
            tagged = Some(ChapterUids::default());
            Some(chapters.clone())
        }
    };
    if let Some(mut chapters) = chapters {
        let mut edit = || {
            chapters.retain_tracks(&kept_uids)?;
            for (from, to) in changed(&named) {
                chapters.retarget_track(from, to)?;
            }
            match job.webm {
                true => chapters.retain_webm_elements(),
                false => Ok(()),
            }
        };
        match edit() {
            Ok(()) if chapters.is_empty() => {}
            Ok(()) => {
                if let Some(tagged) = &mut tagged {
                    *tagged = chapters.uids();
                }

                head.set_chapters(chapters);
            }
            Err(error) => warnings.push(format!(
                "the source's chapters do not read, and are left out: {error}"
            )),
        }
    }
    let of_movie = match movie {
        Some(movie) => mp4::tags_of(&movie.head)?,
        None => None,
    };
    let of_file = input.as_deref().and_then(MatroskaFile::tags);
    let tags = of_file.or(tags_of_pipe.as_ref()).or(of_movie.as_ref());
    let tags = tags.map(Tags::data).unwrap_or_default();
    for tag in children(tags).unwrap_or_default() {
        let edited = Tags::from_source(tag.bytes).and_then(|mut tag| {
            tag.retain_tracks(&kept_uids)?;
            if let Some(tagged) = &tagged {
                tag.retain_chapters(tagged)?;
            }
            tag.retain_attachments(&kept_files)?;
            for (from, to) in changed(&named) {
                tag.retarget_track(from, to)?;
            }
            tag.remove_simple_tags_of_tracks(&OF_THE_ENCODER, &encoded)?;
            if job.webm {
                tag.retain_webm_elements()?;
            }
            Ok(tag)
        });
        match edited {
            Ok(tag) if tag.is_empty() => {}
            Ok(tag) => head.add_tags(&tag),
            Err(error) => warnings.push(format!(
                "a tag of the source does not read, and is left out: {error}"
            )),
        }
    }

    for (source, named, tags) in tags_of_extras {
        let uids: Vec<u64> = named.iter().map(|(named, _)| *named).collect();
        for tag in children(tags.data()).unwrap_or_default() {
            let of_tracks = Tags::from_source(tag.bytes).and_then(|tag| {
                let mut of_tracks = tag.of_tracks(&uids)?;
                for (from, to) in changed(&named) {
                    of_tracks.retarget_track(from, to)?;
                }
                of_tracks.remove_simple_tags_of_tracks(&OF_THE_ENCODER, &encoded)?;
                if job.webm {
                    of_tracks.retain_webm_elements()?;
                }
                Ok(of_tracks)
            });
            match of_tracks {
                Ok(tag) if tag.is_empty() => {}
                Ok(tag) => head.add_tags(&tag),
                Err(error) => {
                    let file = job.sources[source].path().file_name().unwrap_or_default();
                    warnings.push(format!(
                        "a tag of {} does not read, and is left out: {error}",
                        file.to_string_lossy()
                    ));
                }
            }
        }
    }

    for track in &job.tracks {
        if let Some(settings) = job.settings_tag(track) {
            head.add_tags(&settings_tag(track.uid, settings)?);
        }
    }

    Ok(Start {
        head,
        tracks,
        warnings,
    })
}
