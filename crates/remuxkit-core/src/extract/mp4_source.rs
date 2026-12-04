use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

use mp4ameta::ImgBuf;

use super::{
    Checked, DecodedFrame, Decoder, ExtractError, SourceExtraction, SourceTrack, check_track,
    finish_writers, open_writers, take_attachment_path,
};
use crate::dovi::Progress;
use crate::mp4::{
    EntryError, FileOrderReader, MatroskaEntry, MediaFacts, Move, Movie, Mp4Error, PayloadChange,
    TrackBlocks, TrackClock, UnreadText, lengthened_to_start_at_0,
};
use crate::probe::mp4_cover_images;

/// A track the extraction reads, once however many files it goes to
struct ReadTrack<'a> {
    track_id: u32,
    clock: TrackClock<'a>,
    payload: PayloadChange,
    subtitles: bool,
}

impl From<Mp4Error> for ExtractError {
    fn from(error: Mp4Error) -> ExtractError {
        match error {
            Mp4Error::Io(error) => ExtractError::Io(error),
            other => ExtractError::Source(other.to_string()),
        }
    }
}

/// `extract` of the MP4 file of `extraction`. Each track is timed by its
/// edit list, then moved by `moved_nanos`. The tracks are read in one pass,
/// in the order their bytes lie in the file. The progress is the share of
/// those bytes read. The attachments are the file's `covr` images, by their
/// place from 1.
///
/// Subtitles keep the move, and their writers leave out what it puts
/// before 0. Any other track that the move starts before 0 is moved
/// further, to start at 0. Its first frames can be those the rest decode
/// from. Of the files of such tracks, IVF alone holds times
pub(super) fn extract_mp4(
    extraction: &SourceExtraction,
    moved_nanos: i64,
    progress: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
) -> Result<Vec<String>, ExtractError> {
    // a file whose tracks the reader refuses may still hold covers
    if extraction.tracks.is_empty() {
        write_covers(extraction, &mut Vec::new())?;
        progress(1.0);
        return Ok(Vec::new());
    }

    let mut input = BufReader::new(File::open(&extraction.source)?);
    let movie = Movie::read(&mut input)?;
    let mut taken = Vec::new();
    let (checked, read) = check_tracks(extraction, &movie, &mut input, &mut taken)?;
    write_covers(extraction, &mut taken)?;

    let tracks = (read.iter())
        .map(|track| {
            let start = track.clock.start().filter(|_| !track.subtitles);
            let moved = Move {
                nanos: lengthened_to_start_at_0(moved_nanos, start),
            };
            TrackBlocks::new(track.track_id, &track.clock, moved, track.payload)
        })
        .collect();
    let reader = FileOrderReader::new(input.into_inner(), movie.file_length, tracks)?;

    write_tracks(reader, checked, progress, cancel)
}

/// Each track of `extraction`, a track of `movie`, checked for its file,
/// and the tracks to read. The paths each takes go into `taken`. Fails
/// for a track the reader refuses, or whose codec has no file format
fn check_tracks<'a>(
    extraction: &SourceExtraction,
    movie: &'a Movie,
    input: &mut BufReader<File>,
    taken: &mut Vec<(String, PathBuf)>,
) -> Result<(Vec<Checked>, Vec<ReadTrack<'a>>), ExtractError> {
    let mut checked = Vec::with_capacity(extraction.tracks.len());
    let mut read: Vec<ReadTrack> = Vec::new();
    for request in &extraction.tracks {
        let refused = |reason| ExtractError::Track {
            track: request.label.clone(),
            reason,
        };
        let track = (u32::try_from(request.number).ok())
            .and_then(|track_id| movie.track(track_id))
            .ok_or_else(|| refused("is not in the file".to_owned()))?;
        let entry = match MatroskaEntry::read(movie, track, input) {
            Ok(entry) => entry,
            Err(EntryError::Refused(refusal)) => {
                return Err(refused(format!("cannot be read: {refusal}")));
            }
            Err(EntryError::Read(error)) => return Err(error.into()),
        };

        let clock = TrackClock::of(track, movie.timescale, entry.packing)
            .map_err(|refusal| refused(format!("cannot be read: {refusal}")))?;
        let data = entry.track_entry_data(request.number);
        let source_track = SourceTrack::from_entry(&data)?;
        checked.push(check_track(
            request,
            &data,
            &source_track,
            Decoder::default(),
            taken,
        )?);
        if !read.iter().any(|track| track.track_id == entry.track_id) {
            read.push(ReadTrack {
                track_id: entry.track_id,
                clock,
                payload: entry.payload,
                subtitles: matches!(entry.media, MediaFacts::Subtitles),
            });
        }
    }

    Ok((checked, read))
}

/// Writes each cover `extraction` asks for: the bytes of its `covr` image.
/// Every cover is found before any file is made. The paths each takes go
/// into `taken`
fn write_covers(
    extraction: &SourceExtraction,
    taken: &mut Vec<(String, PathBuf)>,
) -> Result<(), ExtractError> {
    if extraction.attachments.is_empty() {
        return Ok(());
    }

    let images = cover_images(&extraction.source)?;
    let mut covers = Vec::with_capacity(extraction.attachments.len());
    for request in &extraction.attachments {
        let image = &images[cover_index(&images, request.place)?];
        take_attachment_path(taken, request)?;
        covers.push((&image.data, &request.path));
    }

    for (data, path) in covers {
        std::fs::write(path, data)?;
    }

    Ok(())
}

/// The bytes of the cover at `place`, from 1, of the MP4 file `source`.
/// Fails for one of more than `most` bytes
pub(crate) fn read_mp4_cover(
    source: &Path,
    place: u64,
    most: u64,
) -> Result<Vec<u8>, ExtractError> {
    let mut images = cover_images(source)?;
    let image = images.swap_remove(cover_index(&images, place)?);
    if image.data.len() as u64 > most {
        return Err(ExtractError::Attachment {
            place,
            reason: "is too large to read".to_owned(),
        });
    }

    Ok(image.data)
}

/// The `covr` images of the MP4 file `source` that hold bytes, in the
/// order of the file
fn cover_images(source: &Path) -> Result<Vec<ImgBuf>, ExtractError> {
    mp4_cover_images(source)
        .ok_or_else(|| ExtractError::Source("the file's covers cannot be read".to_owned()))
}

/// Where the cover at `place`, from 1, lies among `images`. Fails when the
/// file has none there
fn cover_index(images: &[ImgBuf], place: u64) -> Result<usize, ExtractError> {
    let index = place
        .checked_sub(1)
        .and_then(|index| usize::try_from(index).ok());

    (index.filter(|&index| index < images.len())).ok_or_else(|| ExtractError::Attachment {
        place,
        reason: "is not in the file".to_owned(),
    })
}

/// Writes the frames `reader` gives into the files of the `checked`
/// tracks. `cancel` is read once a frame. Returns the files' warnings, and
/// the warning of a source that ends inside a sample. A text the reader
/// does not read fails the extraction by the track's label
fn write_tracks(
    mut reader: FileOrderReader<File>,
    checked: Vec<Checked>,
    progress: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
) -> Result<Vec<String>, ExtractError> {
    let labels: Vec<(u64, String)> = (checked.iter())
        .map(|checked| (checked.track.number, checked.track.label.clone()))
        .collect();
    let mut writing = open_writers(checked)?;
    let mut warnings = Vec::new();
    let mut progress = Progress::new(reader.bytes(), progress);
    loop {
        if cancel.load(Relaxed) {
            return Err(ExtractError::Cancelled);
        }

        let frame = match reader.next() {
            Ok(Some(frame)) => frame,
            Ok(None) => break,
            // a file cut short ends its tracks where it ends
            Err(Mp4Error::SampleOutsideFile { offset, .. }) => {
                warnings.push(format!(
                    "the source ends inside a sample at byte {offset}. Its tracks end there"
                ));
                break;
            }
            Err(Mp4Error::UnreadText { track_id }) => {
                let number = u64::from(track_id);
                let label = labels.iter().find(|(of, _)| *of == number);
                return Err(ExtractError::Track {
                    track: label.map_or_else(|| number.to_string(), |(_, label)| label.clone()),
                    reason: UnreadText.to_string(),
                });
            }
            Err(error) => return Err(error.into()),
        };

        let number = u64::from(frame.track_id);
        for track in writing.iter_mut().filter(|w| w.track.number == number) {
            track.writer.frame(DecodedFrame {
                data: frame.data,
                timestamp: frame.time,
                keyframe: frame.keyframe,
                duration: frame.duration,
                ..DecodedFrame::default()
            })?;
        }

        progress.at(reader.bytes_read());
    }

    progress.at(reader.bytes());
    warnings.extend(finish_writers(writing)?);

    Ok(warnings)
}
