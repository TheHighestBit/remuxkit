use std::collections::VecDeque;
use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::time::Duration;

use muxkit::{Packet, TrackEntry, id};

use super::MuxError;
use super::mpeg_video_headers::{
    Coding, PacketHeaders, Picture, Sequence, Structure, first_start_code, headers_of,
    sequence_header_as_mkvmerge_writes_it,
};

/// The CodecIDs of MPEG-1 and MPEG-2 video
const MPEG_VIDEO_CODEC_IDS: [&[u8]; 2] = [b"V_MPEG1", b"V_MPEG2"];

/// The bytes of a stream's head that are read for its first sequence
/// header. mkvmerge reads as many of a bare stream for its first frame
/// (`src/input/r_mpeg_es.cpp`)
const HEAD_BYTES: u64 = 1 << 20;

/// The nanoseconds of a second
const NANOS_PER_SECOND: u128 = 1_000_000_000;

/// The fields a frame shows where neither its structure nor
/// repeat_first_field says more
const FIELDS_OF_A_FRAME: u64 = 2;

/// A picture of MPEG-2 without its coding extension, as a failure names it
const WITHOUT_EXTENSION: &str = "a picture of MPEG-2 without its coding extension";

/// A frame of a track, held until its time is known and the read gives it
#[derive(Debug)]
struct HeldFrame {
    bytes: Vec<u8>,
    /// The packet of ffmpeg's stream that the frame starts in, counted from
    /// 1
    packet: u64,
    keyframe: bool,
    lasts: Duration,
    /// Where the frame is shown. `None` for an I or P frame, which is shown
    /// when the next I or P frame is decoded, or at the stream's end
    time: Option<Duration>,
    /// The sequence header that starts with the frame, where it differs
    /// from the one before
    codec_state: Option<Vec<u8>>,
}

/// The first field of a frame, whose second field ffmpeg gives in the next
/// packet
#[derive(Debug)]
struct FirstField {
    picture: Picture,
    bytes: Vec<u8>,
    /// The packet of ffmpeg's stream that holds the field
    packet: u64,
    codec_state: Option<Vec<u8>>,
}

/// How the read times the frames of one track
#[derive(Debug)]
struct TrackTimes {
    /// The sequence in force. `None` ahead of the first sequence header
    sequence: Option<Sequence>,
    /// The sequence header in force, as mkvmerge writes it
    sequence_header: Vec<u8>,
    /// Where the next frame shown starts
    clock: Duration,
    /// The frames in the order they are decoded in, up to the last I or P
    /// frame
    frames: VecDeque<HeldFrame>,
    first_field: Option<FirstField>,
    /// The bytes of the frames held and of the first field held
    held: u64,
    /// The most bytes of frames the track holds. The read fails past it
    most_held: u64,
    /// The packets of ffmpeg's stream taken
    packets: u64,
    /// The bytes of the packets of ffmpeg's stream taken
    bytes: u64,
    /// The bytes of the source file
    file_length: u64,
    /// The frame given last. The output takes its bytes before the next
    /// call that changes the track
    given: Option<HeldFrame>,
    /// Buffers of frames given before, for the next frames
    spare: Vec<Vec<u8>>,
    ended: bool,
    /// Whether the stream ended with one field of a frame, which is left
    /// out, and the job is yet to be warned of it
    lone_field_left_out: bool,
    /// The packet of ffmpeg's stream whose last picture is of MPEG-2 and
    /// has no coding extension. A cut inside the picture's headers leaves
    /// it so. The packet's frame is not placed. The read fails at the next
    /// packet of the track, and leaves the frame out at the stream's end
    without_extension: Option<u64>,
    /// Whether the stream ended with a picture without its coding
    /// extension, which is left out, and the job is yet to be warned of it
    last_picture_left_out: bool,
}

/// The tracks of a pipe whose frames the read times by the headers of
/// their pictures, by the track's place in the pipe. The frames of a bare
/// MPEG-1 or MPEG-2 video stream have no times, and ffmpeg's times of them
/// are a guess. ffmpeg's part is to cut the stream into frames
#[derive(Debug)]
pub(super) struct PicturesTimedByHeaders {
    tracks: Vec<Option<TrackTimes>>,
}

/// The failure of the read of track `label` at packet `number` of ffmpeg's
/// stream. The packet holds what `holds` says
fn failed_at(label: &str, number: u64, holds: impl std::fmt::Display) -> MuxError {
    MuxError::Failed(format!(
        "track {label}: packet {number} of ffmpeg's stream holds {holds}"
    ))
}

/// What `fields` fields last at the frame rate of `sequence`, cut to a
/// whole nanosecond, as mkvmerge counts a frame of a bare stream
/// (`src/mpegparser/M2VParser.cpp`)
fn nanos_of_fields(fields: u64, sequence: Sequence) -> Duration {
    let (frames, seconds) = sequence.frame_rate;
    let nanos = u128::from(fields) * NANOS_PER_SECOND * u128::from(seconds);
    let nanos = nanos / (2 * u128::from(frames.max(1)));

    Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX))
}

/// The fields that `picture`, the first picture of a frame, shows (ISO/IEC
/// 13818-2, 6.3.10). A frame of two field pictures shows two. A frame
/// picture that repeats its first field shows three, or in a progressive
/// sequence two frames, or three where its top field comes first
fn fields_of(picture: &Picture, sequence: Sequence) -> u64 {
    let Some(extension) = picture.extension else {
        return FIELDS_OF_A_FRAME;
    };

    match (extension.structure, extension.repeat_first_field) {
        (Structure::Frame, true) if sequence.progressive => match extension.top_field_first {
            true => 3 * FIELDS_OF_A_FRAME,
            false => 2 * FIELDS_OF_A_FRAME,
        },
        (Structure::Frame, true) => FIELDS_OF_A_FRAME + 1,
        _ => FIELDS_OF_A_FRAME,
    }
}

/// Whether `second` is the second field of the frame whose first field is
/// `first`. The second field is of the other parity, and of the same
/// temporal_reference (ISO/IEC 13818-2, 6.3.9)
fn pairs_with(first: &Picture, second: &Picture) -> bool {
    let structure = |picture: &Picture| picture.extension.map(|extension| extension.structure);
    let fields = first.is_a_field() && second.is_a_field();

    fields
        && structure(first) != structure(second)
        && first.temporal_reference == second.temporal_reference
}

/// The first sequence header of the stream at `path`, as mkvmerge writes
/// it (`sequence_header_as_mkvmerge_writes_it`). `None` for a stream whose
/// head does not hold it, and for a file that cannot be read
fn sequence_header_of_file(path: &Path) -> Option<Vec<u8>> {
    let mut head = Vec::new();
    File::open(path)
        .ok()?
        .take(HEAD_BYTES)
        .read_to_end(&mut head)
        .ok()?;

    sequence_header_as_mkvmerge_writes_it(&head)
}

impl TrackTimes {
    /// The failure of the read of track `label` at the packet taken last
    fn failed(&self, label: &str, holds: impl std::fmt::Display) -> MuxError {
        failed_at(label, self.packets, holds)
    }

    /// A buffer that holds `bytes`
    fn buffer_of(&mut self, bytes: &[u8]) -> Vec<u8> {
        let mut buffer = self.spare.pop().unwrap_or_default();
        buffer.clear();
        buffer.extend_from_slice(bytes);

        buffer
    }

    /// The CodecState of the frame of a packet whose headers are `headers`
    /// and whose bytes are `bytes`. It is the packet's sequence header as
    /// mkvmerge writes it, where that differs from the one before. `None`
    /// where it does not differ, as mkvmerge writes none
    /// (`src/output/p_mpeg1_2.cpp`)
    fn codec_state_of(&mut self, headers: &PacketHeaders, bytes: &[u8]) -> Option<Vec<u8>> {
        let header = headers
            .sequence
            .and_then(|_| sequence_header_as_mkvmerge_writes_it(bytes))?;
        let before = std::mem::replace(&mut self.sequence_header, header.clone());

        (before != header).then_some(header)
    }

    /// Fails where the frames that wait hold more bytes than the most the
    /// track holds. The I or P frame that waits for its time waits with
    /// each frame behind it. A first field waits for its pair. A stream of B
    /// frames behind one I or P frame holds them all. The frames ahead of
    /// the waiting one have their times, and are given before the next
    /// packet is read
    fn hold_within_the_most(&self, label: &str) -> Result<(), MuxError> {
        let bytes_of = |frame: &HeldFrame| frame.bytes.len() as u64;
        let timed = self.frames.iter().take_while(|frame| frame.time.is_some());
        let waiting_bytes = self.held - timed.map(bytes_of).sum::<u64>();
        if waiting_bytes <= self.most_held {
            return Ok(());
        }

        let waiting = self.frames.iter().find(|frame| frame.time.is_none());
        let behind = waiting_bytes - waiting.map_or(0, bytes_of);
        let packet = waiting.map_or(self.packets, |frame| frame.packet);

        Err(MuxError::Failed(format!(
            "track {label}: {behind} bytes of frames wait behind the frame of packet {packet} of \
             ffmpeg's stream, which waits for the next I or P frame. The mux holds {} bytes at \
             the most",
            self.most_held
        )))
    }

    /// Takes `packet`, the next packet of the track in ffmpeg's stream,
    /// which the job names `label`
    fn take(&mut self, packet: &Packet<'_>, label: &str) -> Result<(), MuxError> {
        if let Some(number) = self.without_extension {
            return Err(failed_at(label, number, WITHOUT_EXTENSION));
        }

        self.packets += 1;
        let Some(bytes) = packet.frames.only() else {
            return Err(self.failed(label, "a lace"));
        };
        self.bytes += bytes.len() as u64;
        // mkvmerge leaves out the bytes ahead of the stream's first start
        // code
        let bytes = match self.packets {
            1 => &bytes[first_start_code(bytes).unwrap_or(0)..],
            _ => bytes,
        };
        let headers = headers_of(bytes).map_err(|unread| self.failed(label, unread))?;
        self.sequence = headers.sequence.or(self.sequence);
        let Some(sequence) = self.sequence else {
            return Err(self.failed(label, "a picture with no sequence header ahead of it"));
        };
        let codec_state = self.codec_state_of(&headers, bytes);
        let pictures = headers.pictures.iter().flatten();
        let last_without_extension = match (headers.picture_count, headers.pictures) {
            (1, [Some(last), None]) => last.extension.is_none(),
            (2, [Some(first), Some(last)]) => first.extension.is_some() && last.extension.is_none(),
            _ => false,
        };
        if sequence.extended && last_without_extension {
            self.without_extension = Some(self.packets);
            return Ok(());
        }
        if sequence.extended && pictures.clone().any(|picture| picture.extension.is_none()) {
            return Err(self.failed(label, WITHOUT_EXTENSION));
        }

        let first_field = self.first_field.take();
        if let Some(first) = &first_field {
            self.held -= first.bytes.len() as u64;
        }
        let fielded = first_field.is_some() || pictures.clone().any(Picture::is_a_field);
        let packet = self.packets;
        match (headers.picture_count, headers.pictures, first_field) {
            (1, [Some(picture), None], None) if picture.is_a_field() => {
                let bytes = self.buffer_of(bytes);
                self.held += bytes.len() as u64;
                self.first_field = Some(FirstField {
                    picture,
                    bytes,
                    packet,
                    codec_state,
                });
            }
            (1, [Some(picture), None], None) => {
                let frame = self.buffer_of(bytes);
                self.place(picture, sequence, (frame, packet), codec_state);
            }
            (2, [Some(first), Some(second)], None) if pairs_with(&first, &second) => {
                let frame = self.buffer_of(bytes);
                self.place(first, sequence, (frame, packet), codec_state);
            }
            (1, [Some(second), None], Some(first)) if pairs_with(&first.picture, &second) => {
                let mut frame = first.bytes;
                frame.extend_from_slice(bytes);
                let codec_state = first.codec_state.or(codec_state);
                self.place(first.picture, sequence, (frame, first.packet), codec_state);
            }
            (0, ..) => return Err(self.failed(label, "no picture")),
            _ if fielded => return Err(self.failed(label, "a field picture without its pair")),
            (count, ..) => return Err(self.failed(label, format!("{count} frame pictures"))),
        }

        self.hold_within_the_most(label)
    }

    /// Queues the frame of `bytes`, which starts in packet `packet` of
    /// ffmpeg's stream, in the order frames are decoded in. Its first
    /// picture is `picture`, of `sequence`. A B frame is shown when it is
    /// decoded. An I or P frame is shown when the next I or P frame is
    /// decoded (ISO/IEC 13818-2, 6.1.1.11). Each frame is shown where the
    /// frame shown before it ends
    fn place(
        &mut self,
        picture: Picture,
        sequence: Sequence,
        (bytes, packet): (Vec<u8>, u64),
        codec_state: Option<Vec<u8>>,
    ) {
        let lasts = nanos_of_fields(fields_of(&picture, sequence), sequence);
        self.held += bytes.len() as u64;
        let mut frame = HeldFrame {
            bytes,
            packet,
            keyframe: picture.coding == Coding::Intra,
            lasts,
            time: None,
            codec_state,
        };
        match picture.coding {
            Coding::Bidirectional => {
                frame.time = Some(self.clock);
                self.clock += lasts;
            }
            Coding::Intra | Coding::Predictive => self.show_the_waiting_frame(),
        }

        self.frames.push_back(frame);
    }

    /// Shows the I or P frame that waits for its time, where one does
    fn show_the_waiting_frame(&mut self) {
        let waiting = self.frames.iter_mut().find(|frame| frame.time.is_none());
        if let Some(waiting) = waiting {
            waiting.time = Some(self.clock);
            self.clock += waiting.lasts;
        }
    }

    /// Shows the last I or P frame at the stream's end. Fails where ffmpeg's
    /// stream does not hold every byte of the file. ffmpeg leaves out each
    /// picture ahead of the stream's first I picture.
    ///
    /// A first field that the stream ends with is left out, as mkvmerge
    /// leaves it out [measured], and the job is warned of it. So is a last
    /// picture of MPEG-2 without its coding extension. A cut inside a
    /// picture's headers leaves it so. mkvmerge leaves out a picture whose
    /// header the cut ends in [measured]
    fn end(&mut self, label: &str) -> Result<(), MuxError> {
        if std::mem::replace(&mut self.ended, true) {
            return Ok(());
        }

        if let Some(first) = self.first_field.take() {
            self.held -= first.bytes.len() as u64;
            self.lone_field_left_out = true;
        }
        self.last_picture_left_out = self.without_extension.take().is_some();
        if self.bytes != self.file_length {
            return Err(MuxError::Failed(format!(
                "track {label}: ffmpeg's stream holds {} of the source's {} bytes",
                self.bytes, self.file_length
            )));
        }

        self.show_the_waiting_frame();

        Ok(())
    }

    /// The time of the frame to give next, where it is known
    fn next_time(&self) -> Option<Duration> {
        self.frames.front().and_then(|frame| frame.time)
    }

    /// The frame to give next, where its time is known
    fn give(&mut self) -> Option<Packet<'_>> {
        self.next_time()?;
        if let Some(given) = self.given.take() {
            self.spare.push(given.bytes);
        }

        let given = self.given.insert(self.frames.pop_front()?);
        self.held -= given.bytes.len() as u64;
        let mut packet = Packet::new(given.time?, &given.bytes);
        packet.duration = Some(given.lasts);
        packet.keyframe = given.keyframe;
        packet.codec_state = given.codec_state.as_deref();

        Some(packet)
    }
}

impl PicturesTimedByHeaders {
    /// The tracks of a pipe whose entries are `entries`, which the job names
    /// `labels`. Where `bare_mpeg_video` says that the file at `path` is a
    /// bare MPEG-1 or MPEG-2 video stream, its picture track is timed by
    /// its headers. No track is otherwise. The file is `file_length` bytes
    /// long. A track holds frames without a bound until `hold_at_most`
    /// sets one.
    ///
    /// The track's entry takes the stream's first sequence header as its
    /// CodecPrivate, as mkvmerge writes it. ffmpeg's holds the bytes ahead
    /// of the header, and leaves out a sequence display extension that
    /// user data stands ahead of [measured].
    ///
    /// Fails where the file's head holds no sequence header ahead of a
    /// picture. The plan read one there, so the file changed
    pub(super) fn new(
        entries: &mut [TrackEntry],
        labels: &[&str],
        bare_mpeg_video: bool,
        path: &Path,
        file_length: u64,
    ) -> Result<PicturesTimedByHeaders, MuxError> {
        let mut tracks = Vec::with_capacity(entries.len());
        for (entry, label) in entries.iter_mut().zip(labels) {
            let codec_id = entry.child(id::CODEC_ID).unwrap_or_default();
            let end = codec_id.iter().rposition(|byte| *byte != 0);
            let codec_id = &codec_id[..end.map_or(0, |last| last + 1)];
            if !bare_mpeg_video || !MPEG_VIDEO_CODEC_IDS.contains(&codec_id) {
                tracks.push(None);
                continue;
            }

            let Some(sequence_header) = sequence_header_of_file(path) else {
                return Err(MuxError::Failed(format!(
                    "track {label}: the first {HEAD_BYTES} bytes of the source hold no sequence \
                     header ahead of a picture, where the plan read one"
                )));
            };
            entry.set_codec_private(Some(&sequence_header));
            tracks.push(Some(TrackTimes {
                sequence: None,
                sequence_header,
                clock: Duration::ZERO,
                frames: VecDeque::new(),
                first_field: None,
                held: 0,
                most_held: u64::MAX,
                packets: 0,
                bytes: 0,
                file_length,
                given: None,
                spare: Vec::new(),
                ended: false,
                lone_field_left_out: false,
                without_extension: None,
                last_picture_left_out: false,
            }));
        }

        Ok(PicturesTimedByHeaders { tracks })
    }

    /// Holds the frames of each track that wait for their times to
    /// `most_held_bytes` at the most. The read fails past it
    pub(super) fn hold_at_most(&mut self, most_held_bytes: u64) {
        for track in self.tracks.iter_mut().flatten() {
            track.most_held = most_held_bytes;
        }
    }

    /// A warning for each track whose stream ended with one field of a
    /// frame, and for each whose stream ended with a picture without its
    /// coding extension. Each such field or picture is left out. `labels`
    /// names the tracks as the job's messages name them
    pub(super) fn take_warnings(&mut self, labels: &[String]) -> Vec<String> {
        let mut warnings = Vec::new();
        let tracks = self.tracks.iter_mut().zip(labels);
        for (track, label) in tracks.filter_map(|(track, label)| Some((track.as_mut()?, label))) {
            if std::mem::take(&mut track.lone_field_left_out) {
                warnings.push(format!(
                    "track {label}: the stream ends with one field of a frame, which is left out"
                ));
            }
            if std::mem::take(&mut track.last_picture_left_out) {
                warnings.push(format!(
                    "track {label}: the stream ends with a picture without its coding extension, \
                     which is left out"
                ));
            }
        }

        warnings
    }

    /// Whether the read times the frames of the pipe's track at `place`
    pub(super) fn times(&self, place: usize) -> bool {
        matches!(self.tracks.get(place), Some(Some(_)))
    }

    /// Takes `packet`, the next packet of the pipe's track at `place`,
    /// which the job names `label`. Fails where the packet holds no frame
    /// whose headers read
    pub(super) fn take(
        &mut self,
        place: usize,
        packet: &Packet<'_>,
        label: &str,
    ) -> Result<(), MuxError> {
        match self.tracks.get_mut(place) {
            Some(Some(track)) => track.take(packet, label),
            _ => Ok(()),
        }
    }

    /// Shows the last I or P frame of each track at the end of ffmpeg's
    /// stream (`TrackTimes::end`). `labels` names the tracks as the job's
    /// messages name them
    pub(super) fn end(&mut self, labels: &[String]) -> Result<(), MuxError> {
        let tracks = self.tracks.iter_mut().zip(labels);
        for (track, label) in tracks.filter_map(|(track, label)| Some((track.as_mut()?, label))) {
            track.end(label)?;
        }

        Ok(())
    }

    /// The place of the pipe's track whose frame is there to give next, and
    /// where the frame is shown
    pub(super) fn next_frame(&self) -> Option<(usize, Duration)> {
        let tracks = self.tracks.iter().enumerate();

        tracks
            .filter_map(|(place, track)| Some((place, track.as_ref()?.next_time()?)))
            .next()
    }

    /// The next frame of the pipe's track at `place`, where its time is
    /// known. The frame lies at that time, and lasts the fields its headers
    /// give it
    pub(super) fn give_frame(&mut self, place: usize) -> Option<Packet<'_>> {
        self.tracks.get_mut(place)?.as_mut()?.give()
    }
}
