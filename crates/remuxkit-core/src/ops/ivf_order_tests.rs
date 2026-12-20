//! An IVF file with a frame on which remuxkit's IVF reader fails for its
//! time: one before the time of the frame ahead of it, or at that time
//! where both show a picture. The probe finds such a frame, the plan keeps
//! the file from the reader, and the probe and the reader agree on every
//! file. A frame of VP8 that shows no picture at the time of the frame
//! after it is written

use std::path::Path;
use std::sync::atomic::AtomicBool;

use super::graph::anchor;
use super::{Step, compile};
use crate::mux::MuxError;
use crate::probe::{self, MediaInfo};
use crate::spec::RemuxSpec;
use crate::testing::av1::{av1_units, plain_av1_ivf};
use crate::testing::{
    self, AV1_PATTERN_SIZE, VP9_8_BIT_420, dev_tools, plan_context, vp8_inter_frame, vp8_key_frame,
    vp9_inter_frame, vp9_key_frame, vp9_superframe, vpx_ivf,
};

/// The mux of the plan of the plain remux of the file of `probe`, at
/// `path`, into `out.mkv` in `dir`. `None` where the plan has no step of
/// the muxer
fn mux_of(probe: &MediaInfo, path: &Path, dir: &Path) -> Option<Box<crate::mux::Mux>> {
    let spec = RemuxSpec::keeping_all(probe, path, dir.join("out.mkv"));
    let graph = compile(&spec, &plan_context(probe), anchor(&spec)).ok()?;
    let order = graph.order().unwrap();

    order.into_iter().find_map(|ix| match &graph[ix].step {
        Step::Mux(mux) => Some(mux.clone()),
        _ => None,
    })
}

/// What the probe finds of the IVF file `path`, and the failure of
/// remuxkit's IVF reader on it where the gate would let it through. The
/// plan of the probe as it is reads the file with the reader where the
/// probe found no frame out of order, and never where it found one
async fn probe_and_reader(path: &Path, dir: &Path) -> (Option<u64>, Option<String>) {
    let probe = probe::probe_with(&dev_tools(), path).await.unwrap();
    let found = probe.container.ivf_frame_out_of_order;
    let read_by_the_muxer = mux_of(&probe, path, dir).is_some();
    assert_eq!(read_by_the_muxer, found.is_none(), "{found:?}");

    let mut let_through = probe;
    let_through.container.ivf_frame_out_of_order = None;
    let mux = mux_of(&let_through, path, dir).expect("the reader's mux");
    let ran = crate::mux::mux(
        &mux,
        &testing::ffmpeg(),
        &mut |_| {},
        &AtomicBool::new(false),
    );
    let failure = match ran {
        Ok(_) => None,
        Err(MuxError::Failed(reason)) => Some(reason),
        Err(other) => panic!("{other:?}"),
    };

    (found, failure)
}

/// Asserts that the reader fails on frame `place` of its file where the
/// probe found it, and writes the file where the probe found none
fn assert_agree(case: &str, (found, failure): (Option<u64>, Option<String>), place: Option<u64>) {
    assert_eq!(found, place, "{case}");
    match place {
        Some(place) => {
            let failure = failure.unwrap_or_default();
            let expected = format!(
                "frame {place} of the IVF file is not later than the one \
                                    before"
            );
            assert_eq!(failure, expected, "{case}");
        }
        None => assert_eq!(failure, None, "{case}"),
    }
}

/// The 48 units of libsvtav1's AV1 test pattern, at `steps` of a header of
/// `rate`: two frames at one time, and a frame before the frame ahead of
/// it. The probe finds each frame the reader fails on. A header of
/// 2 * 10^9 steps a second gives frames one step apart, and the probe
/// takes its rate for the frames' rate. The reader then counts a step as 0
/// whole nanoseconds, and the second frame lies at the time of the first
#[tokio::test]
async fn the_probe_finds_each_frame_of_av1_the_reader_fails_on_for_its_time() {
    let dir = tempfile::tempdir().unwrap();
    let units = av1_units(&plain_av1_ivf(&testing::ffmpeg(), dir.path()));
    let path = dir.path().join("in.ivf");
    let probe_and_reader_of = async |rate: (u32, u32), steps: &[u64]| {
        let frames: Vec<(u64, Vec<u8>)> = steps.iter().copied().zip(units.clone()).collect();
        std::fs::write(&path, vpx_ivf(b"AV01", AV1_PATTERN_SIZE, rate, &frames)).unwrap();
        probe_and_reader(&path, dir.path()).await
    };
    let film = (24000, 1001);
    let in_order: Vec<u64> = (0..48).collect();

    assert_agree("in order", probe_and_reader_of(film, &in_order).await, None);
    let mut tie = in_order.clone();
    tie[10] = 9;
    assert_agree("tie", probe_and_reader_of(film, &tie).await, Some(11));
    let mut back = in_order;
    back[20] = 18;
    assert_agree("back", probe_and_reader_of(film, &back).await, Some(21));
    let half_nanos = (2_000_000_000, 1);
    let whole_nanos = probe_and_reader_of(half_nanos, &[0, 1, 2]).await;
    assert_agree("half nanoseconds", whole_nanos, Some(2));
}

/// Two frames of VP8 or VP9 at one time are written where one of them
/// shows no picture, and are found where both show one. A VP9 superframe
/// shows one where a frame of it does. A frame before the frame ahead of
/// it is found
#[tokio::test]
async fn the_probe_and_the_reader_agree_on_the_ties_of_vp8_and_vp9() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("in.ivf");
    let probe_and_reader_of = async |fourcc: &[u8; 4], frames: &[(u64, Vec<u8>)]| {
        std::fs::write(&path, vpx_ivf(fourcc, (64, 48), (30, 1), frames)).unwrap();
        probe_and_reader(&path, dir.path()).await
    };
    let vp8_key = vp8_key_frame((64, 48));
    let (hidden, shown) = (vp8_inter_frame(false), vp8_inter_frame(true));
    let hidden_ahead = [
        (0, vp8_key.clone()),
        (1, hidden.clone()),
        (1, shown.clone()),
        (2, shown.clone()),
    ];
    let both_shown = [(0, vp8_key.clone()), (1, shown.clone()), (1, shown.clone())];
    let back = [(0, vp8_key), (2, shown.clone()), (1, hidden)];
    let result = probe_and_reader_of(b"VP80", &hidden_ahead).await;
    assert_agree("VP8 hidden ahead", result, None);
    let result = probe_and_reader_of(b"VP80", &both_shown).await;
    assert_agree("VP8 both shown", result, Some(3));
    assert_agree(
        "VP8 back",
        probe_and_reader_of(b"VP80", &back).await,
        Some(3),
    );

    let vp9_key = vp9_key_frame(VP9_8_BIT_420, (64, 48));
    let superframe = vp9_superframe(&[vp9_inter_frame(0, false), vp9_inter_frame(0, true)]);
    let shown = vp9_inter_frame(0, true);
    let hidden_alone = [
        (0, vp9_key.clone()),
        (1, vp9_inter_frame(0, false)),
        (1, shown.clone()),
    ];
    let superframe_tie = [(0, vp9_key.clone()), (1, superframe), (1, shown.clone())];
    let back = [(0, vp9_key), (2, shown.clone()), (1, shown)];
    let result = probe_and_reader_of(b"VP90", &hidden_alone).await;
    assert_agree("VP9 hidden alone", result, None);
    let result = probe_and_reader_of(b"VP90", &superframe_tie).await;
    assert_agree("VP9 superframe", result, Some(3));
    assert_agree(
        "VP9 back",
        probe_and_reader_of(b"VP90", &back).await,
        Some(3),
    );
}
