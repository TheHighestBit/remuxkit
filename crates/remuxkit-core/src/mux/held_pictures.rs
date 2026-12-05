use std::time::Duration;

use muxkit::{Packet, TrackEntry};

use super::MuxError;
use super::avi_pictures::AviPictures;
use super::mpeg_video_times::PicturesTimedByHeaders;
use super::remuxing::Remuxing;

/// The picture frames of a pipe that the read holds until it knows their
/// times or their lengths, by the kind of file
#[derive(Debug)]
pub(super) enum HeldPictures {
    /// A bare MPEG-1 or MPEG-2 video stream's, whose times come from their
    /// headers. A file of another kind holds none of them
    ByHeaders(PicturesTimedByHeaders),
    /// An AVI file's, whose lengths come from the places of their chunks
    ByChunks(Box<AviPictures>),
}

impl HeldPictures {
    /// The pictures of the pipe of `remuxing`'s file, `file_length` bytes
    /// long, whose tracks' entries are `entries`. Track `n` of the pipe is
    /// the stream that ffmpeg numbers `streams[n]`, and the job names it
    /// `labels[n]`. Each holder sets the entries of the tracks it holds
    pub(super) fn new(
        entries: &mut [TrackEntry],
        streams: &[u64],
        labels: &[&str],
        remuxing: &Remuxing,
        file_length: u64,
    ) -> Result<HeldPictures, MuxError> {
        let path = &remuxing.path;
        if !remuxing.avi_pictures.is_empty() {
            let avi = AviPictures::new(entries, streams, labels, &remuxing.avi_pictures, path)?;
            return Ok(HeldPictures::ByChunks(Box::new(avi)));
        }

        let bare_mpeg_video = remuxing.bare_mpeg_video;
        let by_headers =
            PicturesTimedByHeaders::new(entries, labels, bare_mpeg_video, path, file_length)?;

        Ok(HeldPictures::ByHeaders(by_headers))
    }

    pub(super) fn hold_at_most(&mut self, most_held_bytes: u64) {
        match self {
            HeldPictures::ByHeaders(pictures) => pictures.hold_at_most(most_held_bytes),
            HeldPictures::ByChunks(pictures) => pictures.hold_at_most(most_held_bytes),
        }
    }

    pub(super) fn take_warnings(&mut self, labels: &[String]) -> Vec<String> {
        match self {
            HeldPictures::ByHeaders(pictures) => pictures.take_warnings(labels),
            HeldPictures::ByChunks(_) => Vec::new(),
        }
    }

    /// Whether the read holds the frames of the pipe's track at `place`
    pub(super) fn times(&self, place: usize) -> bool {
        match self {
            HeldPictures::ByHeaders(pictures) => pictures.times(place),
            HeldPictures::ByChunks(pictures) => pictures.holds(place),
        }
    }

    /// Takes `packet`, the next packet of the pipe's track at `place`, which
    /// the job names `label`. The output has the packet at `time`, where the
    /// track keeps ffmpeg's times
    pub(super) fn take(
        &mut self,
        place: usize,
        packet: &Packet<'_>,
        time: Option<Duration>,
        label: &str,
    ) -> Result<(), MuxError> {
        match self {
            HeldPictures::ByHeaders(pictures) => pictures.take(place, packet, label),
            HeldPictures::ByChunks(pictures) => {
                pictures.take(place, packet, time.unwrap_or_default(), label)
            }
        }
    }

    pub(super) fn end(&mut self, labels: &[String]) -> Result<(), MuxError> {
        match self {
            HeldPictures::ByHeaders(pictures) => pictures.end(labels),
            HeldPictures::ByChunks(pictures) => {
                pictures.end();
                Ok(())
            }
        }
    }

    /// Whether the read holds a run of an AVI's H.264, whose frames wait for
    /// the next keyframe. The pipe's other packets wait with them
    /// (`hold_other`)
    pub(super) fn holds_a_run(&self) -> bool {
        match self {
            HeldPictures::ByHeaders(_) => false,
            HeldPictures::ByChunks(pictures) => pictures.holds_a_run(),
        }
    }

    /// Holds `packet`, the next packet of the pipe's track at `place`, which
    /// ffmpeg's stream numbers `number`, while a run is held (`holds_a_run`).
    /// The output has the packet at `at`
    pub(super) fn hold_other(
        &mut self,
        place: usize,
        number: u64,
        packet: &Packet<'_>,
        at: Duration,
    ) -> Result<(), MuxError> {
        match self {
            HeldPictures::ByHeaders(_) => Ok(()),
            HeldPictures::ByChunks(pictures) => pictures.hold_other(place, number, packet, at),
        }
    }

    /// The place of the pipe's track of the packet held beside a run that
    /// goes out next, and the packet's time
    pub(super) fn next_other(&self) -> Option<(usize, Duration)> {
        match self {
            HeldPictures::ByHeaders(_) => None,
            HeldPictures::ByChunks(pictures) => pictures.next_other(),
        }
    }

    /// The packet held beside a run that goes out next (`next_other`), with
    /// its track's number in ffmpeg's stream
    pub(super) fn take_other(&mut self) -> Option<(u64, Packet<'_>)> {
        match self {
            HeldPictures::ByHeaders(_) => None,
            HeldPictures::ByChunks(pictures) => pictures.take_other(),
        }
    }

    /// The place of the pipe's track whose frame is there to give next, and
    /// the frame's time
    pub(super) fn next_frame(&self) -> Option<(usize, Duration)> {
        match self {
            HeldPictures::ByHeaders(pictures) => pictures.next_frame(),
            HeldPictures::ByChunks(pictures) => pictures.next_frame(),
        }
    }

    pub(super) fn give_frame(&mut self, place: usize) -> Option<Packet<'_>> {
        match self {
            HeldPictures::ByHeaders(pictures) => pictures.give_frame(place),
            HeldPictures::ByChunks(pictures) => pictures.give_frame(place),
        }
    }
}
