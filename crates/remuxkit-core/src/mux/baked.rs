use std::fs::File;
use std::io;
use std::time::Duration;

use muxkit::{MatroskaFile, TrackEntry};

use super::feed::{fed_entry, kept_as_read};
use super::hevc_stream::open_bare_hevc;
use super::ivf_source::IvfTrack;
use super::mp4;
use super::one_track::OneTrackFile;
use super::reading::{Reader, Reading};
use super::{BakedStream, Baking, Mux, MuxError, Source, of_source};
use crate::mp4::Movie;
use crate::watched::{Watch, Watched};

/// `error` of the read of the stream that the bake of `label` wrote. The
/// message names the track the bake read, and not the stream's file
pub(super) fn of_baked_stream(label: &str, error: MuxError) -> MuxError {
    match error {
        MuxError::Cancelled => MuxError::Cancelled,
        MuxError::Io(error) if error.kind() == io::ErrorKind::NotFound => {
            MuxError::Failed(format!("the stream the bake of {label} wrote is not there"))
        }
        error => MuxError::Failed(format!(
            "the stream the bake of {label} wrote does not read: {error}"
        )),
    }
}

/// The reader of `file`, the stream of `baking`, of `file_length` bytes.
/// `watch` hears its reads. A bare HEVC stream's reader holds at most
/// `most_held_bytes` of frames ahead of the one it gives
pub(super) fn open_baked_stream<'w>(
    file: File,
    file_length: u64,
    baking: &Baking,
    watch: &'w Watch<'_>,
    most_held_bytes: u64,
) -> Result<Box<dyn OneTrackFile + 'w>, MuxError> {
    let opened: Result<Box<dyn OneTrackFile + 'w>, MuxError> = match &baking.stream {
        BakedStream::Hevc(stream) => {
            open_bare_hevc(file, file_length, watch, most_held_bytes, stream)
                .map(|track| Box::new(track) as Box<dyn OneTrackFile + 'w>)
        }
        BakedStream::Av1(ivf) => IvfTrack::open(file, file_length, ivf, watch)
            .map(|track| Box::new(track) as Box<dyn OneTrackFile + 'w>),
    };

    opened.map_err(|error| of_baked_stream(&baking.label, error))
}

/// Begins each bake's read among `readers` (`EncodedRead::begin_bake`)
/// with the entry of the track the bake read. `movies` are the `moov` of
/// the job's MP4 sources, by their places. A Matroska file no reader reads
/// is opened under `watch` for that entry, and for the move of its times
pub(super) fn begin_bakes(
    job: &Mux,
    readers: &mut [Reader<'_, '_, '_>],
    movies: &[Option<Movie>],
    watch: &Watch<'_>,
) -> Result<(), MuxError> {
    for at in 0..readers.len() {
        let Some(baking) = job.baking(readers[at].source) else {
            continue;
        };
        let Reading::Encoded(read) = &readers[at].file else {
            continue;
        };
        let fed_reader = read.fed_reader;
        let (fed, moved) = source_of_bake(job, baking, readers, fed_reader, movies, watch)?;
        if let Reading::Encoded(read) = &mut readers[at].file {
            read.begin_bake(baking, fed)?;
            if let Some(moved) = moved {
                read.move_stream(moved);
            }
        }
    }

    Ok(())
}

/// The entry of the track that `baking` read, and the move of the times of
/// its file where no reader among `readers` reads that file. The reader at
/// `fed_reader` reads the track for the carry. A Matroska file is opened
/// under `watch` where no reader reads it, and looked at for a block before
/// 0. An MP4 file's track is read of its `moov` among `movies`
fn source_of_bake(
    job: &Mux,
    baking: &Baking,
    readers: &[Reader<'_, '_, '_>],
    fed_reader: Option<usize>,
    movies: &[Option<Movie>],
    watch: &Watch<'_>,
) -> Result<(TrackEntry, Option<Duration>), MuxError> {
    let (source, number) = (baking.fed_source, baking.fed_number);
    let gone = || MuxError::Failed(format!("the source no longer has {}", baking.label));
    if let Some(fed) = fed_reader {
        let (entry, _) = fed_entry(&readers[fed].file, number).ok_or_else(gone)?;
        return Ok((entry, None));
    }

    let numbered = |entries: &[TrackEntry]| {
        let entry = entries.iter().find(|entry| entry.number() == Some(number));
        entry.cloned().ok_or_else(gone)
    };
    let of_its_file = (readers.iter())
        .filter(|reader| reader.source == source)
        .find_map(|reader| reader.file.matroska());
    if let Some(file) = of_its_file {
        return Ok((numbered(file.tracks())?, None));
    }

    match job.sources.get(source) {
        Some(Source::Matroska(path)) => {
            let opened = File::open(path).map_err(MuxError::from);
            let opened = opened.and_then(|file| Ok(MatroskaFile::open(Watched::new(file, watch))?));
            let mut file = opened.map_err(|error| of_source(job, source, error))?;
            let moved = file
                .moved_by()
                .map_err(|error| of_source(job, source, error))?;

            Ok((numbered(file.tracks())?, Some(moved)))
        }
        Some(Source::Mp4(path)) => {
            let movie = movies
                .get(source)
                .and_then(Option::as_ref)
                .ok_or_else(gone)?;
            let entry = mp4::entry_of(movie, path, number, &baking.label);

            Ok((entry.map_err(|error| of_source(job, source, error))?, None))
        }
        _ => Err(MuxError::Failed(format!(
            "{} is baked from a file that the mux does not read",
            baking.label
        ))),
    }
}

/// Starts each bake's read among `readers`, once each reader has looked for
/// a block before 0. A baked frame lies where the reader of the file the
/// bake read puts that track's frame. So the stream's times take the move
/// that a Matroska file's reader gives the file. An MP4 file's move is in
/// the bake's times. The reader of the track the bake read feeds the carry
pub(super) fn start_bakes(job: &Mux, readers: &mut [Reader<'_, '_, '_>]) -> Result<(), MuxError> {
    for at in 0..readers.len() {
        let Some(baking) = job.baking(readers[at].source) else {
            continue;
        };
        let source = baking.fed_source;
        // TODO: a frame of the baked track before 0 lies where the plain remux puts it
        let of_its_file = (readers.iter_mut())
            .filter(|reader| reader.source == source)
            .find_map(|reader| reader.file.matroska_mut());
        let moved = of_its_file.map(MatroskaFile::moved_by).transpose();
        let moved = moved.map_err(|error| of_source(job, source, error))?;
        let Reading::Encoded(read) = &mut readers[at].file else {
            continue;
        };
        if let Some(moved) = moved {
            read.move_stream(moved);
        }

        let (Some(fed), Some(state)) = (read.fed_reader, read.carried_state()) else {
            continue;
        };
        let read_by = (readers[fed].source, readers[fed].read_by);
        let kept = kept_as_read(job, read_by, baking.fed_number);
        let label = baking.label.clone();
        readers[fed]
            .feeds
            .add(baking.fed_number, kept, label, state);
    }

    Ok(())
}
