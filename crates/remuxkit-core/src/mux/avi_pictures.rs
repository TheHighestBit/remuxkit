use std::collections::VecDeque;
use std::path::Path;
use std::time::Duration;

use muxkit::{Packet, PacketBuf, TrackEntry, id};

use super::MuxError;
use super::avi_h264::AviH264;
use super::avi_header::{AviStream, avi_streams};
use super::mpeg4_vop::VopTimes;
use super::remuxing::Remuxing;

/// The CodecID of a track of Video for Windows (the Matroska codec
/// specifications, `V_MS/VFW/FOURCC`)
const VIDEO_FOR_WINDOWS: &[u8] = b"V_MS/VFW/FOURCC";

/// The bytes of a BITMAPINFOHEADER, which biSize states. mkvmerge states
/// 40 in the CodecPrivate it makes of a stream format whose biSize counts
/// the codec's header behind it too [measured, mkvmerge v100]
pub(super) const BITMAPINFOHEADER_BYTES: u32 = 40;

/// The nanoseconds of a second
const NANOS_PER_SECOND: u128 = 1_000_000_000;

/// The most buffers of packets given that the read keeps for the packets
/// it holds next
const MOST_SPARE_BUFFERS: usize = 256;

/// How the read takes a picture track of an AVI file
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AviPicture {
    /// A track of Video for Windows, as mkvmerge writes MPEG-4 part 2: the
    /// entry made of the file's own stream format, and each frame at the
    /// place of its chunk. A frame is a keyframe where its first VOP is an
    /// I-VOP that is coded (`VopTimes`)
    VideoForWindows,
    /// DivX 3 as a track of Video for Windows, as mkvmerge writes it. A
    /// frame is a keyframe where its picture is an I picture
    /// (`is_a_divx3_i_picture`), whatever the file's index flags. mkvmerge
    /// flags the frames the index flags
    DivX3,
    /// H.264, each frame at a time of its run's chunks by the order the
    /// frames are shown in (`AviH264`)
    H264,
}

/// A frame of a track, held until the read knows its time and how long it
/// lasts
#[derive(Debug)]
pub(super) struct HeldFrame {
    pub(super) bytes: Vec<u8>,
    pub(super) time: Duration,
    pub(super) keyframe: bool,
    /// Whether no other frame refers to it
    pub(super) discardable: bool,
    /// How long the frame lasts, where that is not one frame
    pub(super) lasts: Option<Duration>,
}

/// How the read takes the frames of one picture track of an AVI file
#[derive(Debug)]
struct AviTrack {
    /// The track's name in the job's messages
    label: String,
    /// dwScale and dwRate of the stream's header. A frame lasts dwScale ÷
    /// dwRate seconds
    scale: u32,
    rate: u32,
    /// The read of H.264. `None` for a track of Video for Windows
    h264: Option<AviH264>,
    /// The times of the VOPs of a track of MPEG-4 part 2, which tell its
    /// keyframes. `None` for H.264 and DivX 3
    vops: Option<VopTimes>,
    /// The frame of Video for Windows read last, whose length waits for the
    /// next frame
    last: Option<HeldFrame>,
    /// The frames whose times and lengths are known, in the order they are
    /// given
    ready: VecDeque<HeldFrame>,
    /// The frame given last. The output takes its bytes before the next
    /// call that changes the track
    given: Option<HeldFrame>,
}

/// A packet of another track of the pipe, held while a run of H.264 is held
#[derive(Debug)]
struct HeldPacket {
    /// The place of its track among the pipe's tracks
    place: usize,
    /// Its track's number in ffmpeg's stream
    number: u64,
    /// The time the output has it at
    at: Duration,
    packet: PacketBuf,
}

/// The picture tracks of a pipe of an AVI file, by the track's place in the
/// pipe. ffmpeg gives each frame of such a track at the place of its chunk,
/// and gives no frame of an empty chunk. mkvmerge gives the frame ahead of
/// empty chunks the length of each slot up to the next frame
/// (`src/input/r_avi.cpp`).
///
/// While a run of H.264 is held, the read holds the packets of the pipe's
/// other tracks too. They go out among the frames by their times, as the
/// source has them
#[derive(Debug)]
pub(super) struct AviPictures {
    tracks: Vec<Option<AviTrack>>,
    /// The packets of the other tracks held, in the stream's order
    others: VecDeque<HeldPacket>,
    /// The bytes of the packets of `others`
    others_bytes: u64,
    /// Buffers of packets given, for the packets held next
    spare: Vec<PacketBuf>,
    /// The packet of another track given last. The output takes its bytes
    /// before the next call that changes the read
    other_given: Option<PacketBuf>,
    /// The most bytes that the runs of H.264 and the packets beside them
    /// hold. The read fails past it
    most_held: u64,
}

/// The frames of `packet`, one after another, each copied whole
fn frames_joined(packet: &Packet<'_>) -> Vec<u8> {
    let mut joined = Vec::with_capacity(packet.frames.iter().map(<[u8]>::len).sum());
    for frame in packet.frames.iter() {
        joined.extend_from_slice(frame);
    }

    joined
}

/// Whether `frame`, a frame of DivX 3, holds an I picture. The first two
/// bits of the frame are its picture's type, 0 for an I picture and 1 for
/// a P picture (`libavcodec/msmpeg4dec.c`)
fn is_a_divx3_i_picture(frame: &[u8]) -> bool {
    frame.first().is_some_and(|first| first >> 6 == 0)
}

/// `slots` frames of dwScale ÷ dwRate seconds, to the nearest nanosecond,
/// as mkvmerge rounds them. `rate` is not 0
pub(super) fn nanos_of_slots(slots: u64, scale: u32, rate: u32) -> Duration {
    let scaled = u128::from(slots) * NANOS_PER_SECOND * u128::from(scale);
    let rate = u128::from(rate);
    let nanos = (2 * scaled + rate) / (2 * rate);

    Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX))
}

/// How long a frame at `time` lasts, where the next frame lies at `next`,
/// in slots of dwScale ÷ dwRate seconds. `None` where that is one slot,
/// which the DefaultDuration states. The frames lie a whole number of slots
/// apart
pub(super) fn lasts_between(
    time: Duration,
    next: Duration,
    scale: u32,
    rate: u32,
) -> Option<Duration> {
    let slot = nanos_of_slots(1, scale, rate).as_nanos();
    let gap = next.saturating_sub(time).as_nanos();
    let slots = (2 * gap + slot) / (2 * slot);

    (slots > 1).then(|| nanos_of_slots(slots as u64, scale, rate))
}

/// `entry`, the entry ffmpeg writes of an AVI's picture, as mkvmerge writes
/// a track of Video for Windows of `stream`: its CodecID, its stream format
/// with biSize 40 as its CodecPrivate, and one frame of the stream's rate
/// as its DefaultDuration. Fails where the stream's format is shorter than
/// a BITMAPINFOHEADER
fn as_video_for_windows(entry: &mut TrackEntry, stream: &AviStream) -> Result<(), String> {
    if stream.format.len() < BITMAPINFOHEADER_BYTES as usize {
        return Err(format!(
            "the AVI's header states a format of {} bytes for it, less than a \
             BITMAPINFOHEADER",
            stream.format.len()
        ));
    }

    let mut format = stream.format.clone();
    format[..4].copy_from_slice(&BITMAPINFOHEADER_BYTES.to_le_bytes());
    entry.set_child(id::CODEC_ID, Some(VIDEO_FOR_WINDOWS));
    entry.set_codec_private(Some(&format));
    entry.set_default_duration(Some(nanos_of_slots(1, stream.scale, stream.rate)));

    Ok(())
}

impl AviTrack {
    /// The read of `entry`'s track, `picture` of `stream`, which the job's
    /// messages name `label`. Sets the entry as mkvmerge writes the track.
    /// Fails where the stream is no picture, states no rate, or the entry
    /// does not take the picture's form
    fn new(
        entry: &mut TrackEntry,
        picture: AviPicture,
        stream: &AviStream,
        label: &str,
    ) -> Result<Self, String> {
        if &stream.kind != b"vids" {
            return Err("the AVI's header states no picture for it".to_owned());
        }
        if stream.rate == 0 || stream.scale == 0 {
            return Err("the AVI's header states no frame rate for it".to_owned());
        }

        let (h264, vops) = match picture {
            AviPicture::VideoForWindows => {
                as_video_for_windows(entry, stream)?;
                let codec_header = stream.format.get(BITMAPINFOHEADER_BYTES as usize..);
                (None, Some(VopTimes::new(codec_header.unwrap_or_default())))
            }
            AviPicture::DivX3 => {
                as_video_for_windows(entry, stream)?;
                (None, None)
            }
            AviPicture::H264 => (Some(AviH264::new(entry, stream.scale, stream.rate)?), None),
        };

        Ok(AviTrack {
            label: label.to_owned(),
            scale: stream.scale,
            rate: stream.rate,
            h264,
            vops,
            last: None,
            ready: VecDeque::new(),
            given: None,
        })
    }

    /// Takes `packet`, the track's next packet, which the output has at
    /// `time`. A packet of no bytes is an empty chunk, and is left out. The
    /// track is `label` in the job's messages
    fn take(&mut self, packet: &Packet<'_>, time: Duration, label: &str) -> Result<(), String> {
        let joined;
        let bytes = match packet.frames.only() {
            Some(frame) => frame,
            None => {
                joined = frames_joined(packet);
                &joined[..]
            }
        };
        if bytes.is_empty() {
            return Ok(());
        }
        if let Some(h264) = &mut self.h264 {
            return h264.take(bytes, time, &mut self.ready, label);
        }

        if let Some(mut last) = self.last.take() {
            last.lasts = lasts_between(last.time, time, self.scale, self.rate);
            self.ready.push_back(last);
        }
        let keyframe = match &mut self.vops {
            Some(vops) => vops.is_keyframe(bytes),
            None => is_a_divx3_i_picture(bytes),
        };
        self.last = Some(HeldFrame {
            bytes: bytes.to_vec(),
            time,
            keyframe,
            discardable: false,
            lasts: None,
        });

        Ok(())
    }

    /// The earliest time of the frames held whose times or lengths are not
    /// known yet
    fn held_from(&self) -> Option<Duration> {
        let run = self.h264.as_ref().and_then(AviH264::run_start);

        run.into_iter()
            .chain(self.last.as_ref().map(|last| last.time))
            .min()
    }

    /// Gives the frames held at the stream's end. The last one lasts one
    /// frame
    fn end(&mut self) {
        if let Some(h264) = &mut self.h264 {
            h264.end(&mut self.ready);
        }
        if let Some(last) = self.last.take() {
            self.ready.push_back(last);
        }
    }

    fn give(&mut self) -> Option<Packet<'_>> {
        let given = self.given.insert(self.ready.pop_front()?);
        let mut packet = Packet::new(given.time, &given.bytes);
        packet.keyframe = given.keyframe;
        packet.discardable = given.discardable;
        packet.duration = given.lasts;

        Some(packet)
    }
}

impl Remuxing {
    /// Whether ffmpeg's stream copy of the stream at index `stream` keeps
    /// the frames ahead of its first keyframe. An AVI's MPEG-4 part 2 and
    /// DivX 3 keep them at the places of their chunks, as mkvmerge does
    /// [measured, mkvmerge v100]. Their key flags are the read's. An AVI's
    /// H.264 starts at its first keyframe, as mkvmerge's does
    pub(super) fn keeps_frames_ahead_of_a_keyframe(&self, stream: u64) -> bool {
        let mut pictures = [AviPicture::VideoForWindows, AviPicture::DivX3].into_iter();

        pictures.any(|picture| self.avi_pictures.contains(&(stream, picture)))
    }
}

impl AviPictures {
    /// The tracks of a pipe of the file at `path`, whose entries are
    /// `entries`. Track `n` of the pipe is the stream that ffmpeg numbers
    /// `streams[n]`. ffmpeg numbers the file's stream lists but those of
    /// padding (`avi_streams`). Each stream of `pictures` takes the entry
    /// and the times its kind of picture says. The file's header is read
    /// only for such a stream. `labels` names the tracks as the job's
    /// messages name them
    pub(super) fn new(
        entries: &mut [TrackEntry],
        streams: &[u64],
        labels: &[&str],
        pictures: &[(u64, AviPicture)],
        path: &Path,
    ) -> Result<AviPictures, MuxError> {
        let of_stream = |stream: u64| pictures.iter().find(|(of, _)| *of == stream);
        let header = match streams.iter().any(|stream| of_stream(*stream).is_some()) {
            true => avi_streams(path).map_err(|why| {
                MuxError::Failed(format!("the source's AVI header does not read: {why}"))
            })?,
            false => Vec::new(),
        };

        let mut tracks = Vec::with_capacity(entries.len());
        for ((entry, stream), label) in entries.iter_mut().zip(streams).zip(labels) {
            let Some((_, picture)) = of_stream(*stream) else {
                tracks.push(None);
                continue;
            };

            let failed = |why: String| MuxError::Failed(format!("track {label}: {why}"));
            let index = usize::try_from(*stream).unwrap_or(usize::MAX);
            let Some(of_header) = header.get(index) else {
                return Err(failed(
                    "the AVI's header states no stream for it".to_owned(),
                ));
            };
            let track = AviTrack::new(entry, *picture, of_header, label).map_err(failed)?;
            tracks.push(Some(track));
        }

        Ok(AviPictures {
            tracks,
            others: VecDeque::new(),
            others_bytes: 0,
            spare: Vec::new(),
            other_given: None,
            most_held: u64::MAX,
        })
    }

    /// Holds the frames of each track's run of H.264, and the packets of
    /// the other tracks beside them, to `most_held_bytes` at the most. The
    /// read fails past it
    pub(super) fn hold_at_most(&mut self, most_held_bytes: u64) {
        self.most_held = most_held_bytes;
    }

    /// Fails where the runs of H.264 held and the packets of the other
    /// tracks beside them hold more than the read holds at the most
    fn check_held(&self) -> Result<(), MuxError> {
        let runs = self.tracks.iter().flatten();
        let runs = runs.filter_map(|track| Some((track, track.h264.as_ref()?.run_bytes())));
        let held = runs.clone().map(|(_, bytes)| bytes).sum::<u64>() + self.others_bytes;
        if held <= self.most_held {
            return Ok(());
        }

        let mut holding = runs.filter(|(_, bytes)| *bytes > 0);
        let label = holding.next().map_or("", |(track, _)| track.label.as_str());

        Err(MuxError::Failed(format!(
            "track {label}: the H.264 frames from one keyframe to the next, and the other \
             tracks' packets beside them, hold more than {} bytes, more than the mux holds",
            self.most_held
        )))
    }

    /// Whether the read holds a run of H.264 whose frames wait for the next
    /// keyframe
    pub(super) fn holds_a_run(&self) -> bool {
        let mut tracks = self.tracks.iter().flatten();

        tracks.any(|track| {
            track
                .h264
                .as_ref()
                .is_some_and(|h264| h264.run_start().is_some())
        })
    }

    /// Holds `packet`, the next packet of the pipe's track at `place`,
    /// which ffmpeg's stream numbers `number`, while a run of H.264 is held.
    /// The output has the packet at `at`
    pub(super) fn hold_other(
        &mut self,
        place: usize,
        number: u64,
        packet: &Packet<'_>,
        at: Duration,
    ) -> Result<(), MuxError> {
        let mut held = self.spare.pop().unwrap_or_default();
        held.hold(packet);
        self.others_bytes += held.len() as u64;
        self.others.push_back(HeldPacket {
            place,
            number,
            at,
            packet: held,
        });

        self.check_held()
    }

    /// The first track's frame whose time and length are known, with the
    /// track's place
    fn ready_frame(&self) -> Option<(usize, Duration)> {
        let tracks = self.tracks.iter().enumerate();
        let ready = |(place, track): (usize, &Option<AviTrack>)| {
            Some((place, track.as_ref()?.ready.front()?.time))
        };

        tracks.filter_map(ready).next()
    }

    /// The place of the pipe's track of the packet of another track held
    /// that goes out next, and the packet's time. It goes out ahead of a
    /// frame that lies after it, and once each frame held whose time is not
    /// known lies after it
    pub(super) fn next_other(&self) -> Option<(usize, Duration)> {
        let other = self.others.front()?;
        let frame_first = self.ready_frame().is_some_and(|(_, time)| time <= other.at);
        let held = self
            .tracks
            .iter()
            .flatten()
            .filter_map(AviTrack::held_from)
            .min();
        let held_first = held.is_some_and(|held| held <= other.at);

        (!frame_first && !held_first).then_some((other.place, other.at))
    }

    /// The packet of another track held that goes out next (`next_other`),
    /// with its track's number in ffmpeg's stream
    pub(super) fn take_other(&mut self) -> Option<(u64, Packet<'_>)> {
        self.next_other()?;
        let held = self.others.pop_front()?;
        self.others_bytes -= held.packet.len() as u64;
        if let Some(given) = self.other_given.take()
            && self.spare.len() < MOST_SPARE_BUFFERS
        {
            self.spare.push(given);
        }

        let given = self.other_given.insert(held.packet);

        Some((held.number, given.as_packet()))
    }

    /// Whether the read holds the frames of the pipe's track at `place`
    pub(super) fn holds(&self, place: usize) -> bool {
        matches!(self.tracks.get(place), Some(Some(_)))
    }

    /// Takes `packet`, the next packet of the pipe's track at `place`, which
    /// the output has at `time`. The track is `label` in the job's messages
    pub(super) fn take(
        &mut self,
        place: usize,
        packet: &Packet<'_>,
        time: Duration,
        label: &str,
    ) -> Result<(), MuxError> {
        match self.tracks.get_mut(place) {
            Some(Some(track)) => track.take(packet, time, label).map_err(MuxError::Failed)?,
            _ => return Ok(()),
        }

        self.check_held()
    }

    /// Gives the frames each track holds, at the end of ffmpeg's stream
    pub(super) fn end(&mut self) {
        for track in self.tracks.iter_mut().flatten() {
            track.end();
        }
    }

    /// The place of the pipe's track whose frame is there to give next, and
    /// the frame's time. A packet of another track held that lies ahead of
    /// the frame goes out first
    pub(super) fn next_frame(&self) -> Option<(usize, Duration)> {
        let (place, time) = self.ready_frame()?;
        let other_first = self.others.front().is_some_and(|other| other.at < time);

        (!other_first).then_some((place, time))
    }

    /// The next frame of the pipe's track at `place`, where its time and its
    /// length are known
    pub(super) fn give_frame(&mut self, place: usize) -> Option<Packet<'_>> {
        self.tracks.get_mut(place)?.as_mut()?.give()
    }
}
