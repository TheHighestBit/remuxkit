use std::time::Duration;

use muxkit::{Frames, Packet};

use crate::extract::set_stop_delay;
use crate::opus_packet::opus_packet_samples;
use crate::spec::TrackSync;

const NANOS_PER_MILLI: i128 = 1_000_000;

/// The rate an Opus packet's samples count at (RFC 7845, 4)
const OPUS_SAMPLES_A_SECOND: i128 = 48_000;

/// The nanoseconds of the Opus packet `frame`, as its TOC byte states them
/// (RFC 6716, 3.1). 0 for a packet that does not read
fn opus_nanos(frame: &[u8]) -> i128 {
    let samples = opus_packet_samples(frame).unwrap_or(0);

    i128::from(samples) * 1_000_000_000 / OPUS_SAMPLES_A_SECOND
}

/// A length of `nanos` nanoseconds under the stretch of `sync`, cut to a
/// whole nanosecond
pub(super) fn stretched_nanos(sync: TrackSync, nanos: i128) -> i128 {
    match sync.stretch {
        Some(stretch) if stretch.den != 0 => {
            nanos.saturating_mul(i128::from(stretch.num)) / i128::from(stretch.den)
        }
        _ => nanos,
    }
}

/// Where `sync` puts what its track has at `nanos` nanoseconds: the stretch
/// multiplies and is cut to a whole nanosecond, then the shift moves. It is
/// mkvmerge's rule (`src/merge/generic_packetizer.cpp:1476-1494`), so a
/// sync a user found with it holds here
pub(super) fn synced_nanos(sync: TrackSync, nanos: i128) -> i128 {
    let shift = i128::from(sync.shift_ms) * NANOS_PER_MILLI;

    stretched_nanos(sync, nanos).saturating_add(shift)
}

fn nanos_of(duration: Duration) -> i128 {
    i128::try_from(duration.as_nanos()).unwrap_or(i128::MAX)
}

fn lasting(nanos: i128) -> Option<Duration> {
    u64::try_from(nanos).ok().map(Duration::from_nanos)
}

/// The sync of one track, applied packet by packet
pub(super) struct SyncedPackets {
    sync: TrackSync,
    /// The ReferenceBlocks of the packet given last, where the sync
    /// changes them
    references: Vec<i64>,
    /// The picture of the packet given last, for a VobSub track whose
    /// packets a stretch makes last longer or shorter. `None` for any
    /// other track, whose frames the sync leaves as they are
    picture: Option<Vec<u8>>,
    /// Whether the track is Opus, whose frames each state how long they
    /// last
    opus: bool,
}

impl SyncedPackets {
    pub(super) fn new(sync: TrackSync) -> SyncedPackets {
        SyncedPackets {
            sync,
            references: Vec::new(),
            picture: None,
            opus: false,
        }
    }

    /// The sync of an Opus track. A lace of Opus that states no length
    /// lays its frames apart by the length each frame's TOC byte states.
    /// mkvmerge times each Opus frame by it (`src/output/p_opus.cpp`)
    pub(super) fn of_opus(sync: TrackSync) -> SyncedPackets {
        SyncedPackets {
            opus: true,
            ..SyncedPackets::new(sync)
        }
    }

    /// The sync of a VobSub track. Each of its pictures says itself when
    /// it stops showing, and a player may go by that and not by how long
    /// the packet lasts. So a picture whose packet a stretch makes last
    /// another time stops with its packet. mkvmerge sets a picture's stop
    /// from its packet's length too (`src/output/p_vobsub.cpp:62-83`)
    pub(super) fn of_vobsub(sync: TrackSync) -> SyncedPackets {
        SyncedPackets {
            picture: sync.stretch.map(|_| Vec::new()),
            ..SyncedPackets::new(sync)
        }
    }

    /// `packet` as the output has it. `None` when it lands before 0 whole,
    /// and the output leaves it out.
    ///
    /// The frames of a lace lie one frame's length apart, where the packet
    /// states a length, and each is placed by itself. Those that land
    /// before 0 are left out, and the rest make a packet of their own at
    /// the time of the first one kept. The frames of an Opus lace without a
    /// length lie apart by their own lengths, and are placed so too. Any
    /// other lace without a length lands whole where its packet does.
    ///
    /// Fails for a time past what a file counts
    pub(super) fn packet<'a>(
        &'a mut self,
        packet: &Packet<'a>,
    ) -> Result<Option<Packet<'a>>, String> {
        let sync = self.sync;
        let source_time = nanos_of(packet.time);
        let frames = packet.frames.count();
        let lasts = packet.duration.map(nanos_of);
        let of_a_frame = lasts.map_or(0, |lasts| lasts / (frames.max(1) as i128));

        // how far the lace's frame `frame` lies from the lace's start
        let opus_apart = self.opus && lasts.is_none();
        let offset = |frame: usize| match opus_apart {
            true => packet.frames.iter().take(frame).map(opus_nanos).sum(),
            false => frame as i128 * of_a_frame,
        };
        // the first frame that lands at 0 or later
        let lands_at = |frame: usize| synced_nanos(sync, source_time + offset(frame));
        let Some(first) = (0..frames).find(|frame| lands_at(*frame) >= 0) else {
            return Ok(None);
        };

        let time = lands_at(first);
        let kept = (frames - first) as i128;
        let lasts = lasts.map(|lasts| match first {
            0 => stretched_nanos(sync, lasts),
            _ => stretched_nanos(sync, of_a_frame * kept),
        });
        let too_late = || "a synced time lies past what a file counts".to_owned();

        let mut synced = *packet;
        synced.time = lasting(time).ok_or_else(too_late)?;
        synced.duration = match lasts {
            Some(lasts) => Some(lasting(lasts).ok_or_else(too_late)?),
            None => None,
        };
        if first > 0 {
            synced.frames = packet.frames.without_first(first);
        }
        let stretched = synced.duration.zip(synced.frames.only());
        if let (Some(picture), Some((lasts, frame))) = (&mut self.picture, stretched) {
            picture.clear();
            picture.extend_from_slice(frame);
            set_stop_delay(picture, u64::try_from(lasts.as_nanos()).unwrap_or(u64::MAX));
            synced.frames = Frames::one(picture);
        }

        // a ReferenceBlock counts from its packet's time to another
        // block's, and both moved
        let moves_references = sync.stretch.is_some() || first > 0;
        if moves_references && !packet.references.is_empty() {
            self.references.clear();
            for reference in packet.references {
                let named = synced_nanos(sync, source_time + i128::from(*reference));
                let from_here = i64::try_from(named - time).map_err(|_| too_late())?;
                self.references.push(from_here);
            }
            synced.references = &self.references;
        }

        Ok(Some(synced))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::Rational;

    fn shift(shift_ms: i64) -> TrackSync {
        TrackSync {
            shift_ms,
            stretch: None,
        }
    }

    fn stretch(shift_ms: i64, num: i64, den: i64) -> TrackSync {
        TrackSync {
            shift_ms,
            stretch: Some(Rational { num, den }),
        }
    }

    fn ms(millis: u64) -> Duration {
        Duration::from_millis(millis)
    }

    /// The time and the length the output has of a packet at `time` that
    /// lasts `lasts`, both in nanoseconds
    fn placed(
        sync: TrackSync,
        time: Duration,
        lasts: Option<Duration>,
    ) -> Option<(u128, Option<u128>)> {
        let mut packet = Packet::new(time, b"frame");
        packet.duration = lasts;
        let mut synced = SyncedPackets::new(sync);
        let moved = synced.packet(&packet).unwrap()?;

        Some((moved.time.as_nanos(), moved.duration.map(|d| d.as_nanos())))
    }

    /// The rule is mkvmerge's `--sync d,o/p`: a time becomes `o/p` times
    /// itself, cut to a whole nanosecond, plus `d` milliseconds, and a
    /// length becomes `o/p` times itself. A stretch of 25/23.976 puts a
    /// cue of a 25 fps release where the 23.976 fps picture shows it
    #[test]
    fn a_time_is_stretched_then_shifted_and_a_length_is_stretched() {
        assert_eq!(
            placed(shift(250), ms(1000), Some(ms(40))),
            Some((1_250_000_000, Some(40_000_000)))
        );
        assert_eq!(
            placed(shift(-250), ms(1000), None),
            Some((750_000_000, None))
        );

        // 1 s * 25000/23976 = 1.042709376042709... s, and 2 s of length
        // twice that
        let pal = stretch(-100, 25_000, 23_976);
        assert_eq!(
            placed(pal, ms(1000), Some(ms(2000))),
            Some((942_709_376, Some(2_085_418_752)))
        );
    }

    /// A packet that lands before 0 is left out, and one that lands at 0
    /// stays. mkvmerge drops each such frame by itself, a keyframe too
    #[test]
    fn a_packet_that_lands_before_0_is_left_out() {
        assert_eq!(placed(shift(-1000), ms(999), Some(ms(40))), None);
        assert_eq!(
            placed(shift(-1000), ms(1000), Some(ms(40))),
            Some((0, Some(40_000_000)))
        );
    }

    /// The frames of a lace lie a frame's length apart. Those that land
    /// before 0 go, and the rest are a packet at the first kept frame's
    /// time that lasts as long as they do
    #[test]
    fn a_lace_that_crosses_0_keeps_its_frames_from_0_on() {
        let ranges = [0..1, 1..2, 2..3, 3..4];
        let mut lace = Packet::new(ms(100), b"");
        lace.frames = Frames::laced(b"abcd", &ranges);
        lace.duration = Some(ms(128));
        lace.keyframe = true;

        // the frames land at -50, -18, 14 and 46 ms
        let mut synced = SyncedPackets::new(shift(-150));
        let kept = synced.packet(&lace).unwrap().unwrap();
        assert_eq!((kept.time, kept.duration), (ms(14), Some(ms(64))));
        let frames: Vec<&[u8]> = kept.frames.iter().collect();
        assert_eq!(frames, [b"c", b"d"]);
        assert!(kept.keyframe);

        let mut synced = SyncedPackets::new(shift(-300));
        assert!(synced.packet(&lace).unwrap().is_none());

        // without a length every frame lies at the packet's time
        lace.duration = None;
        let mut synced = SyncedPackets::new(shift(-150));
        assert!(synced.packet(&lace).unwrap().is_none());
        let mut synced = SyncedPackets::new(shift(-100));
        let whole = synced.packet(&lace).unwrap().unwrap();
        assert_eq!((whole.time, whole.frames.count()), (ms(0), 4));
    }

    /// The frames of an Opus lace that states no length lie apart by the
    /// length each frame's TOC byte states (RFC 6716, 3.1). Those that
    /// land before 0 go, and the rest are a packet at the first kept
    /// frame's time. Here each frame is one CELT frame of 20 ms
    #[test]
    fn an_opus_lace_without_a_length_crosses_0_frame_by_frame() {
        // TOC configuration 19 is CELT of 20 ms, and code 0 one frame
        let frame = [19 << 3, 0xAA];
        let lace_data = [frame, frame, frame, frame].concat();
        let ranges = [0..2, 2..4, 4..6, 6..8];
        let mut lace = Packet::new(ms(100), b"");
        lace.frames = Frames::laced(&lace_data, &ranges);

        // the frames land at -50, -30, -10 and 10 ms
        let mut synced = SyncedPackets::of_opus(shift(-150));
        let kept = synced.packet(&lace).unwrap().unwrap();
        assert_eq!((kept.time, kept.duration), (ms(10), None));
        assert_eq!(kept.frames.count(), 1);

        // they land at -10, 10, 30 and 50 ms
        let mut synced = SyncedPackets::of_opus(shift(-110));
        let kept = synced.packet(&lace).unwrap().unwrap();
        assert_eq!((kept.time, kept.frames.count()), (ms(10), 3));

        let mut synced = SyncedPackets::of_opus(shift(-200));
        assert!(synced.packet(&lace).unwrap().is_none());
    }

    /// A ReferenceBlock counts from its packet's time. Under a shift alone
    /// it stays as it is. Under a stretch the block it names moved by
    /// another amount than its packet
    #[test]
    fn a_reference_follows_the_block_it_names() {
        let references = [-40_000_000i64];
        let mut packet = Packet::new(ms(1000), b"frame");
        packet.references = &references;

        let mut shifted = SyncedPackets::new(shift(500));
        let moved = shifted.packet(&packet).unwrap().unwrap();
        assert_eq!(moved.references, references);

        let mut doubled = SyncedPackets::new(stretch(0, 2, 1));
        let moved = doubled.packet(&packet).unwrap().unwrap();
        assert_eq!(moved.references, [-80_000_000]);
    }

    /// A lace that loses its first frames to a shift starts at a later
    /// time, and its ReferenceBlock counts from there to the block it
    /// names, which moved by the shift alone
    #[test]
    fn a_reference_of_a_lace_that_is_cut_counts_from_its_new_start() {
        let ranges = [0..1, 1..2, 2..3, 3..4];
        let references = [-128_000_000i64];
        let mut lace = Packet::new(ms(100), b"");
        lace.frames = Frames::laced(b"abcd", &ranges);
        lace.duration = Some(ms(128));
        lace.references = &references;

        // the lace starts at 14 ms, its third frame. The block it names
        // lay at -28 ms and lies at -178 ms
        let mut synced = SyncedPackets::new(shift(-150));
        let kept = synced.packet(&lace).unwrap().unwrap();
        assert_eq!(kept.time, ms(14));
        assert_eq!(kept.references, [-192_000_000]);
    }

    /// A VobSub picture says in itself when it stops showing. A stretch
    /// makes its packet last another time, and the picture then stops with
    /// its packet. Any other track's frames stay as they are
    #[test]
    fn a_stretched_vobsub_picture_stops_with_its_packet() {
        // an SPU whose second control sequence stops the display after 175
        // units of 1024/90000 s, 1991.1 ms
        let picture = [
            0x00, 0x10, 0x00, 0x04, 0x00, 0x00, 0x00, 0x0A, 0x01, 0xFF, 0x00, 0xAF, 0x00, 0x0A,
            0x02, 0xFF,
        ];
        let mut packet = Packet::new(ms(1000), &picture);
        packet.duration = Some(ms(1991));

        let mut doubled = SyncedPackets::of_vobsub(stretch(0, 2, 1));
        let moved = doubled.packet(&packet).unwrap().unwrap();
        assert_eq!(moved.duration, Some(ms(3982)));
        // 3982 ms are 349 whole units
        let stretched = moved.frames.only().unwrap();
        assert_eq!(stretched[10..12], [0x01, 0x5D]);
        assert_eq!(
            (&stretched[..10], &stretched[12..]),
            (&picture[..10], &picture[12..])
        );

        let mut shifted = SyncedPackets::of_vobsub(shift(500));
        let moved = shifted.packet(&packet).unwrap().unwrap();
        assert_eq!(moved.frames.only(), Some(&picture[..]));
        let mut of_text = SyncedPackets::new(stretch(0, 2, 1));
        let moved = of_text.packet(&packet).unwrap().unwrap();
        assert_eq!(moved.frames.only(), Some(&picture[..]));
    }
}
