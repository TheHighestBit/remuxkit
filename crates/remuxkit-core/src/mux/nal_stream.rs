use std::fs::File;
use std::time::Duration;

use muxkit::{Packet, TrackEntry};

use super::MuxError;
use super::annex_b::{AnnexBUnits, UnitEnd};
use super::frame_run::{FrameRun, Picture};
use super::listed_times::ListedTimes;
use super::one_track::OneTrackFile;
use crate::dovi::{ENDS_INSIDE_A_UNIT, Nal};
use crate::watched::{Watch, Watched};

/// What the rules of a codec make of a unit of a bare stream
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum UnitPlace {
    /// The unit is left out of the stream
    LeftOut,
    /// The unit starts an access unit. `Some` for the first unit of a
    /// picture
    Starts(Option<Picture>),
    /// The unit joins the access unit being read. `Some` for the first unit
    /// of a picture
    Joins(Option<Picture>),
    /// The rules cannot read the unit's fields. It ends ahead of them, or
    /// one holds a value out of its range
    Unread,
}

/// The rules of a codec for the units of a bare stream: where an access
/// unit starts, which units are left out, and what each picture is
pub(super) trait AccessUnitRules {
    /// What `nal`, the stream's next unit, is to the access units. Fails
    /// for a unit that the rules cannot read
    fn place(&mut self, nal: Nal) -> Result<UnitPlace, String>;

    /// Whether `nal`, a unit read ahead of a picture in its access unit,
    /// gives way to the units the picture puts ahead of the access unit.
    /// Such a unit is left out. None gives way unless the rules say so
    fn gives_way_to_the_units_ahead(&self, _nal: Nal) -> bool {
        false
    }

    /// Whether the stream's end cuts `nal`, the stream's last unit, where
    /// `place` takes the unit for a whole one. Such a unit is left out, and
    /// the access unit it joins stays. None is cut unless the rules say so
    fn is_cut_by_the_streams_end(&self, _nal: Nal) -> bool {
        false
    }
}

/// What a codec makes of its stream once the first run of frames is read
#[derive(Debug)]
pub(super) struct Described {
    pub(super) entry: TrackEntry,
    /// The nanoseconds from one frame to the next
    pub(super) spacing: u64,
    /// Whether nothing states the stream's frame rate. `spacing` is then
    /// that of 25 frames a second, and the reader warns of it
    pub(super) lacks_a_frame_rate: bool,
}

/// A bare stream of NAL units, as a reader of the mux: its one track, which
/// is the stream at index 0. Each access unit goes out as one block, in the
/// order the frames are decoded in. Frame `k` in the order they are shown
/// in lies at `k` times the spacing, from 0. The frames left out count
/// among them. A stream with a times file has frame `k` at the file's
/// time `k` instead, and each frame lasts until the next one listed.
///
/// The stream is read forward once. A run of frames from one keyframe to
/// the next is held until the keyframe that ends it is read. A run of more
/// bytes than the reader may hold fails the job
pub(super) struct NalStreamTrack<'w, 'a, R> {
    units: AnnexBUnits<Watched<'w, 'a>>,
    rules: R,
    run: FrameRun,
    entry: TrackEntry,
    spacing: u64,
    file_length: u64,
    most_held_bytes: u64,
    ended: bool,
    /// The frames left out at the stream's start
    left_out_at_start: u64,
    /// Whether a unit that the rules cannot read was left out where the
    /// stream ends inside it. Its frame may be left out with it
    cut_short: bool,
    /// The times of the frames, where a times file lists them
    times: Option<ListedTimes>,
    warnings: Vec<String>,
}

impl<'w, 'a, R: AccessUnitRules> NalStreamTrack<'w, 'a, R> {
    /// The reader of `file`, `file_length` bytes long, which `watch` hears,
    /// by the codec's `rules`. It holds `most_held_bytes` of the stream at
    /// the most. It reads the first run of frames, from the first keyframe
    /// to the next, and then `describe` gives the entry and the spacing
    /// from what the rules read.
    ///
    /// Fails for a stream without a keyframe
    pub(super) fn open(
        file: File,
        file_length: u64,
        watch: &'w Watch<'a>,
        most_held_bytes: u64,
        rules: R,
        describe: impl FnOnce(&R) -> Result<Described, MuxError>,
    ) -> Result<NalStreamTrack<'w, 'a, R>, MuxError> {
        let mut track = NalStreamTrack {
            units: AnnexBUnits::new(Watched::new(file, watch)),
            rules,
            run: FrameRun::default(),
            entry: TrackEntry::from_source(&[])?,
            spacing: 0,
            file_length,
            most_held_bytes,
            ended: false,
            left_out_at_start: 0,
            cut_short: false,
            times: None,
            warnings: Vec::new(),
        };
        track.read_a_run()?;
        if !track.run.has_a_run() {
            return Err(MuxError::Failed("the stream holds no keyframe".to_owned()));
        }

        let ahead = track.units.bytes_ahead();
        if ahead > 0 {
            track.warnings.push(format!(
                "{ahead} bytes ahead of the stream's first start code are left out"
            ));
        }
        // the frames left out at the stream's start are all read with its
        // first run
        let left_out = track.run.left_out();
        track.left_out_at_start = left_out;
        if left_out > 0 {
            track.warnings.push(format!(
                "{left_out} frames at the stream's start refer to frames it does not hold, and \
                 are left out"
            ));
        }
        let described = describe(&track.rules)?;
        track.entry = described.entry;
        track.spacing = described.spacing;
        if described.lacks_a_frame_rate {
            track.warnings.push(
                "the stream states no frame rate, and is written at 25 frames a second".to_owned(),
            );
        }

        Ok(track)
    }

    /// The reader, its frames at the times that `times` lists. The last
    /// frame listed lasts the track's DefaultDuration
    pub(super) fn timed_by(self, times: ListedTimes) -> Self {
        let frame = self.entry.default_duration();
        let frame_nanos = frame.and_then(|frame| u64::try_from(frame.as_nanos()).ok());

        NalStreamTrack {
            times: Some(times.lasting(frame_nanos)),
            ..self
        }
    }

    /// Reads units until a run of frames is read whole, or the stream ends
    fn read_a_run(&mut self) -> Result<(), MuxError> {
        while !self.run.has_a_run() && !self.ended {
            self.read_a_unit()?;
        }

        Ok(())
    }

    /// Reads the next unit into the run, where the rules place it
    fn read_a_unit(&mut self) -> Result<(), MuxError> {
        let most = usize::try_from(self.most_held_bytes).unwrap_or(usize::MAX);
        let (start, bytes) = self.run.begin_unit();
        let Some(read) = self.units.next_unit(bytes, most)? else {
            self.run.drop_unit(start);
            self.end();
            return Ok(());
        };
        // a unit that is left out counts while it is held too
        if self.run.held_bytes() as u64 > self.most_held_bytes {
            return Err(self.held_too_much());
        }

        let at = read.at;
        let unit = self.run.end_unit(start).ok_or_else(|| {
            MuxError::Failed(format!(
                "the unit at byte {at} of the stream is longer than a block holds"
            ))
        })?;
        // the frame of such a unit stays, so the read leaves no frame out
        let at_the_end = read.end == UnitEnd::AtTheStreamsEnd;
        if at_the_end && self.rules.is_cut_by_the_streams_end(unit) {
            self.run.drop_unit(start);
            self.warnings.push(ENDS_INSIDE_A_UNIT.to_owned());
            self.end();
            return Ok(());
        }

        let place = self.rules.place(unit);
        let place = place.map_err(|why| {
            MuxError::Failed(format!("the unit at byte {at} of the stream {why}"))
        })?;
        match place {
            UnitPlace::LeftOut => self.run.drop_unit(start),
            UnitPlace::Starts(picture) => {
                self.run.start_access_unit(start);
                if let Some(picture) = picture {
                    let rules = &self.rules;
                    let gives_way = |nal: Nal| rules.gives_way_to_the_units_ahead(nal);
                    self.run.picture(picture, gives_way);
                }
            }
            UnitPlace::Joins(picture) => {
                if let Some(picture) = picture {
                    let rules = &self.rules;
                    let gives_way = |nal: Nal| rules.gives_way_to_the_units_ahead(nal);
                    self.run.picture(picture, gives_way);
                }
            }
            UnitPlace::Unread if read.end == UnitEnd::AtAStartCode => {
                return Err(MuxError::Failed(format!(
                    "the unit at byte {at} of the stream cannot be read"
                )));
            }
            // a unit that the stream's end cuts. The access unit being read
            // ends ahead of it
            UnitPlace::Unread => {
                self.run.drop_unit(start);
                self.cut_short = true;
                self.warnings.push(ENDS_INSIDE_A_UNIT.to_owned());
                self.end();
            }
        }

        let held = self.run.held_bytes() as u64;
        if held > self.most_held_bytes {
            return Err(self.held_too_much());
        }

        Ok(())
    }

    /// The failure of a run of frames of more bytes than the reader holds
    fn held_too_much(&self) -> MuxError {
        MuxError::Failed(format!(
            "the stream's frames from one keyframe to the next hold more than {} bytes, more \
             than the mux holds",
            self.most_held_bytes
        ))
    }

    /// Ends the stream at the units read
    fn end(&mut self) {
        self.ended = true;
        if self.run.end_the_stream() {
            self.warnings.push(
                "the stream ends with units of an access unit that has no picture. They are \
                 left out"
                    .to_owned(),
            );
        }
    }
}

impl<R: AccessUnitRules> OneTrackFile for NalStreamTrack<'_, '_, R> {
    fn entry(&self) -> &TrackEntry {
        &self.entry
    }

    fn file_length(&self) -> u64 {
        self.file_length
    }

    fn take_warnings(&mut self) -> Vec<String> {
        std::mem::take(&mut self.warnings)
    }

    fn frames_left_out_at_its_start(&self) -> u64 {
        self.left_out_at_start
    }

    fn left_a_frame_out_past_its_start(&self) -> bool {
        self.cut_short
    }

    /// A stream with a times file fails at its end where the file lists
    /// another count of frames, those left out among them
    fn next_time(&mut self) -> Result<Option<Duration>, MuxError> {
        self.read_a_run()?;
        let Some(frame) = self.run.next_frame() else {
            if let Some(times) = &self.times {
                times.check_the_count(self.run.places())?;
            }

            return Ok(None);
        };
        let nanos = match &self.times {
            Some(times) => times.time_of(frame.shown)?,
            None => frame.shown.checked_mul(self.spacing).ok_or_else(|| {
                MuxError::Failed(format!(
                    "the stream's frame {} in the order shown lies past the latest time a block \
                     holds",
                    frame.shown
                ))
            })?,
        };

        Ok(Some(Duration::from_nanos(nanos)))
    }

    /// The next access unit, as the stream's units behind lengths of four
    /// bytes
    fn next_packet(&mut self) -> Result<Option<Packet<'_>>, MuxError> {
        let Some(time) = self.next_time()? else {
            return Ok(None);
        };
        let Some(frame) = self.run.take_frame() else {
            return Ok(None);
        };
        let mut packet = Packet::new(time, frame.bytes);
        packet.keyframe = frame.keyframe;
        packet.discardable = frame.discardable;
        if let Some(times) = &self.times {
            packet.duration = times.lasts(frame.shown).map(Duration::from_nanos);
        }

        Ok(Some(packet))
    }
}
