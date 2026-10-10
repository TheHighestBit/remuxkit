mod mapping;
mod residual;

use std::ops::Range;

use dolby_vision::rpu::rpu_data_header::RpuDataHeader;
use dolby_vision::rpu::rpu_data_mapping::RpuDataMapping;
use rayon::prelude::*;
use rayon::{ThreadPool, ThreadPoolBuilder};

use mapping::{
    BL_BIT_DEPTH, BlMapping, ChromaComponent, HDR_BIT_DEPTH, MAPPED_BIT_DEPTH, PictureComponent,
    downsampled_luma_row,
};
use residual::{ElDequantization, ElPlane, upsampled_el_row};

/// How many bands of rows a frame is composed in. The workers take a band
/// at a time
const BAND_COUNT: usize = 32;

/// `vdr_rpu_id` lies in [0, 15] (5.3)
const RPU_IDS: usize = 16;

/// The bits a BL code keeps of its two bytes. Dropping the top six keeps
/// the code inside a mapping's table
const BL_CODE_MASK: u16 = (1 << BL_BIT_DEPTH) - 1;

/// The largest sample of the composed picture
const COMPOSED_MAX: i32 = (1 << HDR_BIT_DEPTH) - 1;

/// The shift from a sum of the mapped BL and the residual to a composed
/// sample (5.4.3.3). The sum has the mapped bit depth
const COMPOSED_SHIFT: u32 = MAPPED_BIT_DEPTH - HDR_BIT_DEPTH;

/// Composes profile 7 frames: each BL frame with its EL frame, by its RPU,
/// into one 12-bit frame (5.4). A frame is 4:2:0. Its planes come one after
/// another. Each sample is two bytes, little-endian. The BL and the
/// composed frame have the composer's width and height. Both are even, as
/// in every 4:2:0 frame of a disc
pub(crate) struct Composer {
    width: usize,
    height: usize,
    /// The composition of the last RPU that set each `vdr_rpu_id`
    compositions: [Option<Composition>; RPU_IDS],
    band_count: usize,
    workers: ThreadPool,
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
            compositions: Default::default(),
            band_count,
            workers,
        })
    }

    /// How many bytes a BL frame or a composed frame takes
    pub(crate) fn frame_len(&self) -> usize {
        frame_len(self.width, self.height)
    }

    /// Composes the BL frame `bl` and the EL frame `el` by the RPU with
    /// `header` and `mapping` into `out`. `mapping` is `None` for an RPU
    /// that takes an earlier one's (`use_prev_vdr_rpu_flag`). `el` may be
    /// `None` when the RPU leaves the residual out. It fails for an RPU that
    /// cannot be composed and for a frame of the wrong size. The error says
    /// why
    pub(crate) fn compose(
        &mut self,
        header: &RpuDataHeader,
        mapping: Option<&RpuDataMapping>,
        bl: &[u8],
        el: Option<&[u8]>,
        out: &mut [u8],
    ) -> Result<(), String> {
        let id = self.keep_composition(header, mapping)?;
        let composition = self.compositions[id]
            .as_ref()
            .ok_or("the RPU takes an earlier RPU's mapping, which never came")?;
        if bl.len() != self.frame_len() || out.len() != self.frame_len() {
            return Err("a frame is not the composer's size".to_owned());
        }

        let el_samples;
        let residual = if header.disable_residual_flag {
            None
        } else {
            let dequantization = (composition.dequantization.as_ref())
                .ok_or("the RPU keeps the residual but carries no NLQ")?;
            let upsampled = header.el_spatial_resampling_filter_flag;
            let (el_width, el_height) = if upsampled {
                (self.width / 2, self.height / 2)
            } else {
                (self.width, self.height)
            };
            let el = el.ok_or("the frame keeps the residual but has no EL frame")?;
            if el.len() != frame_len(el_width, el_height) {
                return Err("an EL frame is not the size the RPU gives it".to_owned());
            }

            el_samples = little_endian_samples(el);
            Some(Residual {
                dequantization,
                planes: el_planes(&el_samples, el_width, el_height),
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
            (bands.into_par_iter().zip(outputs))
                .for_each(|(rows, output)| frame.compose_band(rows, output));
        });

        Ok(())
    }

    /// Keeps the composition of the RPU with `header` and `mapping` under
    /// its `vdr_rpu_id`. Returns the id the frame is composed by. An RPU
    /// that takes an earlier one's keeps nothing. Its id is then
    /// `prev_vdr_rpu_id`
    fn keep_composition(
        &mut self,
        header: &RpuDataHeader,
        mapping: Option<&RpuDataMapping>,
    ) -> Result<usize, String> {
        if header.use_prev_vdr_rpu_flag {
            return Ok(header.prev_vdr_rpu_id as usize % RPU_IDS);
        }

        let mapping = mapping.ok_or("the RPU carries no mapping")?;
        let id = mapping.vdr_rpu_id as usize % RPU_IDS;
        self.compositions[id] = Some(Composition {
            mapping: BlMapping::new(header, mapping)?,
            dequantization: (mapping.nlq.as_ref()).map(|nlq| ElDequantization::new(header, nlq)),
        });

        Ok(id)
    }
}

impl Frame<'_> {
    /// Composes the luma rows `rows` and the chroma rows beside them into
    /// `output`
    fn compose_band(&self, rows: Range<usize>, output: BandOutput<'_>) {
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
        let mut mapped = vec![0; chroma_width];
        let sums = &mut sums[..chroma_width];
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

            for (chroma, out) in [(ChromaComponent::Cb, cb_out), (ChromaComponent::Cr, cr_out)] {
                self.mapping
                    .mapped_chroma_row(chroma, &downsampled, &cb, &cr, &mut mapped);
                for (sum, &value) in sums.iter_mut().zip(&mapped) {
                    *sum = i32::from(value);
                }

                let component = PictureComponent::Chroma(chroma);
                self.add_residual(component, row, &mut vertical, el_row, sums);
                composed_row(sums, out);
            }
        }
    }

    /// Adds the residual of `component`'s row `row` to `sums`, when the
    /// frame keeps the residual. `vertical` and `el_row` are scratch space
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
fn bl_codes(plane: &[u8], width: usize, row: usize, out: &mut [u16]) {
    let (samples, _) = plane[2 * row * width..][..2 * width].as_chunks::<2>();
    for (code, &sample) in out.iter_mut().zip(samples) {
        *code = u16::from_le_bytes(sample) & BL_CODE_MASK;
    }
}

/// Every sample of a frame's bytes
fn little_endian_samples(frame: &[u8]) -> Vec<u16> {
    let (pairs, _) = frame.as_chunks::<2>();
    pairs.iter().map(|&pair| u16::from_le_bytes(pair)).collect()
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

    use super::mapping::tests::{fraction, header, identity, mapping, mmr, polynomial};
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
        el: Option<&[u8]>,
    ) -> Vec<u16> {
        let mut composer = Composer::with_band_count(WIDTH, HEIGHT, band_count).unwrap();
        let mut out = vec![0; composer.frame_len()];
        composer
            .compose(header, Some(mapping), bl, el, &mut out)
            .unwrap();

        little_endian_samples(&out)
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

        let expected: Vec<u16> = (little_endian_samples(&bl).iter())
            .map(|code| code * 4)
            .collect();
        assert_eq!(out, expected);
    }

    #[test]
    fn a_flat_el_adds_its_residual_to_every_sample() {
        // 513 is a step of 1 from the offset: a residual of 32, which
        // composes as 2 more in 12 bits
        let bl = rising_bl();
        let el = flat_frame(WIDTH / 2, HEIGHT / 2, 513);
        let out = composed(
            BAND_COUNT,
            &residual_header(),
            &identity_with_nlq(),
            &bl,
            Some(&el),
        );

        let expected: Vec<u16> = (little_endian_samples(&bl).iter())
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
        let el: Vec<u8> = (0..el_samples)
            .flat_map(|i| (500 + (i * 13 % 29) as u16).to_le_bytes())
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
    fn an_rpu_that_reuses_an_earlier_one_takes_its_composition() {
        // the luma halved
        let halved = polynomial(&[0, 1023], &[&[(0, 0), (0, fraction(1))]]);
        let mut earlier = mapping([halved, identity(), identity()]);
        earlier.vdr_rpu_id = 3;
        let header = RpuDataHeader {
            disable_residual_flag: true,
            ..header()
        };
        let reusing = |id| RpuDataHeader {
            use_prev_vdr_rpu_flag: true,
            prev_vdr_rpu_id: id,
            ..header.clone()
        };

        let mut composer = Composer::new(WIDTH, HEIGHT).unwrap();
        let bl = flat_frame(WIDTH, HEIGHT, 200);
        let mut out = vec![0; composer.frame_len()];
        assert!(
            composer
                .compose(&reusing(3), None, &bl, None, &mut out)
                .is_err()
        );
        composer
            .compose(&header, Some(&earlier), &bl, None, &mut out)
            .unwrap();
        let first = out.clone();

        out.fill(0);
        composer
            .compose(&reusing(3), None, &bl, None, &mut out)
            .unwrap();
        assert_eq!(out, first);
        assert_eq!(little_endian_samples(&out)[0], 200 * 2);
        assert!(
            composer
                .compose(&reusing(5), None, &bl, None, &mut out)
                .is_err()
        );
    }
}
