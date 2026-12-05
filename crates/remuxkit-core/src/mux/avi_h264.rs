use std::collections::VecDeque;
use std::time::Duration;

use muxkit::TrackEntry;

use super::avi_pictures::{HeldFrame, lasts_between, nanos_of_slots};
use super::frame_run::Picture;
use super::h264_access_units::H264AccessUnits;
use super::h264_record::configuration_record;
use super::h264_stream::{default_duration, field_lasts};
use super::h264_syntax::{read_sps, sps_facts};
use super::nal_stream::{AccessUnitRules, UnitPlace};

/// A frame of a run, held until the run's last frame is read
#[derive(Debug)]
struct RunFrame {
    bytes: Vec<u8>,
    /// The place of its chunk, as a time
    slot: Duration,
    picture: Picture,
}

/// How the read takes the frames of an AVI's H.264. mkvmerge times each
/// run of frames from one keyframe to the next by the places of the run's
/// chunks: it sorts their times, and gives them to the frames in the order
/// the frames are shown in (`src/common/xyzvc/es_parser.cpp`). It reads
/// the units of each frame as it reads a bare stream, by the rules of
/// remuxkit's framer
#[derive(Debug)]
pub(super) struct AviH264 {
    rules: H264AccessUnits,
    /// The bytes of the length ahead of each unit of ffmpeg's packets
    length_bytes: usize,
    /// dwScale and dwRate of the stream's header
    scale: u32,
    rate: u32,
    run: Vec<RunFrame>,
    /// The bytes of the frames of `run`
    run_bytes: u64,
    /// What the last frame shown of each run lasts, where that is not one
    /// frame of the AVI's rate
    run_end_lasts: Option<Duration>,
    /// The packets of ffmpeg's stream taken
    packets: u64,
}

/// The length size of an AVCDecoderConfigurationRecord, and its SPS and
/// its PPS (ISO/IEC 14496-15, 5.3.3). `None` for a record that does not
/// read so.
///
/// ffmpeg's record of an AVI's H.264 can hold a set with a zero byte behind
/// it, which stood ahead of the next start code [measured]. Such a byte is
/// no part of the set (H.264, B.1.2), and mkvmerge's record holds none. A
/// set's last byte holds its stop bit, and so is never 0
pub(super) fn units_of_record(record: &[u8]) -> Option<(usize, Vec<&[u8]>)> {
    let length_bytes = usize::from(*record.get(4)? & 0x03) + 1;
    let mut units = Vec::new();
    let mut at = 5;
    for mask in [0x1F, 0xFF] {
        let count = *record.get(at)? & mask;
        at += 1;
        for _ in 0..count {
            let length = usize::from(u16::from_be_bytes(*record.get(at..)?.first_chunk()?));
            let unit = record.get(at + 2..at + 2 + length)?;
            let end = unit
                .iter()
                .rposition(|byte| *byte != 0)
                .map_or(0, |last| last + 1);
            units.push(&unit[..end]);
            at += 2 + length;
        }
    }

    Some((length_bytes, units))
}

impl AviH264 {
    /// The read of the track of `entry`, ffmpeg's entry of an AVI's H.264
    /// of a frame of `scale` ÷ `rate` seconds. The entry takes the
    /// configuration record of the stream's sets that mkvmerge writes. Its
    /// DefaultDuration is a frame of the AVI's rate, also where the SPS
    /// states another [measured, mkvmerge v100]
    pub(super) fn new(entry: &mut TrackEntry, scale: u32, rate: u32) -> Result<AviH264, String> {
        let record = entry.codec_private().unwrap_or_default();
        let (length_bytes, units) = units_of_record(record)
            .ok_or("ffmpeg's entry of it holds no configuration record that reads")?;
        let mut rules = H264AccessUnits::default();
        for unit in &units {
            rules.place(unit).map_err(|why| {
                format!("the configuration record of its H.264 holds a unit that {why}")
            })?;
        }
        let first_sps = units.first().and_then(|sps| read_sps(sps));
        let facts = first_sps.as_ref().and_then(sps_facts);
        let facts = facts.ok_or("its configuration record holds no SPS that reads")?;
        let record = configuration_record(facts.profile, &rules.record_sets)
            .ok_or("its sets do not fit a configuration record")?;
        let slot = nanos_of_slots(1, scale, rate);
        let sps_frame = (facts.field_nanos)
            .map(|tick| Duration::from_nanos(default_duration(2 * field_lasts(Some(tick)))));
        entry.set_codec_private(Some(&record));
        entry.set_default_duration(Some(slot));

        Ok(AviH264 {
            rules,
            length_bytes,
            scale,
            rate,
            run: Vec::new(),
            run_bytes: 0,
            run_end_lasts: sps_frame.filter(|frame| *frame != slot),
            packets: 0,
        })
    }

    /// The bytes of the frames of the run held
    pub(super) fn run_bytes(&self) -> u64 {
        self.run_bytes
    }

    /// The earliest time of the run held: the place of its first chunk. Its
    /// frames take the places of its chunks, which rise in the stream's
    /// order. `None` where no run is held
    pub(super) fn run_start(&self) -> Option<Duration> {
        self.run.first().map(|frame| frame.slot)
    }

    /// The frame of `bytes`, a packet of ffmpeg's stream whose units stand
    /// behind lengths of `length_bytes`, as one access unit whose units stand
    /// behind lengths of four bytes, and the frame's picture. The units the
    /// rules leave out are left out. A keyframe whose picture brings sets
    /// ahead of it takes them in place of the sets it holds. Fails where the
    /// packet holds a unit the rules do not read, no picture, or two
    fn frame_of(&mut self, bytes: &[u8]) -> Result<(Vec<u8>, Picture), String> {
        let mut units: Vec<&[u8]> = Vec::new();
        let mut picture: Option<Picture> = None;
        let mut rest = bytes;
        while !rest.is_empty() {
            let (length, after) = rest
                .split_at_checked(self.length_bytes)
                .ok_or("ends inside a unit's length")?;
            let length = length
                .iter()
                .fold(0, |sum, byte| sum << 8 | usize::from(*byte));
            let (unit, after) = after.split_at_checked(length).ok_or("ends inside a unit")?;
            rest = after;
            let place = self
                .rules
                .place(unit)
                .map_err(|why| format!("holds a unit that {why}"))?;
            let found = match place {
                UnitPlace::Starts(found) | UnitPlace::Joins(found) => found,
                UnitPlace::LeftOut => continue,
                UnitPlace::Unread => return Err("holds a unit that cannot be read".to_owned()),
            };
            if let Some(found) = found {
                if picture.is_some() {
                    return Err("holds two pictures".to_owned());
                }
                if !found.ahead.is_empty() {
                    let rules = &self.rules;
                    units.retain(|ahead| !rules.gives_way_to_the_units_ahead(ahead));
                }
                picture = Some(found);
            }
            units.push(unit);
        }

        let picture = picture.ok_or("holds no picture")?;
        // the units of a block of the output stand behind lengths of four
        // bytes, as its configuration record states
        let mut frame = Vec::with_capacity(picture.ahead.len() + bytes.len() + 4 * units.len());
        frame.extend_from_slice(&picture.ahead);
        for unit in units {
            frame.extend((unit.len() as u32).to_be_bytes());
            frame.extend_from_slice(unit);
        }

        Ok((frame, picture))
    }

    /// Takes `bytes`, the track's next packet, which lies at the place of
    /// its chunk `slot`. A keyframe ends the run ahead of it, whose frames
    /// go to `ready`. The track is `label` in the job's messages
    pub(super) fn take(
        &mut self,
        bytes: &[u8],
        slot: Duration,
        ready: &mut VecDeque<HeldFrame>,
        label: &str,
    ) -> Result<(), String> {
        self.packets += 1;
        let (bytes, picture) = self
            .frame_of(bytes)
            .map_err(|why| format!("track {label}: packet {} of its H.264 {why}", self.packets))?;
        if picture.keyframe {
            self.end(ready);
        }

        self.run_bytes += bytes.len() as u64;
        self.run.push(RunFrame {
            bytes,
            slot,
            picture,
        });

        Ok(())
    }

    /// Gives the frames of the run held to `ready`, in the order they are
    /// decoded in. The run's times, sorted, go to its frames in the order
    /// they are shown in. A frame lasts until the next one shown, where that
    /// is more than one frame. The run's last frame shown lasts the frame
    /// the SPS states, or one frame where it states none [measured, mkvmerge
    /// v100].
    ///
    /// ffmpeg's stream copy gives no frame ahead of the first keyframe
    /// [measured, also where the index flags every chunk a keyframe]
    pub(super) fn end(&mut self, ready: &mut VecDeque<HeldFrame>) {
        let kept = std::mem::take(&mut self.run);
        self.run_bytes = 0;

        let mut slots: Vec<Duration> = kept.iter().map(|frame| frame.slot).collect();
        slots.sort();
        let mut shown: Vec<usize> = (0..kept.len()).collect();
        shown.sort_by_key(|&place| kept[place].picture.order);
        let mut times = vec![Duration::ZERO; kept.len()];
        for (rank, place) in shown.iter().enumerate() {
            times[*place] = slots[rank];
        }
        let mut lasts = vec![None; kept.len()];
        for pair in shown.windows(2) {
            let (time, next) = (times[pair[0]], times[pair[1]]);
            lasts[pair[0]] = lasts_between(time, next, self.scale, self.rate);
        }
        if let Some(last) = shown.last() {
            lasts[*last] = self.run_end_lasts;
        }

        for (place, frame) in kept.into_iter().enumerate() {
            ready.push_back(HeldFrame {
                bytes: frame.bytes,
                time: times[place],
                keyframe: frame.picture.keyframe,
                discardable: frame.picture.discardable,
                lasts: lasts[place],
            });
        }
    }
}
