use std::collections::BTreeMap;
use std::panic::{self, AssertUnwindSafe};
use std::sync::mpsc::SyncSender;
use std::sync::{Mutex, MutexGuard, PoisonError};

use dolby_vision::rpu::dovi_rpu::DoviRpu;
use hevc_parser::hevc::{NAL_RASL_N, NAL_RASL_R, NAL_UNSPEC62, NAL_UNSPEC63, NALUnit};

use crate::dovi::{
    BlocksBeforeZero, Failure, Mp4Movie, Nal, START_CODE, Source, StreamBuf, StreamFormat, nal_type,
};
use crate::raw_frames::{DecodedTrack, FirstLeading};

/// How many bytes the header of a type 63 unit takes. The EL's own unit
/// follows it
const EL_WRAPPER_LEN: usize = 2;

/// `vdr_rpu_id` lies in [0, 15] (5.3)
const RPU_IDS: usize = 16;

/// The RPUs of a profile 7 track, by the time of their frame in
/// nanoseconds
#[derive(Default)]
pub(crate) struct RpusByTime {
    pending: Mutex<BTreeMap<u64, DoviRpu>>,
}

impl RpusByTime {
    fn add(&self, time: u64, rpu: DoviRpu) {
        self.locked().insert(time, rpu);
    }

    /// The earliest frame whose RPU was not taken yet: its time and its
    /// RPU. A decoder hands back a frame only after every frame before it
    /// in display order was fed to it. The reader adds a frame's RPU before
    /// it feeds the frame's EL. So the RPU of each frame the EL decode
    /// hands back is here
    pub(crate) fn take_earliest(&self) -> Option<(u64, DoviRpu)> {
        self.locked().pop_first()
    }

    /// How many RPUs were not taken
    pub(crate) fn untaken(&self) -> usize {
        self.locked().len()
    }

    /// The RPUs, also after a thread panicked with the lock held
    fn locked(&self) -> MutexGuard<'_, BTreeMap<u64, DoviRpu>> {
        self.pending.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Reads the EL and the RPUs of the profile 7 track `track`, of a Matroska
/// or an MP4 file. Each frame's EL units go on `el` as the next bytes of a
/// bare HEVC stream. Each frame's RPU goes into `rpus` under the frame's
/// time, as `with_earlier_mapping` gives it. A decoder leaves out the RASL
/// pictures of a CRA or BLA picture that starts the track. Their RPUs are
/// left out too. A frame without an RPU gets a copy of the RPU of the
/// frame before it in decode order. The carry of the bake's RPUs warns of
/// them. It fails for a first frame without an RPU, for a frame without an
/// EL, for an RPU that cannot be read or that takes a mapping no RPU set,
/// and once the receiver of `el` is dropped.
///
/// An MP4 track's blocks are timed by its edit list, then moved by
/// `moved_nanos`. The read fails at a block that move leaves before 0. The
/// track's `hvcE` gives the EL the parameter sets it lacks
pub(crate) fn read_el_and_rpus(
    track: &DecodedTrack,
    moved_nanos: i64,
    el: &SyncSender<StreamBuf>,
    rpus: &RpusByTime,
) -> Result<(), Failure> {
    // the reads of an MP4 track borrow its movie
    let movie = match track.format {
        StreamFormat::Mp4 => Some(Mp4Movie::open(track.input)?),
        StreamFormat::Matroska | StreamFormat::Raw | StreamFormat::Ivf => None,
    };
    let mut source = match &movie {
        Some(movie) => movie.hevc_source(track.track, moved_nanos, BlocksBeforeZero::Fail)?,
        None => Source::open(track.input, track.track)?,
    };
    let tick = source.timestamp_scale();
    let mut first_leading = FirstLeading::default();
    let mut mapped_by = Default::default();
    let mut previous: Option<DoviRpu> = None;
    while let Some(block) = source.next()? {
        let mut el_units = StreamBuf::new();
        let mut rpu = None;
        for nal in &block.nals {
            match nal_type(nal) {
                Some(NAL_UNSPEC62) => rpu = Some(read_rpu(nal, track.name, block.timestamp)?),
                Some(NAL_UNSPEC63) if nal.len() > EL_WRAPPER_LEN => {
                    el_units.extend(START_CODE);
                    el_units.extend_from_slice(&nal[EL_WRAPPER_LEN..]);
                }
                _ => {}
            }
        }

        let first_slice_type = (block.nals.iter())
            .find_map(|nal| nal_type(nal).filter(|&kind| NALUnit::is_type_slice(kind)));
        if let Some(kind) = first_slice_type {
            first_leading = first_leading.after_picture(kind);
        }
        let left_out = first_leading == FirstLeading::Among
            && matches!(first_slice_type, Some(NAL_RASL_N | NAL_RASL_R));
        let rpu = match (rpu, &previous) {
            (Some(rpu), _) => rpu,
            (None, Some(previous)) => previous.clone(),
            (None, None) => {
                let missing = format!(
                    "the first frame of {} carries no RPU, at {}",
                    track.name,
                    at(block.timestamp * tick)
                );
                return Err(Failure::Stream(missing));
            }
        };
        previous = Some(rpu.clone());
        // the EL decode would pair each later frame with the next one's EL
        if el_units.is_empty() {
            let missing = format!(
                "the frame of {} at {} carries no EL, so the bake cannot compose it. An encode of the base layer alone can",
                track.name,
                at(block.timestamp * tick)
            );
            return Err(Failure::Stream(missing));
        }

        if !left_out {
            let rpu = with_earlier_mapping(rpu, &mut mapped_by, track.name, block.timestamp)?;
            rpus.add(block.timestamp * tick, rpu);
        }
        if el.send(el_units).is_err() {
            let stopped = format!("the decode of the EL of {} stopped", track.name);
            return Err(Failure::Stream(stopped));
        }
    }

    Ok(())
}

/// `0:02:00`, a frame's time in nanoseconds as a viewer reads it
fn at(nanos: u64) -> String {
    crate::probe::display::format_duration(nanos as f64 / 1e9)
}

/// `rpu`, or the RPU whose mapping it takes. An RPU with
/// `use_prev_vdr_rpu_flag` takes the mapping of the RPU that last set its
/// `prev_vdr_rpu_id` in decode order, as a decoder does. It keeps its own
/// residual flags. `mapped_by` holds the RPU that last set each id. `rpu`
/// goes into `mapped_by` when it sets an id. It fails for an id that no
/// earlier RPU set. `rpu` is of the frame of the track `name` at
/// `timestamp`
fn with_earlier_mapping(
    rpu: DoviRpu,
    mapped_by: &mut [Option<DoviRpu>; RPU_IDS],
    name: &str,
    timestamp: u64,
) -> Result<DoviRpu, Failure> {
    let header = &rpu.header;
    if !header.use_prev_vdr_rpu_flag {
        if let Some(mapping) = &rpu.rpu_data_mapping {
            mapped_by[mapping.vdr_rpu_id as usize % RPU_IDS] = Some(rpu.clone());
        }

        return Ok(rpu);
    }

    let id = header.prev_vdr_rpu_id;
    let Some(earlier) = &mapped_by[id as usize % RPU_IDS] else {
        return Err(Failure::Stream(format!(
            "the RPU of the frame of {name} at {timestamp} takes the mapping of id {id}, which \
             no earlier RPU set"
        )));
    };
    let mut taken = earlier.clone();
    taken.header.disable_residual_flag = header.disable_residual_flag;
    taken.header.el_spatial_resampling_filter_flag = header.el_spatial_resampling_filter_flag;

    Ok(taken)
}

/// The RPU of the type 62 unit `nal`, in the frame of the track `name` at
/// `timestamp`
fn read_rpu(nal: Nal, name: &str, timestamp: u64) -> Result<DoviRpu, Failure> {
    // the crate panics on a few fields it does not read
    let parsed = panic::catch_unwind(AssertUnwindSafe(|| DoviRpu::parse_unspec62_nalu(nal)));
    match parsed {
        Ok(Ok(rpu)) => Ok(rpu),
        Ok(Err(e)) => Err(Failure::Stream(format!(
            "the RPU of the frame of {name} at {timestamp} cannot be read: {e}"
        ))),
        Err(_) => Err(Failure::Stream(format!(
            "the RPU of the frame of {name} at {timestamp} holds what the dolby_vision crate \
             cannot read"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use dolby_vision::rpu::rpu_data_mapping::RpuDataMapping;

    use super::*;
    use crate::dovi::StreamFormat;
    use crate::spec::VideoCodec;
    use crate::testing::{Unit, matroska_hevc_timed, rpu_nal};

    const IDR: Nal = &[0x26, 0x01, 0xAF];
    const TRAIL: Nal = &[0x02, 0x01, 0xD0];
    const EL: Nal = &[0x7E, 0x01, 0xAA];

    /// An RPU that sets the mapping of `id`. The mapping carries `tag`, which
    /// tells it apart
    fn rpu_setting_mapping(id: u64, tag: u64) -> DoviRpu {
        let mut rpu = DoviRpu::default();
        rpu.rpu_data_mapping = Some(RpuDataMapping {
            vdr_rpu_id: id,
            num_x_partitions_minus1: tag,
            ..RpuDataMapping::default()
        });

        rpu
    }

    /// The tag of the mapping `rpu` gives its frame
    fn mapping_tag(rpu: &DoviRpu) -> Option<u64> {
        let mapping = rpu.rpu_data_mapping.as_ref()?;
        Some(mapping.num_x_partitions_minus1)
    }

    #[test]
    fn an_rpu_takes_the_mapping_its_id_last_had_in_decode_order() {
        let mut reusing = DoviRpu::default();
        reusing.header.use_prev_vdr_rpu_flag = true;
        reusing.header.prev_vdr_rpu_id = 3;
        reusing.header.disable_residual_flag = true;
        let mut mapped_by = Default::default();
        let mut take = |rpu| with_earlier_mapping(rpu, &mut mapped_by, "video #0", 0);

        // no RPU set id 3 yet
        let unset = take(reusing.clone());
        assert!(matches!(unset, Err(Failure::Stream(_))));

        // in decode order: id 3 set, then set again, then reused. Shown in
        // display order, the reusing frame comes between the two
        for rpu in [rpu_setting_mapping(3, 1), rpu_setting_mapping(3, 2)] {
            take(rpu).unwrap();
        }
        let taken = take(reusing).unwrap();
        assert_eq!(mapping_tag(&taken), Some(2));
        assert!(!taken.header.use_prev_vdr_rpu_flag);
        assert!(taken.header.disable_residual_flag, "the frame's own flag");
    }

    #[test]
    fn a_frame_without_an_rpu_gets_the_rpu_before_it() {
        let dir = tempfile::tempdir().unwrap();
        let rpu = rpu_nal("transformers");
        let blocks: &[(i16, Unit)] = &[
            (0, &[IDR, &rpu, EL]),
            (40, &[TRAIL, &rpu, EL]),
            (80, &[TRAIL, EL]),
        ];
        let path = dir.path().join("in.mkv");
        std::fs::write(&path, matroska_hevc_timed(&[], blocks)).unwrap();
        let track = DecodedTrack {
            input: &path,
            format: StreamFormat::Matroska,
            codec: VideoCodec::Hevc,
            track: None,
            name: "video #0",
            uncropped: true,
            size: None,
        };

        let (sender, units) = mpsc::sync_channel(blocks.len());
        let rpus = RpusByTime::default();
        read_el_and_rpus(&track, 0, &sender, &rpus).unwrap();
        assert_eq!(units.try_iter().count(), 3);
        assert_eq!(rpus.untaken(), 3, "the last frame has the copy");
    }

    #[test]
    fn the_read_fails_at_a_frame_without_an_el() {
        let dir = tempfile::tempdir().unwrap();
        let rpu = rpu_nal("transformers");
        let blocks: &[(i16, Unit)] = &[
            (0, &[IDR, &rpu, EL]),
            (40, &[TRAIL, &rpu]),
            (80, &[TRAIL, &rpu, EL]),
        ];
        let path = dir.path().join("in.mkv");
        std::fs::write(&path, matroska_hevc_timed(&[], blocks)).unwrap();
        let track = DecodedTrack {
            input: &path,
            format: StreamFormat::Matroska,
            codec: VideoCodec::Hevc,
            track: None,
            name: "video #0",
            uncropped: true,
            size: None,
        };

        let (sender, units) = mpsc::sync_channel(blocks.len());
        let rpus = RpusByTime::default();
        let failure = read_el_and_rpus(&track, 0, &sender, &rpus).unwrap_err();
        let Failure::Stream(message) = failure else {
            panic!("a stream failure");
        };
        assert!(
            message.starts_with("the frame of video #0 at 0:00:00 carries no EL"),
            "{message}"
        );
        assert_eq!(units.try_iter().count(), 1, "the first frame's EL");
        assert_eq!(rpus.untaken(), 1, "the first frame's RPU");
    }
}
