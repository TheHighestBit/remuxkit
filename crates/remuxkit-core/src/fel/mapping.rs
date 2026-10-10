use dolby_vision::rpu::rpu_data_header::RpuDataHeader;
use dolby_vision::rpu::rpu_data_mapping::{
    DoviMMRCurve, DoviMappingMethod, DoviPolynomialCurve, DoviReshapingCurve, RpuDataMapping,
};

/// The bit depth of a BL sample. Profile 7 has no other
pub(super) const BL_BIT_DEPTH: u32 = 10;

/// The bit depth of an EL sample. Profile 7 has no other
pub(super) const EL_BIT_DEPTH: u32 = 10;

/// The bit depth of the composed picture. Profile 7 has no other
pub(super) const HDR_BIT_DEPTH: u32 = 12;

/// The table of a polynomial mapping has an entry for each of these
const BL_CODES: usize = 1 << BL_BIT_DEPTH;

/// The bit depth of a mapped sample
pub(super) const MAPPED_BIT_DEPTH: u32 = 16;

/// The largest mapped sample
const MAPPED_MAX: i64 = (1 << MAPPED_BIT_DEPTH) - 1;

/// The fixed-point shift of a polynomial's or MMR's terms: twice the
/// largest BL bit depth (5.4.2.3.2)
const TERM_SHIFT: u32 = 20;

/// `poly_order_minus1` reaches 1 (5.3.3.2)
const POLYNOMIAL_MAX_ORDER: usize = 2;

/// How many terms an MMR order adds (5.4.2.3.3)
const MMR_TERMS_PER_ORDER: usize = 7;

/// `mmr_order_minus1` reaches 2 (5.3.3.3)
const MMR_MAX_ORDER: usize = 3;

/// How many terms MMR has at its highest order, the constant's among them
const MMR_TERMS: usize = 1 + MMR_TERMS_PER_ORDER * MMR_MAX_ORDER;

/// The smallest `coefficient_log2_denom` that 5.3.2 allows: the EL's bit
/// depth plus 5. NLQ's last shift goes negative below it
pub(super) const MIN_COEFFICIENT_LOG2_DENOM: u64 = EL_BIT_DEPTH as u64 + 5;

/// The mapping of one RPU's BL to the HDR domain (5.4.2). It takes 10-bit
/// BL samples to 16-bit samples
#[derive(Debug, Clone)]
pub(crate) struct BlMapping {
    /// The mapped value of each luma code
    luma: Vec<u16>,
    cb: ChromaMapping,
    cr: ChromaMapping,
}

/// One of the two chroma components
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChromaComponent {
    Cb,
    Cr,
}

impl ChromaComponent {
    /// The component's index among luma, Cb and Cr
    fn sample_index(self) -> usize {
        match self {
            ChromaComponent::Cb => 1,
            ChromaComponent::Cr => 2,
        }
    }
}

/// One of a picture's three components
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PictureComponent {
    Luma,
    Chroma(ChromaComponent),
}

impl PictureComponent {
    /// The component's index among luma, Cb and Cr
    pub(super) fn sample_index(self) -> usize {
        match self {
            PictureComponent::Luma => 0,
            PictureComponent::Chroma(chroma) => chroma.sample_index(),
        }
    }
}

/// How one chroma component is mapped
#[derive(Debug, Clone)]
enum ChromaMapping {
    /// The mapped value of each code, from polynomial pieces
    Table(Vec<u16>),
    /// MMR pieces, which take all three components of a chroma sample
    Mmr(Mmr),
}

/// A chroma component's MMR mapping (5.4.2.3.3)
#[derive(Debug, Clone)]
struct Mmr {
    /// The component's pivots
    pivots: Vec<i64>,
    pieces: Vec<MmrPiece>,
    /// The first and last pivots of luma, Cb and Cr. Each input sample is
    /// clamped to its component's first and last pivots
    ranges: [(i64, i64); 3],
    coefficient_log2_denom: u32,
}

/// One MMR piece, its coefficients in fixed point
#[derive(Debug, Clone)]
struct MmrPiece {
    order: usize,
    constant: i64,
    /// The 7 coefficients of each order, up to the piece's order. Higher
    /// orders hold 0
    coefficients: [[i64; MMR_TERMS_PER_ORDER]; MMR_MAX_ORDER],
}

impl BlMapping {
    /// The mapping of the RPU with `header` and `mapping`. It fails for a
    /// field that ETSI GS CCM 001 leaves undefined or that remuxkit does
    /// not compose. The error names the field
    pub(crate) fn new(
        header: &RpuDataHeader,
        mapping: &RpuDataMapping,
    ) -> Result<BlMapping, String> {
        refuse_header(header)?;
        refuse_mapping(mapping)?;

        let log2_denom = header.coefficient_log2_denom as u32;
        let pivots = mapping.curves.each_ref().map(pivot_values);
        let ranges = pivots
            .each_ref()
            .map(|pivots| (pivots[0], pivots[pivots.len() - 1]));
        let [luma_curve, cb_curve, cr_curve] = &mapping.curves;
        let chroma =
            |curve: &DoviReshapingCurve, pivots: &[i64]| -> Result<ChromaMapping, String> {
                match curve.mapping_idc {
                    DoviMappingMethod::MMR => Ok(ChromaMapping::Mmr(Mmr {
                        pivots: pivots.to_vec(),
                        pieces: mmr_pieces(curve, log2_denom)?,
                        ranges,
                        coefficient_log2_denom: log2_denom,
                    })),
                    DoviMappingMethod::Polynomial | DoviMappingMethod::Invalid => {
                        let table = polynomial_table(curve, pivots, log2_denom)?;
                        Ok(ChromaMapping::Table(table))
                    }
                }
            };

        Ok(BlMapping {
            luma: polynomial_table(luma_curve, &pivots[0], log2_denom)?,
            cb: chroma(cb_curve, &pivots[1])?,
            cr: chroma(cr_curve, &pivots[2])?,
        })
    }

    /// The mapped value of the luma code `code`
    pub(crate) fn mapped_luma(&self, code: u16) -> u16 {
        self.luma[usize::from(code)]
    }

    /// Whether a chroma component's mapping takes the luma downsampled to
    /// the chroma grid
    pub(crate) fn needs_downsampled_luma(&self) -> bool {
        [&self.cb, &self.cr]
            .iter()
            .any(|chroma| matches!(chroma, ChromaMapping::Mmr(_)))
    }

    /// Maps a row of chroma samples of `component` into `out`. `luma` is
    /// the row's luma downsampled to the chroma grid. It may be empty when
    /// `needs_downsampled_luma` is false
    pub(crate) fn mapped_chroma_row(
        &self,
        component: ChromaComponent,
        luma: &[u16],
        cb: &[u16],
        cr: &[u16],
        out: &mut [u16],
    ) {
        let (mapping, codes) = match component {
            ChromaComponent::Cb => (&self.cb, cb),
            ChromaComponent::Cr => (&self.cr, cr),
        };
        match mapping {
            ChromaMapping::Table(table) => {
                for (mapped, &code) in out.iter_mut().zip(codes) {
                    *mapped = table[usize::from(code)];
                }
            }
            ChromaMapping::Mmr(mmr) => {
                let samples = luma.iter().zip(cb).zip(cr);
                for (mapped, ((&s0, &s1), &s2)) in out.iter_mut().zip(samples) {
                    *mapped = mmr.mapped_chroma(component, [s0, s1, s2]);
                }
            }
        }
    }
}

impl Mmr {
    /// The mapped value of `component` of the chroma sample whose luma, Cb
    /// and Cr are `samples`
    fn mapped_chroma(&self, component: ChromaComponent, samples: [u16; 3]) -> u16 {
        let samples = samples.map(i64::from);
        let piece = &self.pieces[piece_index(&self.pivots, samples[component.sample_index()])];
        let clamped = |i: usize| {
            let (first, last) = self.ranges[i];
            samples[i].clamp(first, last)
        };
        let terms = mmr_terms(clamped(0), clamped(1), clamped(2), piece.order);

        // each product fits an i64. Their sum may not
        let mut sum = i128::from(piece.constant * terms[0]);
        let orders = piece.coefficients.iter().take(piece.order);
        for (&coefficient, &term) in orders.flatten().zip(&terms[1..]) {
            sum += i128::from(coefficient * term);
        }

        mapped_sample(sum, self.coefficient_log2_denom)
    }
}

/// A polynomial's or MMR's sum, shifted and clamped to a mapped sample
fn mapped_sample(sum: impl Into<i128>, log2_denom: u32) -> u16 {
    let shift = TERM_SHIFT - MAPPED_BIT_DEPTH + log2_denom;

    (sum.into().max(0) >> shift).min(i128::from(MAPPED_MAX)) as u16
}

/// The terms MMR multiplies its coefficients by, `tt` of 5.4.2.3.3. The
/// constant's term comes first. Then come 7 terms for each order up to
/// `order`. Terms past `order` are 0
fn mmr_terms(s0: i64, s1: i64, s2: i64, order: usize) -> [i64; MMR_TERMS] {
    let single_shift = TERM_SHIFT - BL_BIT_DEPTH;
    let pair_shift = TERM_SHIFT - 2 * BL_BIT_DEPTH;
    let mut tt = [0; MMR_TERMS];
    tt[0] = 1 << TERM_SHIFT;
    tt[1..4].copy_from_slice(&[s0 << single_shift, s1 << single_shift, s2 << single_shift]);
    tt[4..7].copy_from_slice(&[
        (s0 * s1) << pair_shift,
        (s0 * s2) << pair_shift,
        (s1 * s2) << pair_shift,
    ]);
    tt[7] = (tt[4] * tt[3]) >> TERM_SHIFT;
    if order >= 2 {
        tt[8..11].copy_from_slice(&[
            (s0 * s0) << pair_shift,
            (s1 * s1) << pair_shift,
            (s2 * s2) << pair_shift,
        ]);
        for i in 11..15 {
            tt[i] = (tt[i - 7] * tt[i - 7]) >> TERM_SHIFT;
        }
    }
    if order >= 3 {
        for i in 15..22 {
            tt[i] = (tt[i - 14] * tt[i - 7]) >> TERM_SHIFT;
        }
    }

    tt
}

/// The luma of a BL frame downsampled to the chroma grid for MMR, one
/// chroma row at a time (5.4.2.3.3). `top` and `bottom` are the two luma
/// rows of the chroma row. Each output sample takes 3 luma samples across
/// and 2 down. A sample past an edge takes the edge sample's value
pub(crate) fn downsampled_luma_row(top: &[u16], bottom: &[u16], out: &mut [u16]) {
    let last = top.len() - 1;
    let across = |row: &[u16], i: usize| {
        let left = u32::from(row[(2 * i).saturating_sub(1)]);
        let centre = u32::from(row[2 * i]);
        let right = u32::from(row[(2 * i + 1).min(last)]);
        (left + 2 * centre + right + 2) >> 2
    };

    for (i, sample) in out.iter_mut().enumerate() {
        *sample = ((across(top, i) + across(bottom, i) + 1) >> 1) as u16;
    }
}

/// Fails for header fields that ETSI GS CCM 001 does not define for this
/// composition, or that remuxkit does not compose
fn refuse_header(header: &RpuDataHeader) -> Result<(), String> {
    let depths = [
        header.bl_bit_depth_minus8,
        header.el_bit_depth_minus8,
        header.vdr_bit_depth_minus8,
    ]
    .map(|minus8| minus8 + 8);
    let supported = [BL_BIT_DEPTH, EL_BIT_DEPTH, HDR_BIT_DEPTH].map(u64::from);
    let refused = [
        (header.coefficient_data_type != 0, "coefficient_data_type"),
        (
            header.coefficient_log2_denom < MIN_COEFFICIENT_LOG2_DENOM,
            "coefficient_log2_denom",
        ),
        (
            depths != supported,
            "bl_bit_depth_minus8, el_bit_depth_minus8 or vdr_bit_depth_minus8",
        ),
        (header.ext_mapping_idc_0_4 != 0, "ext_mapping_idc_0_4"),
        (
            header.chroma_resampling_explicit_filter_flag,
            "chroma_resampling_explicit_filter_flag",
        ),
        (header.vdr_rpu_normalized_idc != 1, "vdr_rpu_normalized_idc"),
        (
            header.spatial_resampling_filter_flag,
            "spatial_resampling_filter_flag",
        ),
    ];

    refused_field(&refused)
}

/// Fails for mapping fields that ETSI GS CCM 001 does not define for this
/// composition, or that the dolby_vision crate does not keep
fn refuse_mapping(mapping: &RpuDataMapping) -> Result<(), String> {
    let partitioned = mapping.num_x_partitions_minus1 != 0 || mapping.num_y_partitions_minus1 != 0;
    // the crate keeps one mapping_idc for each component. A component that
    // mixes the two methods loses which piece takes which
    let mixed = mapping
        .curves
        .iter()
        .any(|curve| curve.polynomial.is_some() && curve.mmr.is_some());
    let luma_not_polynomial = mapping.curves[0].mapping_idc != DoviMappingMethod::Polynomial;
    let refused = [
        (
            partitioned,
            "num_x_partitions_minus1 or num_y_partitions_minus1",
        ),
        (
            mixed,
            "mapping_idc of a component with polynomial and MMR pieces",
        ),
        (luma_not_polynomial, "mapping_idc of luma"),
    ];

    refused_field(&refused)
}

/// Fails naming the first field of `refused` that is set
fn refused_field(refused: &[(bool, &str)]) -> Result<(), String> {
    match refused.iter().find(|(set, _)| *set) {
        Some((_, field)) => Err(format!("the RPU's {field} is not composed")),
        None => Ok(()),
    }
}

/// A curve's pivots: the running sum of its `pred_pivot_value`s (5.3.2)
fn pivot_values(curve: &DoviReshapingCurve) -> Vec<i64> {
    curve
        .pivots
        .iter()
        .scan(0, |sum, &delta| {
            *sum += i64::from(delta);
            Some(*sum)
        })
        .collect()
}

/// The index of the piece that the sample `s` falls in (5.4.2.2). The
/// clause's index of a sample at or above the last pivot runs one past the
/// last piece. Such a sample takes the last piece
fn piece_index(pivots: &[i64], s: i64) -> usize {
    let at_or_below = pivots[1..].partition_point(|&pivot| pivot <= s);

    at_or_below.min(pivots.len() - 2)
}

/// A fixed-point coefficient from its integer and fractional parts
pub(super) fn fixed_point(integer: i64, fraction: u64, log2_denom: u32) -> i64 {
    (integer << log2_denom) + fraction as i64
}

/// The mapped value of every code under the polynomial pieces of `curve`
/// (5.4.2.3.2)
fn polynomial_table(
    curve: &DoviReshapingCurve,
    pivots: &[i64],
    log2_denom: u32,
) -> Result<Vec<u16>, String> {
    let pieces = pivots.len() - 1;
    let polynomial = (curve.polynomial.as_ref())
        .filter(|polynomial| polynomial_has_pieces(polynomial, pieces))
        .ok_or("the RPU's poly_coef is incomplete")?;
    let (first, last) = (pivots[0], pivots[pieces]);

    let mapped = |code: i64| {
        let piece = piece_index(pivots, code);
        let s = code.clamp(first, last);
        let order = polynomial.poly_order_minus1[piece] as usize + 1;
        let coefficients = (polynomial.poly_coef_int[piece].iter())
            .zip(&polynomial.poly_coef[piece])
            .take(order + 1);

        let (mut sum, mut s_power) = (0, 1);
        for (power, (&integer, &fraction)) in coefficients.enumerate() {
            let shift = TERM_SHIFT - power as u32 * BL_BIT_DEPTH;
            sum += fixed_point(integer, fraction, log2_denom) * (s_power << shift);
            s_power *= s;
        }

        mapped_sample(sum, log2_denom)
    };

    Ok((0..BL_CODES as i64).map(mapped).collect())
}

/// Whether `polynomial` holds an order up to 2 and its coefficients for
/// each of `pieces`
fn polynomial_has_pieces(polynomial: &DoviPolynomialCurve, pieces: usize) -> bool {
    polynomial.poly_order_minus1.len() == pieces
        && polynomial.poly_coef_int.len() == pieces
        && polynomial.poly_coef.len() == pieces
        && (0..pieces).all(|piece| {
            let order = polynomial.poly_order_minus1[piece] as usize + 1;
            order <= POLYNOMIAL_MAX_ORDER
                && polynomial.poly_coef_int[piece].len() > order
                && polynomial.poly_coef[piece].len() > order
        })
}

/// The MMR pieces of `curve`, their coefficients in fixed point
fn mmr_pieces(curve: &DoviReshapingCurve, log2_denom: u32) -> Result<Vec<MmrPiece>, String> {
    let pieces = curve.num_pivots_minus2 as usize + 1;
    let mmr = (curve.mmr.as_ref())
        .filter(|mmr| mmr_has_pieces(mmr, pieces))
        .ok_or("the RPU's mmr_coef is incomplete")?;

    let piece = |index: usize| {
        let order = usize::from(mmr.mmr_order_minus1[index]) + 1;
        let mut coefficients = [[0; MMR_TERMS_PER_ORDER]; MMR_MAX_ORDER];
        for (i, row) in coefficients.iter_mut().enumerate().take(order) {
            let (integers, fractions) = (&mmr.mmr_coef_int[index][i], &mmr.mmr_coef[index][i]);
            for (j, coefficient) in row.iter_mut().enumerate() {
                *coefficient = fixed_point(integers[j], fractions[j], log2_denom);
            }
        }

        MmrPiece {
            order,
            constant: fixed_point(
                mmr.mmr_constant_int[index],
                mmr.mmr_constant[index],
                log2_denom,
            ),
            coefficients,
        }
    };

    Ok((0..pieces).map(piece).collect())
}

/// Whether `mmr` holds an order of 1 to 3 and its coefficients for each of
/// `pieces`
fn mmr_has_pieces(mmr: &DoviMMRCurve, pieces: usize) -> bool {
    mmr.mmr_order_minus1.len() == pieces
        && mmr.mmr_constant_int.len() == pieces
        && mmr.mmr_constant.len() == pieces
        && mmr.mmr_coef_int.len() == pieces
        && mmr.mmr_coef.len() == pieces
        && (0..pieces).all(|piece| {
            let order = usize::from(mmr.mmr_order_minus1[piece]) + 1;
            order <= MMR_MAX_ORDER
                && mmr.mmr_coef_int[piece].len() >= order
                && mmr.mmr_coef[piece].len() >= order
                && (0..order).all(|i| {
                    mmr.mmr_coef_int[piece][i].len() == MMR_TERMS_PER_ORDER
                        && mmr.mmr_coef[piece][i].len() == MMR_TERMS_PER_ORDER
                })
        })
}

#[cfg(test)]
pub(super) mod tests {
    use std::iter;

    use super::*;

    /// One fixed-point coefficient: its integer and fractional parts
    pub(in crate::fel) type Coefficient = (i64, u64);

    /// The `coefficient_log2_denom` of the tests' RPUs
    const LOG2_DENOM: u32 = 23;

    /// A header as profile 7 writes it
    pub(in crate::fel) fn header() -> RpuDataHeader {
        RpuDataHeader {
            coefficient_log2_denom: u64::from(LOG2_DENOM),
            bl_bit_depth_minus8: 2,
            el_bit_depth_minus8: 2,
            vdr_bit_depth_minus8: 4,
            vdr_rpu_normalized_idc: 1,
            ..RpuDataHeader::default()
        }
    }

    /// The deltas the RPU keeps for `pivots`
    fn pivot_deltas(pivots: &[u16]) -> Vec<u16> {
        let previous = iter::once(0).chain(pivots.iter().copied());
        pivots.iter().zip(previous).map(|(p, q)| p - q).collect()
    }

    /// A curve of polynomial pieces between `pivots`. Each piece is its
    /// coefficients, lowest power first
    pub(in crate::fel) fn polynomial(
        pivots: &[u16],
        pieces: &[&[Coefficient]],
    ) -> DoviReshapingCurve {
        DoviReshapingCurve {
            num_pivots_minus2: pivots.len() as u64 - 2,
            pivots: pivot_deltas(pivots),
            mapping_idc: DoviMappingMethod::Polynomial,
            polynomial: Some(DoviPolynomialCurve {
                poly_order_minus1: pieces.iter().map(|c| c.len() as u64 - 2).collect(),
                linear_interp_flag: vec![false; pieces.len()],
                poly_coef_int: (pieces.iter())
                    .map(|c| c.iter().map(|&(integer, _)| integer).collect())
                    .collect(),
                poly_coef: (pieces.iter())
                    .map(|c| c.iter().map(|&(_, fraction)| fraction).collect())
                    .collect(),
            }),
            mmr: None,
        }
    }

    /// One piece over every code: 0 plus 1 times the sample
    pub(in crate::fel) fn identity() -> DoviReshapingCurve {
        polynomial(&[0, 1023], &[&[(0, 0), (1, 0)]])
    }

    /// One MMR piece over every code, of `order`. Each of `coefficients`
    /// sets the coefficient of a term of `tt`, by its index
    pub(in crate::fel) fn mmr(
        order: u8,
        constant: Coefficient,
        coefficients: &[(usize, Coefficient)],
    ) -> DoviReshapingCurve {
        let value = |i: usize, j: usize| {
            let term = 1 + MMR_TERMS_PER_ORDER * i + j;
            (coefficients.iter())
                .find(|(t, _)| *t == term)
                .map_or((0, 0), |(_, c)| *c)
        };
        let orders = 0..usize::from(order);

        DoviReshapingCurve {
            num_pivots_minus2: 0,
            pivots: pivot_deltas(&[0, 1023]),
            mapping_idc: DoviMappingMethod::MMR,
            polynomial: None,
            mmr: Some(DoviMMRCurve {
                mmr_order_minus1: vec![order - 1],
                mmr_constant_int: vec![constant.0],
                mmr_constant: vec![constant.1],
                mmr_coef_int: vec![
                    (orders.clone())
                        .map(|i| (0..MMR_TERMS_PER_ORDER).map(|j| value(i, j).0).collect())
                        .collect(),
                ],
                mmr_coef: vec![
                    orders
                        .map(|i| (0..MMR_TERMS_PER_ORDER).map(|j| value(i, j).1).collect())
                        .collect(),
                ],
            }),
        }
    }

    /// An RPU mapping of `curves` for luma, Cb and Cr, its other fields
    /// default
    pub(in crate::fel) fn mapping(curves: [DoviReshapingCurve; 3]) -> RpuDataMapping {
        RpuDataMapping {
            curves,
            ..RpuDataMapping::default()
        }
    }

    /// `1 / 2^shift` as the fractional part of a coefficient
    pub(in crate::fel) fn fraction(shift: u32) -> u64 {
        1 << (LOG2_DENOM - shift)
    }

    #[test]
    fn the_identity_maps_each_code_to_64_times_itself() {
        let identity = mapping([identity(), identity(), identity()]);
        let bl = BlMapping::new(&header(), &identity).unwrap();
        let codes: Vec<u16> = (0..1024).collect();
        let mut chroma = vec![0; 1024];

        assert!((0..1024).all(|code| bl.mapped_luma(code) == code << 6));
        assert!(!bl.needs_downsampled_luma());
        bl.mapped_chroma_row(ChromaComponent::Cr, &[], &codes, &codes, &mut chroma);
        assert!(chroma.iter().zip(&codes).all(|(&v, &code)| v == code << 6));
    }

    #[test]
    fn a_sample_at_or_above_the_last_pivot_takes_the_last_piece() {
        // the sample itself below 512, half of it from 512 on
        let halved = polynomial(
            &[0, 512, 1023],
            &[&[(0, 0), (1, 0)], &[(0, 0), (0, fraction(1))]],
        );
        let bl = BlMapping::new(&header(), &mapping([halved, identity(), identity()])).unwrap();
        assert_eq!(bl.mapped_luma(511), 511 << 6);
        assert_eq!(bl.mapped_luma(512), 512 << 5);
        assert_eq!(bl.mapped_luma(1023), 1023 << 5);

        // a curve from 64 to 940 clamps the samples outside it
        let narrow = polynomial(&[64, 940], &[&[(0, 0), (1, 0)]]);
        let bl = BlMapping::new(&header(), &mapping([narrow, identity(), identity()])).unwrap();
        assert_eq!(bl.mapped_luma(10), 64 << 6);
        assert_eq!(bl.mapped_luma(1000), 940 << 6);
    }

    #[test]
    fn an_order_two_piece_takes_each_power_at_its_shift() {
        // a quarter, plus half the sample, plus its square over 1024: in
        // 16 bits, 2^14 + 32 s + s^2 / 2^14
        let quadratic = polynomial(
            &[0, 1023],
            &[&[(0, fraction(2)), (0, fraction(1)), (0, fraction(10))]],
        );
        let bl = BlMapping::new(&header(), &mapping([quadratic, identity(), identity()])).unwrap();

        assert_eq!(bl.mapped_luma(512), 16_384 + 16_384 + 16);
        assert_eq!(bl.mapped_luma(100), 16_384 + 3_200);
        assert_eq!(bl.mapped_luma(0), 16_384);
    }

    #[test]
    fn mmr_sums_its_terms_over_the_three_samples() {
        // a half, plus a quarter of the luma: 2^15 + 16 s0 in 16 bits
        let linear = mmr(1, (0, fraction(1)), &[(1, (0, fraction(2)))]);
        // the term s0 s1 s2 / 2^10 at 1, which adds s0 s1 s2 / 2^14
        let cross = mmr(1, (0, 0), &[(7, (1, 0))]);
        let bl = BlMapping::new(&header(), &mapping([identity(), linear, cross])).unwrap();
        assert!(bl.needs_downsampled_luma());

        let mut cb = [0; 2];
        bl.mapped_chroma_row(ChromaComponent::Cb, &[100, 512], &[0, 0], &[0, 0], &mut cb);
        assert_eq!(cb, [32_768 + 1_600, 32_768 + 8_192]);
        let mut cr = [0; 1];
        bl.mapped_chroma_row(ChromaComponent::Cr, &[512], &[512], &[512], &mut cr);
        assert_eq!(cr, [8_192]);

        // the square of the luma over 2^10, which adds s0^2 / 2^14
        let square = mmr(2, (0, 0), &[(8, (0, fraction(10)))]);
        let bl = BlMapping::new(&header(), &mapping([identity(), square, identity()])).unwrap();
        let mut cb = [0; 1];
        bl.mapped_chroma_row(ChromaComponent::Cb, &[512], &[0], &[0], &mut cb);
        assert_eq!(cb, [16]);
    }

    #[test]
    fn the_downsampled_luma_takes_three_across_and_two_down() {
        let mut out = [0; 2];
        downsampled_luma_row(&[100, 200, 300, 400], &[500, 600, 700, 800], &mut out);
        // ((100 + 200 + 200 + 2) >> 2) and ((500 + 1000 + 600 + 2) >> 2),
        // averaged. The first sample repeats past the left edge
        assert_eq!(out, [325, 500]);

        let mut out = [0; 2];
        downsampled_luma_row(&[100, 200, 300], &[100, 200, 300], &mut out);
        // the last sample repeats past the right edge
        assert_eq!(out[1], (200 + 2 * 300 + 300 + 2) >> 2);
    }

    #[test]
    fn what_the_standard_leaves_undefined_is_refused_by_name() {
        let identities = || mapping([identity(), identity(), identity()]);
        let refused = |header: RpuDataHeader, mapping: RpuDataMapping| {
            BlMapping::new(&header, &mapping).unwrap_err()
        };

        let floats = RpuDataHeader {
            coefficient_data_type: 1,
            ..header()
        };
        assert!(refused(floats, identities()).contains("coefficient_data_type"));
        let coarse = RpuDataHeader {
            coefficient_log2_denom: 14,
            ..header()
        };
        assert!(refused(coarse, identities()).contains("coefficient_log2_denom"));
        let explicit = RpuDataHeader {
            chroma_resampling_explicit_filter_flag: true,
            ..header()
        };
        assert!(refused(explicit, identities()).contains("chroma_resampling_explicit"));

        let partitioned = RpuDataMapping {
            num_x_partitions_minus1: 1,
            ..identities()
        };
        assert!(refused(header(), partitioned).contains("partitions"));
        let mut mixed = identity();
        mixed.mmr = mmr(1, (0, 0), &[]).mmr;
        let mixed = mapping([identity(), mixed, identity()]);
        assert!(refused(header(), mixed).contains("polynomial and MMR"));
    }
}
