use std::collections::BTreeMap;
use std::panic::{self, AssertUnwindSafe};
use std::sync::mpsc::SyncSender;
use std::sync::{Mutex, MutexGuard, PoisonError};

use dolby_vision::rpu::dovi_rpu::DoviRpu;
use hevc_parser::hevc::{NAL_RASL_N, NAL_RASL_R, NAL_UNSPEC62, NAL_UNSPEC63, NALUnit};

use crate::dovi::{Failure, Nal, START_CODE, Source, StreamBuf};
use crate::raw_frames::{DecodedTrack, FirstLeading};

/// How many bytes the header of a type 63 unit takes. The EL's own unit
/// follows it
const EL_WRAPPER_LEN: usize = 2;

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

/// Reads the EL and the RPUs of the profile 7 Matroska track `track`.
/// Each frame's EL units go on `el` as the next bytes of a bare HEVC
/// stream. Each frame's RPU goes into `rpus` under the frame's time. A
/// decoder leaves out the RASL pictures of a CRA or BLA picture that
/// starts the track. Their RPUs are left out too. It fails for a frame
/// without an RPU, for an RPU that cannot be read, and once the receiver
/// of `el` is dropped
pub(crate) fn read_el_and_rpus(
    track: &DecodedTrack,
    el: &SyncSender<StreamBuf>,
    rpus: &RpusByTime,
) -> Result<(), Failure> {
    let mut source = Source::open(track.input, track.track)?;
    let tick = source.timestamp_scale();
    let mut first_leading = FirstLeading::default();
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
        let rpu = rpu.ok_or_else(|| {
            let missing = format!(
                "the frame of {} at {} carries no RPU",
                track.name, block.timestamp
            );
            Failure::Stream(missing)
        })?;
        if !left_out {
            rpus.add(block.timestamp * tick, rpu);
        }
        if !el_units.is_empty() && el.send(el_units).is_err() {
            let stopped = format!("the decode of the EL of {} stopped", track.name);
            return Err(Failure::Stream(stopped));
        }
    }

    Ok(())
}

/// The type of the unit `nal`. `None` for an empty unit
fn nal_type(nal: Nal) -> Option<u8> {
    nal.first().map(|header| header >> 1)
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
