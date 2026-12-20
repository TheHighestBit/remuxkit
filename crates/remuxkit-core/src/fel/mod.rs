pub(crate) mod bake;
#[cfg(test)]
pub(crate) mod compose_track_tests;
pub(crate) mod frame_times;
#[cfg(test)]
mod frame_times_tests;
mod layers;
mod mapping;
mod residual;

use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::thread;

use dolby_vision::rpu::rpu_data_header::RpuDataHeader;
use dolby_vision::rpu::rpu_data_mapping::RpuDataMapping;
use fearless_simd::{Level, Simd, dispatch};
use rayon::prelude::*;
use rayon::{ThreadPool, ThreadPoolBuilder};

use layers::{RpusByTime, read_el_and_rpus};
use mapping::{
    BL_BIT_DEPTH, BlMapping, ChromaComponent, HDR_BIT_DEPTH, MAPPED_BIT_DEPTH, PictureComponent,
    downsampled_luma_row,
};
use residual::{ElDequantization, ElPlane, upsampled_el_row};

use crate::backends::ffmpeg::HardwareDecoding;
use crate::dovi::{Failure, StreamBuf, StreamFormat};
use crate::raw_frames::{self, DecodeFailure, DecodedTrack};
use crate::tools::ToolProgram;

/// How many bands of rows a frame is composed in. The workers take a band
/// at a time
const BAND_COUNT: usize = 32;

/// The bits a BL code keeps of its two bytes. Dropping the top six keeps
/// the code inside a mapping's table
const BL_CODE_MASK: u16 = (1 << BL_BIT_DEPTH) - 1;

/// The largest sample of the composed picture
const COMPOSED_MAX: i32 = (1 << HDR_BIT_DEPTH) - 1;

/// The shift from a sum of the mapped BL and the residual to a composed
/// sample (5.4.3.3). The sum has the mapped bit depth
const COMPOSED_SHIFT: u32 = MAPPED_BIT_DEPTH - HDR_BIT_DEPTH;

/// The most decoded frames of a layer that wait for the composer
const FRAMES_IN_FLIGHT: usize = 3;

/// The most frames' EL units that wait to be fed to the EL's decode
const EL_UNITS_IN_FLIGHT: usize = 64;

/// What receives each composed frame, with its time in nanoseconds
pub(crate) type ReceiveComposedFrame<'a> = dyn FnMut(u64, &[u8]) -> Result<(), Failure> + 'a;

/// What composing a track counted
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ComposedTrack {
    /// How many frames were composed
    pub(crate) frames: u64,
    /// How many frames each decode left out at the start. They are the RASL
    /// pictures of the CRA or BLA picture that starts the track
    pub(crate) leading: u64,
    /// The warnings of the decode errors ffmpeg concealed. The BL's come
    /// before the EL's
    pub(crate) concealed: Vec<String>,
    /// Whether a decode left the hardware decoder for ffmpeg's software
    /// decoder
    pub(crate) software_fallback: bool,
    /// What the read of a Matroska source met and went on from. The read of
    /// the BL's feed is the one that warns. The reader of the EL and the
    /// RPUs reads the same track
    pub(crate) read_warnings: Vec<String>,
}

/// Why the composer's loop stopped short
enum ComposeFailure {
    /// The BL's frames ended before the EL's
    BlEnded,
    /// The EL's frames ended before the BL's
    ElEnded,
    /// The RPUs ran out before the frames
    RpusEnded,
    Failed(Failure),
}

/// Composes profile 7 frames: each BL frame with its EL frame, by its RPU,
/// into one 12-bit frame (5.4). A frame is 4:2:0. Its planes come one after
/// another. Each sample is two bytes, little-endian. The BL and the
/// composed frame have the composer's width and height. Both are even, as
/// in every 4:2:0 frame of a disc
pub(crate) struct Composer {
    width: usize,
    height: usize,
    band_count: usize,
    workers: ThreadPool,
    /// The CPU's best SIMD level
    level: Level,
}

/// How one RPU composes a frame
#[derive(Debug, Clone)]
struct Composition {
    mapping: BlMapping,
    /// `None` when the RPU carries no NLQ. An RPU that leaves the residual
    /// out carries none
    dequantization: Option<ElDequantization>,
}

/// What one frame's bands share
struct Frame<'a> {
    width: usize,
    /// The BL's luma, Cb and Cr planes
    bl_planes: [&'a [u8]; 3],
    mapping: &'a BlMapping,
    /// `None` when the frame leaves the residual out
    residual: Option<Residual<'a>>,
}

/// The EL of a frame that keeps the residual, and its dequantization
struct Residual<'a> {
    dequantization: &'a ElDequantization,
    /// The EL's luma, Cb and Cr
    planes: [ElPlane<'a>; 3],
    /// Whether the EL is half the BL's width and height, and so upsampled
    upsampled: bool,
}

/// One band's slices of the composed frame: its luma rows, and the Cb and
/// Cr rows beside them
struct BandOutput<'a> {
    luma: &'a mut [u8],
    cb: &'a mut [u8],
    cr: &'a mut [u8],
}

/// Composes the frames of the profile 7 track `track` (5.4). ffmpeg
/// decodes its BL and its EL, on `hardware` when it is set. The EL covers
/// the BL's whole coded picture, so `track` is decoded uncropped. The BL
/// decodes `width` by `height`. The RPUs come from the track. `frame`
/// receives each composed frame in display order with its time: 12-bit
/// 4:2:0, `width` by `height`. An MP4 track's frames take the times of its
/// blocks moved by `moved_nanos` (`read_el_and_rpus`). `progress` receives
/// the share of the source the BL's decode read. Once `cancel` is set, the
/// decodes stop. Only a track of a Matroska or an MP4 file is composed
#[expect(
    clippy::too_many_arguments,
    reason = "one caller, the bake, hands over all a compose needs"
)]
pub(crate) fn compose_track(
    ffmpeg: &ToolProgram,
    track: &DecodedTrack,
    moved_nanos: i64,
    (width, height): (usize, usize),
    hardware: Option<HardwareDecoding<'_>>,
    cancel: &AtomicBool,
    progress: &(dyn Fn(f32) + Sync),
    frame: &mut ReceiveComposedFrame,
) -> Result<ComposedTrack, DecodeFailure> {
    // TODO: a bare profile 7 stream
    if !matches!(track.format, StreamFormat::Matroska | StreamFormat::Mp4) {
        let bare = format!(
            "{} is a bare stream, only a track in Matroska or MP4 can be baked",
            track.name
        );
        return Err(Failure::Stream(bare).into());
    }

    let composer = Composer::new(width, height).map_err(Failure::Stream)?;
    let rpus = &RpusByTime::default();
    let el_name = &format!("the EL of {}", track.name);
    let (bl_sender, bl_frames) = mpsc::sync_channel(FRAMES_IN_FLIGHT);
    let (el_sender, el_frames) = mpsc::sync_channel(FRAMES_IN_FLIGHT);
    // the composer hands each frame's buffer back to its decode
    let (bl_handed_back, empty_bl_buffers) = mpsc::channel();
    let (el_handed_back, empty_el_buffers) = mpsc::channel();
    let (el_units_sender, el_units) = mpsc::sync_channel::<StreamBuf>(EL_UNITS_IN_FLIGHT);
    let bl_track = &DecodedTrack {
        size: Some((width, height)),
        ..*track
    };
    let (composed, bl, el, el_reader) = thread::scope(|scope| {
        let bl = scope.spawn(move || {
            let mut hand = |_: (usize, usize), bytes: &[u8]| {
                hand_over(&bl_sender, &empty_bl_buffers, |buffer| {
                    buffer.extend_from_slice(bytes)
                })
            };
            raw_frames::decode(ffmpeg, bl_track, &[], hardware, cancel, progress, &mut hand)
        });
        let el = scope.spawn(move || {
            let mut hand = |_: (usize, usize), bytes: &[u8]| {
                hand_over(&el_sender, &empty_el_buffers, |samples| {
                    samples.extend(little_endian_samples(bytes))
                })
            };
            raw_frames::decode_sent_stream(ffmpeg, el_name, el_units, hardware, cancel, &mut hand)
        });
        let el_reader =
            scope.spawn(move || read_el_and_rpus(track, moved_nanos, &el_units_sender, rpus));
        let composed = compose_frames(
            &composer,
            &bl_frames,
            &el_frames,
            &bl_handed_back,
            &el_handed_back,
            rpus,
            frame,
        );
        // the decodes stop once nothing takes their frames
        drop((bl_frames, el_frames));

        (
            composed,
            bl.join().expect("the BL's decode does not panic"),
            el.join().expect("the EL's decode does not panic"),
            el_reader.join().expect("the EL reader does not panic"),
        )
    });

    if cancel.load(Relaxed) {
        return Err(Failure::Cancelled.into());
    }

    let layers_differ = || -> DecodeFailure {
        let differ = format!(
            "the base and enhancement layers of {} have different frames",
            track.name
        );
        Failure::Stream(differ).into()
    };
    let unpaired = || -> DecodeFailure {
        let unpaired = format!("the frames and the RPUs of {} do not pair", track.name);
        Failure::Stream(unpaired).into()
    };
    // what stopped the composer's loop failed first. A decode that still
    // ran then failed at its next frame, since the composer no longer takes
    // its frames
    let frames = match composed {
        Ok(frames) => frames,
        Err(ComposeFailure::Failed(failure)) => return Err(failure.into()),
        Err(ComposeFailure::BlEnded) => {
            bl?;
            return Err(layers_differ());
        }
        // the EL's decode ends without an error once the reader stops
        // feeding it. A failed decode makes the reader fail too, so the
        // decode's own error comes first
        Err(ComposeFailure::ElEnded) => {
            el?;
            el_reader?;
            return Err(layers_differ());
        }
        Err(ComposeFailure::RpusEnded) => {
            el_reader?;
            return Err(unpaired());
        }
    };

    let (bl, el) = (bl?, el?);
    el_reader?;
    if bl.leading != el.leading || rpus.untaken() > 0 {
        return Err(unpaired());
    }

    Ok(ComposedTrack {
        frames,
        leading: bl.leading,
        concealed: bl.concealed.into_iter().chain(el.concealed).collect(),
        software_fallback: bl.software_fallback || el.software_fallback,
        read_warnings: bl.read_warnings,
    })
}

/// Hands a decoded frame to the composer on `sender`. `fill` writes the
/// frame into a cleared buffer. The buffer is one the composer handed back
/// on `empty`, or a new one when none has come back. At most
/// `FRAMES_IN_FLIGHT` + 2 buffers of a layer exist
fn hand_over<T>(
    sender: &SyncSender<Vec<T>>,
    empty: &Receiver<Vec<T>>,
    fill: impl FnOnce(&mut Vec<T>),
) -> Result<(), Failure> {
    let mut buffer = empty.try_recv().unwrap_or_default();
    buffer.clear();
    fill(&mut buffer);

    sender
        .send(buffer)
        .map_err(|_| Failure::Stream("the composer stopped".to_owned()))
}

/// Composes each BL frame of `bl_frames` with the EL frame of `el_frames`
/// beside it. Both come in display order. Each pair is composed by the
/// earliest RPU left in `rpus`. Hands each composed frame to `frame`, then
/// hands the pair's buffers back on `bl_handed_back` and `el_handed_back`.
/// Returns how many frames were composed
fn compose_frames(
    composer: &Composer,
    bl_frames: &Receiver<Vec<u8>>,
    el_frames: &Receiver<Vec<u16>>,
    bl_handed_back: &Sender<Vec<u8>>,
    el_handed_back: &Sender<Vec<u16>>,
    rpus: &RpusByTime,
    frame: &mut ReceiveComposedFrame,
) -> Result<u64, ComposeFailure> {
    let mut out = vec![0; composer.frame_len()];
    let mut count = 0;
    loop {
        let (bl, el) = match (bl_frames.recv(), el_frames.recv()) {
            (Ok(bl), Ok(el)) => (bl, el),
            (Err(_), Err(_)) => return Ok(count),
            (Err(_), Ok(_)) => return Err(ComposeFailure::BlEnded),
            (Ok(_), Err(_)) => return Err(ComposeFailure::ElEnded),
        };
        let (time, rpu) = rpus.take_earliest().ok_or(ComposeFailure::RpusEnded)?;
        let failed = |reason: String| ComposeFailure::Failed(Failure::Stream(reason));
        let mapping = (rpu.rpu_data_mapping.as_ref())
            .ok_or_else(|| failed("the RPU has no mapping".to_owned()))?;
        (composer.compose(&rpu.header, mapping, &bl, Some(&el), &mut out)).map_err(failed)?;
        frame(time, &out).map_err(ComposeFailure::Failed)?;
        count += 1;
        // a decode that has ended takes no buffer back
        let _ = bl_handed_back.send(bl);
        let _ = el_handed_back.send(el);
    }
}

impl Composer {
    /// The composer of frames `width` by `height`
    pub(crate) fn new(width: usize, height: usize) -> Result<Composer, String> {
        Composer::with_band_count(width, height, BAND_COUNT)
    }

    fn with_band_count(width: usize, height: usize, band_count: usize) -> Result<Composer, String> {
        let workers = ThreadPoolBuilder::new()
            .thread_name(|worker| format!("compose {worker}"))
            .build()
            .map_err(|e| format!("the composer's workers did not start: {e}"))?;

        Ok(Composer {
            width,
            height,
            band_count,
            workers,
            level: Level::new(),
        })
    }

    /// How many bytes a BL frame or a composed frame takes
    pub(crate) fn frame_len(&self) -> usize {
        frame_len(self.width, self.height)
    }

    /// Composes the BL frame `bl` and the EL frame's samples `el` by the RPU
    /// with `header` and `mapping` into `out`. `el` may be `None` when the RPU
    /// leaves the residual out. It fails for an RPU that cannot be composed and
    /// for a frame of the wrong size. The error says why
    pub(crate) fn compose(
        &self,
        header: &RpuDataHeader,
        mapping: &RpuDataMapping,
        bl: &[u8],
        el: Option<&[u16]>,
        out: &mut [u8],
    ) -> Result<(), String> {
        let composition = Composition {
            mapping: BlMapping::new(header, mapping)?,
            dequantization: (mapping.nlq.as_ref())
                .map(|nlq| ElDequantization::new(header, nlq))
                .transpose()?,
        };
        if bl.len() != self.frame_len() || out.len() != self.frame_len() {
            return Err("a frame is not the composer's size".to_owned());
        }

        let residual = if header.disable_residual_flag {
            None
        } else {
            let dequantization = (composition.dequantization.as_ref())
                .ok_or("the RPU keeps the residual but has no NLQ")?;
            let upsampled = header.el_spatial_resampling_filter_flag;
            let (el_width, el_height) = if upsampled {
                (self.width / 2, self.height / 2)
            } else {
                (self.width, self.height)
            };
            let el = el.ok_or("the frame keeps the residual but has no EL frame")?;
            if 2 * el.len() != frame_len(el_width, el_height) {
                return Err("an EL frame is not the size the RPU gives it".to_owned());
            }

            Some(Residual {
                dequantization,
                planes: el_planes(el, el_width, el_height),
                upsampled,
            })
        };

        let (luma, chroma) = bl.split_at(2 * self.width * self.height);
        let (cb, cr) = chroma.split_at(chroma.len() / 2);
        let frame = Frame {
            width: self.width,
            bl_planes: [luma, cb, cr],
            mapping: &composition.mapping,
            residual,
        };
        let bands = band_rows(self.height, self.band_count);
        let outputs = band_outputs(out, self.width, self.height, &bands);
        self.workers.install(|| {
            (bands.into_par_iter().zip(outputs)).for_each(|(rows, output)| {
                dispatch!(self.level, simd => frame.compose_band(simd, rows, output));
            });
        });

        Ok(())
    }
}

impl Frame<'_> {
    /// Composes the luma rows `rows` and the chroma rows beside them into
    /// `output`.
    ///
    /// It is inlined into each SIMD level's arm of `dispatch!`, so its loops
    /// vectorize for that level. Each function that loops over a row's
    /// samples is inlined too, except `BlMapping::mapped_chroma_rows`
    #[inline(always)]
    fn compose_band<S: Simd>(&self, simd: S, rows: Range<usize>, output: BandOutput<'_>) {
        let width = self.width;
        let chroma_width = width / 2;
        let [luma_plane, cb_plane, cr_plane] = self.bl_planes;

        let mut luma_codes = vec![0; width];
        let mut lower_luma_codes = vec![0; width];
        let mut sums = vec![0; width];
        let mut el_row = vec![0; width];
        let mut vertical = vec![0; width / 2];
        let luma_rows = output.luma.chunks_exact_mut(2 * width);
        for (row, out) in rows.clone().zip(luma_rows) {
            bl_codes(luma_plane, width, row, &mut luma_codes);
            for (sum, &code) in sums.iter_mut().zip(&luma_codes) {
                *sum = i32::from(self.mapping.mapped_luma(code));
            }

            self.add_residual(
                PictureComponent::Luma,
                row,
                &mut vertical,
                &mut el_row,
                &mut sums,
            );
            composed_row(&sums, out);
        }

        let (mut cb, mut cr) = (vec![0; chroma_width], vec![0; chroma_width]);
        let mut downsampled = vec![0; chroma_width];
        let (cb_sums, cr_sums) = sums.split_at_mut(chroma_width);
        let el_row = &mut el_row[..chroma_width];
        let chroma_rows = rows.start / 2..rows.end / 2;
        let outputs = (output.cb.chunks_exact_mut(2 * chroma_width))
            .zip(output.cr.chunks_exact_mut(2 * chroma_width));
        for (row, (cb_out, cr_out)) in chroma_rows.zip(outputs) {
            bl_codes(cb_plane, chroma_width, row, &mut cb);
            bl_codes(cr_plane, chroma_width, row, &mut cr);
            if self.mapping.needs_downsampled_luma() {
                bl_codes(luma_plane, width, 2 * row, &mut luma_codes);
                bl_codes(luma_plane, width, 2 * row + 1, &mut lower_luma_codes);
                downsampled_luma_row(&luma_codes, &lower_luma_codes, &mut downsampled);
            }

            (self.mapping).mapped_chroma_rows(simd, &downsampled, &cb, &cr, cb_sums, cr_sums);
            let components = [
                (ChromaComponent::Cb, &mut *cb_sums, cb_out),
                (ChromaComponent::Cr, &mut *cr_sums, cr_out),
            ];
            for (chroma, sums, out) in components {
                let component = PictureComponent::Chroma(chroma);
                self.add_residual(component, row, &mut vertical, el_row, sums);
                composed_row(sums, out);
            }
        }
    }

    /// Adds the residual of `component`'s row `row` to `sums`, when the
    /// frame keeps the residual. `vertical` and `el_row` are scratch space
    #[inline(always)]
    fn add_residual(
        &self,
        component: PictureComponent,
        row: usize,
        vertical: &mut [u16],
        el_row: &mut [u16],
        sums: &mut [i32],
    ) {
        let Some(residual) = &self.residual else {
            return;
        };

        let plane = residual.planes[component.sample_index()];
        if residual.upsampled {
            let vertical = &mut vertical[..plane.width];
            upsampled_el_row(plane, component, row, vertical, el_row);
        } else {
            el_row.copy_from_slice(&plane.samples[row * plane.width..][..plane.width]);
        }

        residual
            .dequantization
            .add_residual_row(component, el_row, sums);
    }
}

/// How many bytes a frame `width` by `height` takes
fn frame_len(width: usize, height: usize) -> usize {
    3 * width * height
}

/// The rows of each band of a frame `height` rows tall, in `band_count`
/// bands. Each band starts on an even row, so a chroma row's two luma rows
/// share a band
fn band_rows(height: usize, band_count: usize) -> Vec<Range<usize>> {
    let pairs = height / 2;
    let count = band_count.min(pairs).max(1);
    let edge = |index: usize| 2 * (index * pairs / count);

    (0..count)
        .map(|index| edge(index)..edge(index + 1))
        .collect()
}

/// Splits `out`, a frame `width` by `height`, into the slices of each band
/// of `bands`
fn band_outputs<'a>(
    out: &'a mut [u8],
    width: usize,
    height: usize,
    bands: &[Range<usize>],
) -> Vec<BandOutput<'a>> {
    let (mut luma, chroma) = out.split_at_mut(2 * width * height);
    let (mut cb, mut cr) = chroma.split_at_mut(chroma.len() / 2);
    let take = |plane: &mut &'a mut [u8], len: usize| {
        plane
            .split_off_mut(..len)
            .expect("the bands cover the frame")
    };

    bands
        .iter()
        .map(|rows| {
            let luma_len = 2 * width * rows.len();
            let chroma_len = 2 * (width / 2) * (rows.len() / 2);

            BandOutput {
                luma: take(&mut luma, luma_len),
                cb: take(&mut cb, chroma_len),
                cr: take(&mut cr, chroma_len),
            }
        })
        .collect()
}

/// Writes the 10-bit codes of row `row` of `plane`, `width` samples wide,
/// into `out`
#[inline(always)]
fn bl_codes(plane: &[u8], width: usize, row: usize, out: &mut [u16]) {
    let (samples, _) = plane[2 * row * width..][..2 * width].as_chunks::<2>();
    for (code, &sample) in out.iter_mut().zip(samples) {
        *code = u16::from_le_bytes(sample) & BL_CODE_MASK;
    }
}

/// Every sample of a frame's bytes
fn little_endian_samples(frame: &[u8]) -> impl Iterator<Item = u16> + '_ {
    let (pairs, _) = frame.as_chunks::<2>();
    pairs.iter().map(|&pair| u16::from_le_bytes(pair))
}

/// The luma, Cb and Cr planes of an EL frame's samples, `width` by
/// `height`
fn el_planes(samples: &[u16], width: usize, height: usize) -> [ElPlane<'_>; 3] {
    let (luma, chroma) = samples.split_at(width * height);
    let (cb, cr) = chroma.split_at(chroma.len() / 2);
    let (chroma_width, chroma_height) = (width / 2, height / 2);

    [
        ElPlane {
            samples: luma,
            width,
            height,
        },
        ElPlane {
            samples: cb,
            width: chroma_width,
            height: chroma_height,
        },
        ElPlane {
            samples: cr,
            width: chroma_width,
            height: chroma_height,
        },
    ]
}

/// Writes each sum of the mapped BL and the residual as a composed sample
/// into `out` (5.4.3.3)
#[inline(always)]
fn composed_row(sums: &[i32], out: &mut [u8]) {
    let round = 1 << (COMPOSED_SHIFT - 1);
    let (samples, _) = out.as_chunks_mut::<2>();
    for (sample, &sum) in samples.iter_mut().zip(sums) {
        let composed = ((sum + round) >> COMPOSED_SHIFT).clamp(0, COMPOSED_MAX) as u16;
        *sample = composed.to_le_bytes();
    }
}

#[cfg(test)]
mod tests {
    use dolby_vision::rpu::rpu_data_nlq::RpuDataNlq;

    use super::mapping::tests::{fraction, header, identity, mapping, mmr};
    use super::*;

    /// The width of the tests' frames. Their chroma and a half-size EL are
    /// 8 by 4
    const WIDTH: usize = 16;

    /// The height of the tests' frames
    const HEIGHT: usize = 8;

    /// The bytes of a frame whose luma, Cb and Cr samples are `planes`
    fn frame_bytes(planes: [Vec<u16>; 3]) -> Vec<u8> {
        planes
            .concat()
            .iter()
            .flat_map(|sample| sample.to_le_bytes())
            .collect()
    }

    /// A BL frame whose samples rise across each plane
    fn rising_bl() -> Vec<u8> {
        let luma = (0..WIDTH * HEIGHT).map(|i| 64 + 7 * i as u16).collect();
        let chroma = |start: u16| {
            (0..WIDTH * HEIGHT / 4)
                .map(|i| start + 11 * i as u16)
                .collect()
        };

        frame_bytes([luma, chroma(300), chroma(600)])
    }

    /// A frame of `width` by `height` whose every sample is `sample`
    fn flat_frame(width: usize, height: usize, sample: u16) -> Vec<u8> {
        frame_bytes([
            vec![sample; width * height],
            vec![sample; width * height / 4],
            vec![sample; width * height / 4],
        ])
    }

    /// A header that keeps a half-size EL's residual
    fn residual_header() -> RpuDataHeader {
        RpuDataHeader {
            el_spatial_resampling_filter_flag: true,
            ..header()
        }
    }

    /// An identity mapping with a dead zone around 512 of slope 1/1024 on
    /// every component
    fn identity_with_nlq() -> RpuDataMapping {
        RpuDataMapping {
            nlq: Some(RpuDataNlq {
                nlq_offset: [512; 3],
                linear_deadzone_slope: [fraction(10); 3],
                vdr_in_max_int: [1; 3],
                ..RpuDataNlq::default()
            }),
            ..mapping([identity(), identity(), identity()])
        }
    }

    /// The samples of `bl` composed by a fresh composer of `band_count`
    /// bands
    fn composed(
        band_count: usize,
        header: &RpuDataHeader,
        mapping: &RpuDataMapping,
        bl: &[u8],
        el: Option<&[u16]>,
    ) -> Vec<u16> {
        let composer = Composer::with_band_count(WIDTH, HEIGHT, band_count).unwrap();
        let mut out = vec![0; composer.frame_len()];
        composer.compose(header, mapping, bl, el, &mut out).unwrap();

        little_endian_samples(&out).collect()
    }

    #[test]
    fn an_identity_without_residual_composes_four_times_the_bl() {
        let header = RpuDataHeader {
            disable_residual_flag: true,
            ..header()
        };
        let bl = rising_bl();
        let identities = mapping([identity(), identity(), identity()]);
        let out = composed(BAND_COUNT, &header, &identities, &bl, None);

        let expected: Vec<u16> = little_endian_samples(&bl).map(|code| code * 4).collect();
        assert_eq!(out, expected);
    }

    #[test]
    fn a_flat_el_adds_its_residual_to_every_sample() {
        // 513 is a step of 1 from the offset: a residual of 32, which
        // composes as 2 more in 12 bits
        let bl = rising_bl();
        let el = vec![513; frame_len(WIDTH / 2, HEIGHT / 2) / 2];
        let out = composed(
            BAND_COUNT,
            &residual_header(),
            &identity_with_nlq(),
            &bl,
            Some(&el),
        );

        let expected: Vec<u16> = little_endian_samples(&bl)
            .map(|code| code * 4 + 2)
            .collect();
        assert_eq!(out, expected);
    }

    #[test]
    fn mmr_takes_the_bl_luma_downsampled_to_its_row() {
        // a half plus a quarter of the luma: 2^15 + 16 s0 in 16 bits
        let linear = mmr(1, (0, fraction(1)), &[(1, (0, fraction(2)))]);
        let rpu = mapping([identity(), linear.clone(), linear]);
        let header = RpuDataHeader {
            disable_residual_flag: true,
            ..header()
        };
        let bl = flat_frame(WIDTH, HEIGHT, 100);
        let out = composed(BAND_COUNT, &header, &rpu, &bl, None);

        let (luma, chroma) = out.split_at(WIDTH * HEIGHT);
        assert!(luma.iter().all(|&sample| sample == 400));
        let mapped_chroma = (32_768 + 1_600 + 8) >> 4;
        assert!(chroma.iter().all(|&sample| sample == mapped_chroma));
    }

    #[test]
    fn the_bands_compose_as_one() {
        let linear = mmr(1, (0, fraction(1)), &[(1, (0, fraction(2)))]);
        let rpu = RpuDataMapping {
            curves: [identity(), linear.clone(), linear],
            ..identity_with_nlq()
        };
        let el_samples = frame_len(WIDTH / 2, HEIGHT / 2) / 2;
        let el: Vec<u16> = (0..el_samples)
            .map(|i| 500 + (i * 13 % 29) as u16)
            .collect();
        let compose = |band_count| {
            composed(
                band_count,
                &residual_header(),
                &rpu,
                &rising_bl(),
                Some(&el),
            )
        };

        assert_eq!(compose(1), compose(BAND_COUNT));
    }

    #[test]
    fn every_simd_level_composes_as_the_baseline() {
        // rows wide enough for each level's vector loops. Only a release build
        // vectorizes
        let (width, height) = (512, 4);
        let samples = |count: usize, step: usize| -> Vec<u16> {
            (0..count).map(|i| (i * step % 1024) as u16).collect()
        };
        let chroma_len = width * height / 4;
        let bl = frame_bytes([
            samples(width * height, 389),
            samples(chroma_len, 151),
            samples(chroma_len, 211),
        ]);
        // a half-size EL
        let el = [
            samples(chroma_len, 97),
            samples(chroma_len / 4, 53),
            samples(chroma_len / 4, 71),
        ]
        .concat();
        let cubic = mmr(
            3,
            (0, fraction(1)),
            &[(1, (0, fraction(2))), (15, (0, fraction(3)))],
        );
        let rpu = RpuDataMapping {
            curves: [identity(), cubic.clone(), cubic],
            ..identity_with_nlq()
        };
        let compose = |level| {
            let composer = Composer {
                level,
                ..Composer::with_band_count(width, height, BAND_COUNT).unwrap()
            };
            let mut out = vec![0; composer.frame_len()];
            (composer.compose(&residual_header(), &rpu, &bl, Some(&el), &mut out)).unwrap();
            out
        };

        let levels = crate::testing::simd_levels();
        let baseline = compose(*levels.last().unwrap());
        for &level in &levels[..levels.len() - 1] {
            assert_eq!(compose(level), baseline, "{level:?}");
        }
    }
}
