use std::fs::File;
use std::io::{self, BufReader, Read, Write};
use std::process::ChildStdin;
use std::sync::mpsc::Receiver;

use super::picture_count::{NalScanner, PictureCount};
use super::{CHUNK, DecodedTrack};
use crate::dovi::{
    Av1Source, Failure, IvfReader, Progress, Source, StreamBuf, StreamFormat, is_irap,
};
use crate::matroska::{self, read_track_entry, write_feed_frame, write_feed_start};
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

impl From<matroska::Error> for FeedFailure {
    fn from(error: matroska::Error) -> FeedFailure {
        FeedFailure::Source(error.into())
    }
}

/// Feeds `track` to `stdin`, and counts its pictures. A Matroska track goes
/// as a Matroska stream of its own. A bare stream goes as it is, and an IVF
/// file frame by frame. `stdin` is dropped at the end, which closes a
/// child's stdin
pub(crate) fn feed(
    track: &DecodedTrack,
    stdin: impl Write,
    progress: &(dyn Fn(f32) + Sync),
) -> Result<PictureCount, FeedFailure> {
    let mut report = |share| progress(share);
    let mut count = PictureCount::default();
    match (track.format, track.codec) {
        (StreamFormat::Matroska, VideoCodec::Hevc) => {
            feed_hevc_matroska(track, stdin, &mut count, &mut report)?
        }
        (StreamFormat::Matroska, VideoCodec::Av1) => {
            feed_av1_matroska(track, stdin, &mut count, &mut report)?
        }
        (StreamFormat::Raw, _) => feed_stream(track, stdin, &mut count, &mut report)?,
        (StreamFormat::Ivf, _) => feed_ivf(track, stdin, &mut count, &mut report)?,
        // TODO: step 9 (the measure) feeds an MP4 track from remuxkit's MP4 reader
        (StreamFormat::Mp4, _) => {
            let failure = Failure::Stream("the feed reads no MP4 file".to_owned());
            return Err(FeedFailure::Source(failure));
        }
    }

    Ok(count)
}

/// Feeds the HEVC Matroska `track` one frame a cluster, after the track's
/// own entry
fn feed_hevc_matroska(
    track: &DecodedTrack,
    mut stdin: impl Write,
    count: &mut PictureCount,
    report: &mut dyn FnMut(f32),
) -> Result<(), FeedFailure> {
    let mut source = Source::open(track.input, track.track)?;
    let entry = read_track_entry(track.input, source.track_number())?;
    let mut bytes = Vec::new();
    write_feed_start(&mut bytes, source.timestamp_scale(), &entry)?;
    let mut progress = Progress::new(source.len(), report);

    while let Some(block) = source.next()? {
        for nal in &block.nals {
            count.nal(nal, track.name)?;
        }

        let keyframe = is_irap(&block.nals);
        write_feed_frame(&mut bytes, block.timestamp, block.frame, keyframe);
        stdin.write_all(&bytes).map_err(|_| FeedFailure::Write)?;
        bytes.clear();
        progress.at(source.bytes_read());
    }

    Ok(())
}

/// Feeds the AV1 Matroska `track` one frame a cluster, after the track's
/// own entry. Each block is one temporal unit. A block keeps its keyframe
/// flag, which the decoders of AV1 do not read
fn feed_av1_matroska(
    track: &DecodedTrack,
    mut stdin: impl Write,
    count: &mut PictureCount,
    report: &mut dyn FnMut(f32),
) -> Result<(), FeedFailure> {
    let mut source = Av1Source::open(track.input, track.track)?;
    let entry = read_track_entry(track.input, source.track_number())?;
    let mut bytes = Vec::new();
    write_feed_start(&mut bytes, source.timestamp_scale(), &entry)?;
    let mut progress = Progress::new(source.len(), report);

    while let Some(block) = source.next()? {
        count.temporal_unit();
        write_feed_frame(&mut bytes, block.timestamp, block.unit, block.keyframe);
        stdin.write_all(&bytes).map_err(|_| FeedFailure::Write)?;
        bytes.clear();
        progress.at(source.bytes_read());
    }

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
    use std::path::Path;

    use super::*;
    use crate::dovi::{TemporalUnitBuf, av1c, delimiter, hidden, show_existing, shown, unit};
    use crate::testing::av1::{IVF_HEADER, matroska_av1, write_ivf};

    /// Where the file header of IVF counts its frames
    const IVF_FRAME_COUNT: std::ops::Range<usize> = 24..28;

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

    #[test]
    fn an_av1_track_counts_one_picture_a_temporal_unit_in_matroska_and_in_ivf() {
        let dir = tempfile::tempdir().unwrap();
        let matroska = dir.path().join("in.mkv");
        fs::write(&matroska, matroska_av1(&av1c(0, &[]), &av1_units())).unwrap();
        let ivf = dir.path().join("in.ivf");
        write_ivf(&ivf, IVF_HEADER, &av1_units());

        for (input, format) in [
            (&matroska, StreamFormat::Matroska),
            (&ivf, StreamFormat::Ivf),
        ] {
            let (count, _) = fed(&av1_track(input, format));
            assert_eq!((count.pictures, count.leading), (4, 0), "{format:?}");
        }

        // IVF goes as the file holds it, but for the frame count
        let (_, bytes) = fed(&av1_track(&ivf, StreamFormat::Ivf));
        let mut file = fs::read(&ivf).unwrap();
        file[IVF_FRAME_COUNT].fill(0);
        assert!(bytes == file, "the fed IVF differs from the file");
    }
}
