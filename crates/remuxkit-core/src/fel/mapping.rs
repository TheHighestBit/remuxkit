use dolby_vision::rpu::rpu_data_header::RpuDataHeader;
use dolby_vision::rpu::rpu_data_mapping::{
    DoviMMRCurve, DoviMappingMethod, DoviPolynomialCurve, DoviReshapingCurve, RpuDataMapping,
};
use fearless_simd::{Level, Simd, SimdBase, SimdFrom, i64x8};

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

/// How many terms MMR has past the constant's
const MMR_TERMS_PAST_CONSTANT: usize = MMR_TERMS_PER_ORDER * MMR_MAX_ORDER;

/// How many terms MMR has at its highest order, the constant's among them
const MMR_TERMS: usize = 1 + MMR_TERMS_PAST_CONSTANT;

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
    /// MMR pieces that `SinglePieceMmr::of` refuses. They take all three
    /// components of a chroma sample
    Mmr(Mmr),
    /// One MMR piece whose sums fit an i64, as most RPUs have
    SinglePieceMmr(SinglePieceMmr),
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

/// An MMR mapping of one piece whose sums fit an i64. It maps every sample
/// to the value `Mmr` gives it. On AVX2 and AVX-512 it maps 8 samples at a
/// time in i64 lanes
#[derive(Debug, Clone)]
struct SinglePieceMmr {
    order: usize,
    /// The constant times its term, `1 << TERM_SHIFT`
    constant: i64,
    /// The coefficients of the terms past the constant's. Those past the
    /// order are 0
    coefficients: [i64; MMR_TERMS_PAST_CONSTANT],
    /// The first and last pivots of luma, Cb and Cr, within 10 bits
    ranges: [(u32, u32); 3],
    /// The shift that takes a sum to a mapped sample
    shift: u32,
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
                    DoviMappingMethod::MMR => {
                        let mmr = Mmr {
                            pivots: pivots.to_vec(),
                            pieces: mmr_pieces(curve, log2_denom)?,
                            ranges,
                            coefficient_log2_denom: log2_denom,
                        };
                        Ok(match SinglePieceMmr::of(&mmr) {
                            Some(single) => ChromaMapping::SinglePieceMmr(single),
                            None => ChromaMapping::Mmr(mmr),
                        })
                    }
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
    #[inline(always)]
    pub(crate) fn mapped_luma(&self, code: u16) -> u16 {
        self.luma[usize::from(code)]
    }

    /// Whether a chroma component's mapping takes the luma downsampled to
    /// the chroma grid
    pub(crate) fn needs_downsampled_luma(&self) -> bool {
        [&self.cb, &self.cr]
            .iter()
            .any(|chroma| !matches!(chroma, ChromaMapping::Table(_)))
    }

    /// Maps a row of chroma samples into `cb_sums` and `cr_sums`. `luma` is
    /// the row's luma downsampled to the chroma grid. It may be empty when
    /// `needs_downsampled_luma` is false. Two single-piece MMR mappings of
    /// one order share each sample's terms.
    ///
    /// It is not inlined, because its code slowed the band's other loops
    /// inside the composer's band body. `vectorize` compiles its body for the
    /// SIMD level of `simd`
    #[inline(never)]
    pub(crate) fn mapped_chroma_rows<S: Simd>(
        &self,
        simd: S,
        luma: &[u16],
        cb: &[u16],
        cr: &[u16],
        cb_sums: &mut [i32],
        cr_sums: &mut [i32],
    ) {
        simd.vectorize(
            #[inline(always)]
            || {
                if let (
                    ChromaMapping::SinglePieceMmr(cb_mmr),
                    ChromaMapping::SinglePieceMmr(cr_mmr),
                ) = (&self.cb, &self.cr)
                    && cb_mmr.order == cr_mmr.order
                    && cb_mmr.ranges == cr_mmr.ranges
                {
                    let mmrs = [cb_mmr, cr_mmr];
                    let samples = [luma, cb, cr];
                    match cb_mmr.order {
                        1 => mapped_cb_and_cr_rows::<S, 1>(simd, mmrs, samples, cb_sums, cr_sums),
                        2 => mapped_cb_and_cr_rows::<S, 2>(simd, mmrs, samples, cb_sums, cr_sums),
                        3 => mapped_cb_and_cr_rows::<S, 3>(simd, mmrs, samples, cb_sums, cr_sums),
                        _ => unreachable!("an MMR order is 1 to 3"),
                    }

                    return;
                }

                self.mapped_chroma_row(simd, ChromaComponent::Cb, luma, cb, cr, cb_sums);
                self.mapped_chroma_row(simd, ChromaComponent::Cr, luma, cb, cr, cr_sums);
            },
        );
    }

    /// Maps a row of chroma samples of `component` into `sums`
    #[inline(always)]
    fn mapped_chroma_row<S: Simd>(
        &self,
        simd: S,
        component: ChromaComponent,
        luma: &[u16],
        cb: &[u16],
        cr: &[u16],
        sums: &mut [i32],
    ) {
        let (mapping, codes) = match component {
            ChromaComponent::Cb => (&self.cb, cb),
            ChromaComponent::Cr => (&self.cr, cr),
        };
        match mapping {
            ChromaMapping::Table(table) => {
                for (sum, &code) in sums.iter_mut().zip(codes) {
                    *sum = i32::from(table[usize::from(code)]);
                }
            }
            ChromaMapping::SinglePieceMmr(mmr) => match mmr.order {
                1 => mmr.mapped_row::<S, 1>(simd, [luma, cb, cr], sums),
                2 => mmr.mapped_row::<S, 2>(simd, [luma, cb, cr], sums),
                3 => mmr.mapped_row::<S, 3>(simd, [luma, cb, cr], sums),
                _ => unreachable!("an MMR order is 1 to 3"),
            },
            ChromaMapping::Mmr(mmr) => {
                let samples = luma.iter().zip(cb).zip(cr);
                for (sum, ((&s0, &s1), &s2)) in sums.iter_mut().zip(samples) {
                    *sum = i32::from(mmr.mapped_chroma(component, [s0, s1, s2]));
                }
            }
        }
    }
}

impl SinglePieceMmr {
    /// The single-piece form of `mmr`. `None` for more than one piece, for
    /// a range past 10 bits, and for coefficients whose sums may not fit an
    /// i64
    fn of(mmr: &Mmr) -> Option<SinglePieceMmr> {
        let [piece] = &mmr.pieces[..] else {
            return None;
        };
        let within_ten_bits = |(first, last): (i64, i64)| {
            (0 <= first && last < BL_CODES as i64).then_some((first as u32, last as u32))
        };
        let [Some(luma), Some(cb), Some(cr)] = mmr.ranges.map(within_ten_bits) else {
            return None;
        };

        let mut coefficients = [0; MMR_TERMS_PAST_CONSTANT];
        coefficients.copy_from_slice(piece.coefficients.as_flattened());
        // each term is at most 2^20. No partial sum is larger than this in
        // magnitude
        let coefficient_magnitudes = coefficients
            .iter()
            .map(|&c| i128::from(c).abs())
            .sum::<i128>();
        let largest_sum = (i128::from(piece.constant).abs() + coefficient_magnitudes) << TERM_SHIFT;
        if largest_sum > i128::from(i64::MAX) {
            return None;
        }

        Some(SinglePieceMmr {
            order: piece.order,
            constant: piece.constant << TERM_SHIFT,
            coefficients,
            ranges: [luma, cb, cr],
            shift: mapped_sample_shift(mmr.coefficient_log2_denom),
        })
    }

    /// Maps a row of one chroma component into `sums`. `samples` holds the
    /// row's downsampled luma, its Cb and its Cr. `ORDER` is the mapping's
    /// order
    #[inline(always)]
    fn mapped_row<S: Simd, const ORDER: usize>(
        &self,
        simd: S,
        samples: [&[u16]; 3],
        sums: &mut [i32],
    ) {
        let in_lanes = lane_sample_count(simd.level(), samples, sums.len());
        let (lane_sums, sums) = sums.split_at_mut(in_lanes);
        let (lane_sums, _) = lane_sums.as_chunks_mut::<8>();
        for (lane_sums, lane_samples) in lane_sums.iter_mut().zip(sample_lanes(samples)) {
            let terms = self.clamped_terms_x8::<S, ORDER>(simd, lane_samples);
            *lane_sums = self.mapped_x8::<S, ORDER>(simd, &terms);
        }

        let [luma, cb, cr] = samples.map(|row| &row[in_lanes..]);
        let samples = luma.iter().zip(cb).zip(cr);
        for (((&s0, &s1), &s2), sum) in samples.zip(sums) {
            *sum = self.mapped::<ORDER>(&self.clamped_terms::<ORDER>([s0, s1, s2]));
        }
    }

    /// The mapped sample of the terms `terms` of order `ORDER`
    #[inline(always)]
    fn mapped<const ORDER: usize>(&self, terms: &[u32; MMR_TERMS_PAST_CONSTANT]) -> i32 {
        let mut sum = self.constant;
        let used = MMR_TERMS_PER_ORDER * ORDER;
        for (&coefficient, &term) in self.coefficients[..used].iter().zip(&terms[..used]) {
            sum += coefficient * i64::from(term);
        }

        (sum.max(0) >> self.shift).min(MAPPED_MAX) as i32
    }

    /// `mapped` of the terms of 8 chroma samples, one sample in each lane
    #[inline(always)]
    fn mapped_x8<S: Simd, const ORDER: usize>(
        &self,
        simd: S,
        terms: &[i64x8<S>; MMR_TERMS_PAST_CONSTANT],
    ) -> [i32; 8] {
        let mut sum = i64x8::splat(simd, self.constant);
        let used = MMR_TERMS_PER_ORDER * ORDER;
        for (&coefficient, &term) in self.coefficients[..used].iter().zip(&terms[..used]) {
            sum += term * coefficient;
        }

        let mapped = (sum.max(0) >> self.shift).min(MAPPED_MAX);

        <[i64; 8]>::from(mapped).map(|lane| lane as i32)
    }

    /// The terms of the chroma sample whose luma, Cb and Cr are `samples`.
    /// Each sample is first clamped to its component's range
    #[inline(always)]
    fn clamped_terms<const ORDER: usize>(
        &self,
        [s0, s1, s2]: [u16; 3],
    ) -> [u32; MMR_TERMS_PAST_CONSTANT] {
        let [r0, r1, r2] = self.ranges;
        let s0 = u32::from(s0).clamp(r0.0, r0.1);
        let s1 = u32::from(s1).clamp(r1.0, r1.1);
        let s2 = u32::from(s2).clamp(r2.0, r2.1);

        ten_bit_mmr_terms::<ORDER>(s0, s1, s2)
    }

    /// `clamped_terms` of 8 chroma samples, one in each lane. `samples`
    /// holds their luma, their Cb and their Cr
    #[inline(always)]
    fn clamped_terms_x8<S: Simd, const ORDER: usize>(
        &self,
        simd: S,
        [s0, s1, s2]: [&[u16; 8]; 3],
    ) -> [i64x8<S>; MMR_TERMS_PAST_CONSTANT] {
        let [r0, r1, r2] = self.ranges;
        let s0 = clamped_samples_x8(simd, s0, r0);
        let s1 = clamped_samples_x8(simd, s1, r1);
        let s2 = clamped_samples_x8(simd, s2, r2);

        ten_bit_mmr_terms_x8::<S, ORDER>(simd, [s0, s1, s2])
    }
}

/// Maps a row of Cb by `cb_mmr` into `cb_sums`, and a row of Cr by
/// `cr_mmr` into `cr_sums`. Both mappings are of order `ORDER`. `samples`
/// holds the row's downsampled luma, its Cb and its Cr. Each sample's terms
/// are worked out once for both mappings. Their terms are equal because
/// both clamp to the same ranges
#[inline(always)]
fn mapped_cb_and_cr_rows<S: Simd, const ORDER: usize>(
    simd: S,
    [cb_mmr, cr_mmr]: [&SinglePieceMmr; 2],
    samples: [&[u16]; 3],
    cb_sums: &mut [i32],
    cr_sums: &mut [i32],
) {
    let in_lanes = lane_sample_count(simd.level(), samples, cb_sums.len().min(cr_sums.len()));
    let (cb_lane_sums, cb_sums) = cb_sums.split_at_mut(in_lanes);
    let (cr_lane_sums, cr_sums) = cr_sums.split_at_mut(in_lanes);
    let (cb_lane_sums, _) = cb_lane_sums.as_chunks_mut::<8>();
    let (cr_lane_sums, _) = cr_lane_sums.as_chunks_mut::<8>();
    let lane_sums = cb_lane_sums.iter_mut().zip(cr_lane_sums);
    for ((cb_lane_sums, cr_lane_sums), lane_samples) in lane_sums.zip(sample_lanes(samples)) {
        let terms = cb_mmr.clamped_terms_x8::<S, ORDER>(simd, lane_samples);
        *cb_lane_sums = cb_mmr.mapped_x8::<S, ORDER>(simd, &terms);
        *cr_lane_sums = cr_mmr.mapped_x8::<S, ORDER>(simd, &terms);
    }

    let [luma, cb, cr] = samples.map(|row| &row[in_lanes..]);
    let samples = luma.iter().zip(cb).zip(cr);
    let sums = cb_sums.iter_mut().zip(cr_sums);
    for (((&s0, &s1), &s2), (cb_sum, cr_sum)) in samples.zip(sums) {
        let terms = cb_mmr.clamped_terms::<ORDER>([s0, s1, s2]);
        *cb_sum = cb_mmr.mapped::<ORDER>(&terms);
        *cr_sum = cr_mmr.mapped::<ORDER>(&terms);
    }
}

/// How many leading samples of a row a single-piece MMR maps 8 at a time
/// on `level`. `samples` holds the row's downsampled luma, its Cb and its
/// Cr. `sums_len` is how many sums the row takes. The samples past that
/// count are mapped one at a time.
///
/// Only AVX2 and AVX-512 map in lanes. On SSE2 and SSE4.2, mapping in lanes
/// was slower than mapping one sample at a time
#[inline(always)]
fn lane_sample_count(level: Level, samples: [&[u16]; 3], sums_len: usize) -> usize {
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    let in_lanes = matches!(level, Level::Avx2(_) | Level::Avx512(_));
    #[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
    let in_lanes = {
        let _ = level;
        false
    };
    if !in_lanes {
        return 0;
    }

    let len = (samples.iter()).fold(sums_len, |len, row| len.min(row.len()));

    len - len % 8
}

/// The downsampled luma, Cb and Cr of a row in groups of 8. Each item
/// holds one group of each. The samples past the last whole group are
/// left out
#[inline(always)]
fn sample_lanes([luma, cb, cr]: [&[u16]; 3]) -> impl Iterator<Item = [&[u16; 8]; 3]> {
    let (luma, _) = luma.as_chunks::<8>();
    let (cb, _) = cb.as_chunks::<8>();
    let (cr, _) = cr.as_chunks::<8>();

    (luma.iter().zip(cb).zip(cr)).map(|((luma, cb), cr)| [luma, cb, cr])
}

/// `samples` in lanes, each clamped to `first` and `last`
#[inline(always)]
fn clamped_samples_x8<S: Simd>(simd: S, samples: &[u16; 8], (first, last): (u32, u32)) -> i64x8<S> {
    let samples = i64x8::simd_from(simd, samples.map(i64::from));

    samples.max(i64::from(first)).min(i64::from(last))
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
    let shift = mapped_sample_shift(log2_denom);

    (sum.into().max(0) >> shift).min(i128::from(MAPPED_MAX)) as u16
}

/// The shift that takes a polynomial's or MMR's sum to a mapped sample
fn mapped_sample_shift(log2_denom: u32) -> u32 {
    TERM_SHIFT - MAPPED_BIT_DEPTH + log2_denom
}

/// The terms MMR multiplies its coefficients by, `tt` of 5.4.2.3.3. The
/// constant's term comes first. Then come 7 terms for each order up to
/// `order`. Terms past `order` are 0. `ten_bit_mmr_terms` computes these
/// terms in u32 for `SinglePieceMmr`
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

/// The terms of `mmr_terms` past the constant's, for samples within 10
/// bits. Its `tt[i]` is `tt[i + 1]` of `mmr_terms`. Each term is at most
/// 2^20. A u32 holds it. `ORDER` is the MMR order. Terms past it are 0
#[inline(always)]
fn ten_bit_mmr_terms<const ORDER: usize>(
    s0: u32,
    s1: u32,
    s2: u32,
) -> [u32; MMR_TERMS_PAST_CONSTANT] {
    let single_shift = TERM_SHIFT - BL_BIT_DEPTH;
    let mut tt = [0; MMR_TERMS_PAST_CONSTANT];
    tt[0..3].copy_from_slice(&[s0 << single_shift, s1 << single_shift, s2 << single_shift]);
    // the product of two 10-bit samples is already at the terms' shift
    tt[3..6].copy_from_slice(&[s0 * s1, s0 * s2, s1 * s2]);
    tt[6] = term_product(tt[3], tt[2]);
    if ORDER >= 2 {
        tt[7..10].copy_from_slice(&[s0 * s0, s1 * s1, s2 * s2]);
        for i in 10..14 {
            tt[i] = term_product(tt[i - 7], tt[i - 7]);
        }
    }

    if ORDER >= 3 {
        for i in 14..21 {
            tt[i] = term_product(tt[i - 14], tt[i - 7]);
        }
    }

    tt
}

/// The product of two terms, back at the terms' shift
#[inline(always)]
fn term_product(a: u32, b: u32) -> u32 {
    ((u64::from(a) * u64::from(b)) >> TERM_SHIFT) as u32
}

/// `ten_bit_mmr_terms` of 8 chroma samples, one in each lane. `samples`
/// holds their clamped luma, Cb and Cr
#[inline(always)]
fn ten_bit_mmr_terms_x8<S: Simd, const ORDER: usize>(
    simd: S,
    [s0, s1, s2]: [i64x8<S>; 3],
) -> [i64x8<S>; MMR_TERMS_PAST_CONSTANT] {
    let single_shift = TERM_SHIFT - BL_BIT_DEPTH;
    let mut tt = [i64x8::splat(simd, 0); MMR_TERMS_PAST_CONSTANT];
    tt[0..3].copy_from_slice(&[s0 << single_shift, s1 << single_shift, s2 << single_shift]);
    // the product of two 10-bit samples is already at the terms' shift
    tt[3..6].copy_from_slice(&[s0 * s1, s0 * s2, s1 * s2]);
    tt[6] = (tt[3] * tt[2]) >> TERM_SHIFT;
    if ORDER >= 2 {
        tt[7..10].copy_from_slice(&[s0 * s0, s1 * s1, s2 * s2]);
        for i in 10..14 {
            tt[i] = (tt[i - 7] * tt[i - 7]) >> TERM_SHIFT;
        }
    }

    if ORDER >= 3 {
        for i in 14..21 {
            tt[i] = (tt[i - 14] * tt[i - 7]) >> TERM_SHIFT;
        }
    }

    tt
}

/// The luma of a BL frame downsampled to the chroma grid for MMR, one
/// chroma row at a time (5.4.2.3.3). `top` and `bottom` are the two luma
/// rows of the chroma row. Each output sample takes 3 luma samples across
/// and 2 down. A sample past an edge takes the edge sample's value
#[inline(always)]
pub(crate) fn downsampled_luma_row(top: &[u16], bottom: &[u16], out: &mut [u16]) {
    // sample i past the first takes the second luma sample of pair i - 1
    // and both luma samples of pair i. Below `paired` these stay within
    // both rows
    let (top_pairs, _) = top.as_chunks::<2>();
    let (bottom_pairs, _) = bottom.as_chunks::<2>();
    let paired = out.len().min(top_pairs.len()).min(bottom_pairs.len());
    let samples = out.iter_mut().take(paired).skip(1);
    let windows = top_pairs.windows(2).zip(bottom_pairs.windows(2));
    let window_across =
        |window: &[[u16; 2]]| luma_filtered_across(window[0][1], window[1][0], window[1][1]);
    for (sample, (top_window, bottom_window)) in samples.zip(windows) {
        *sample = ((window_across(top_window) + window_across(bottom_window) + 1) >> 1) as u16;
    }

    let last = top.len() - 1;
    let edge_across = |row: &[u16], i: usize| {
        let left = row[(2 * i).saturating_sub(1)];
        let right = row[(2 * i + 1).min(last)];
        luma_filtered_across(left, row[2 * i], right)
    };

    for i in (0..out.len()).filter(|&i| i == 0 || i >= paired) {
        out[i] = ((edge_across(top, i) + edge_across(bottom, i) + 1) >> 1) as u16;
    }
}

/// `centre` filtered with its neighbours `left` and `right`. The taps are
/// 1, 2 and 1. The sum is rounded and divided by 4
#[inline(always)]
fn luma_filtered_across(left: u16, centre: u16, right: u16) -> u32 {
    (u32::from(left) + 2 * u32::from(centre) + u32::from(right) + 2) >> 2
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
        Some((_, field)) => Err(format!("the RPU's {field} is not supported")),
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

    use fearless_simd::dispatch;

    use super::*;
    use crate::testing::simd_levels;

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

    /// The mapped Cb and Cr of a row of `luma`, `cb` and `cr`. It asserts
    /// that every SIMD level the CPU runs maps them alike
    fn mapped_chroma(bl: &BlMapping, luma: &[u16], cb: &[u16], cr: &[u16]) -> (Vec<i32>, Vec<i32>) {
        let mapped_at = |level| {
            let (mut cb_sums, mut cr_sums) = (vec![0; cb.len()], vec![0; cb.len()]);
            dispatch!(level, simd => {
                bl.mapped_chroma_rows(simd, luma, cb, cr, &mut cb_sums, &mut cr_sums)
            });
            (cb_sums, cr_sums)
        };
        let levels = simd_levels();
        let mapped = mapped_at(*levels.last().unwrap());
        for &level in &levels[..levels.len() - 1] {
            assert_eq!(mapped_at(level), mapped, "{level:?}");
        }

        mapped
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

        assert!((0..1024).all(|code| bl.mapped_luma(code) == code << 6));
        assert!(!bl.needs_downsampled_luma());
        let (_, cr) = mapped_chroma(&bl, &[], &codes, &codes);
        assert!(
            cr.iter()
                .zip(&codes)
                .all(|(&v, &code)| v == i32::from(code) << 6)
        );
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

        let (cb, _) = mapped_chroma(&bl, &[100, 512], &[0, 0], &[0, 0]);
        assert_eq!(cb, [32_768 + 1_600, 32_768 + 8_192]);
        let (_, cr) = mapped_chroma(&bl, &[512], &[512], &[512]);
        assert_eq!(cr, [8_192]);

        // the square of the luma over 2^10, which adds s0^2 / 2^14
        let square = mmr(2, (0, 0), &[(8, (0, fraction(10)))]);
        let bl = BlMapping::new(&header(), &mapping([identity(), square, identity()])).unwrap();
        let (cb, _) = mapped_chroma(&bl, &[512], &[0], &[0]);
        assert_eq!(cb, [16]);
    }

    /// An MMR mapping of one piece, of order 1 to 3, with random
    /// coefficients within ±1 at `LOG2_DENOM`, as real curves have them.
    /// Each sample is clamped to `range`
    fn random_mmr(next: &mut impl FnMut() -> u64, range: (i64, i64)) -> Mmr {
        let order = 1 + (next() % 3) as usize;
        let mut coefficient = || (next() % (1 << 24)) as i64 - (1 << 23);
        let constant = coefficient();
        let mut coefficients = [[0; MMR_TERMS_PER_ORDER]; MMR_MAX_ORDER];
        for row in coefficients.iter_mut().take(order) {
            row.fill_with(&mut coefficient);
        }

        Mmr {
            pivots: vec![range.0, range.1],
            pieces: vec![MmrPiece {
                order,
                constant,
                coefficients,
            }],
            ranges: [range; 3],
            coefficient_log2_denom: LOG2_DENOM,
        }
    }

    #[test]
    fn the_single_piece_form_maps_as_the_general_mmr_does() {
        // xorshift, for coefficients and samples
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let single_piece = |mmr: &Mmr| {
            ChromaMapping::SinglePieceMmr(SinglePieceMmr::of(mmr).expect("one piece in bounds"))
        };

        for _ in 0..600 {
            let range = ((next() % 300) as i64, 700 + (next() % 324) as i64);
            let (cb, cr) = (random_mmr(&mut next, range), random_mmr(&mut next, range));
            // about one Cr in four keeps the general form
            let cr_mapping = match next() % 4 {
                0 => ChromaMapping::Mmr(cr.clone()),
                _ => single_piece(&cr),
            };
            let bl = BlMapping {
                luma: Vec::new(),
                cb: single_piece(&cb),
                cr: cr_mapping,
            };
            let rows: [Vec<u16>; 3] =
                [(); 3].map(|_| (0..50).map(|_| (next() % 1024) as u16).collect());

            let (cb_sums, cr_sums) = mapped_chroma(&bl, &rows[0], &rows[1], &rows[2]);
            for (x, (&cb_sum, &cr_sum)) in cb_sums.iter().zip(&cr_sums).enumerate() {
                let samples = [rows[0][x], rows[1][x], rows[2][x]];
                let general_cb = cb.mapped_chroma(ChromaComponent::Cb, samples);
                let general_cr = cr.mapped_chroma(ChromaComponent::Cr, samples);
                assert_eq!(cb_sum, i32::from(general_cb), "Cb of {samples:?}");
                assert_eq!(cr_sum, i32::from(general_cr), "Cr of {samples:?}");
            }
        }
    }

    #[test]
    fn an_mmr_of_more_pieces_wider_ranges_or_larger_sums_keeps_the_general_form() {
        let piece = MmrPiece {
            order: 1,
            constant: 0,
            coefficients: [[0; MMR_TERMS_PER_ORDER]; MMR_MAX_ORDER],
        };
        let general_mmr = |pieces: usize, last: i64| Mmr {
            pivots: (0..=pieces as i64)
                .map(|i| i * last / pieces as i64)
                .collect(),
            pieces: vec![piece.clone(); pieces],
            ranges: [(0, last); 3],
            coefficient_log2_denom: LOG2_DENOM,
        };
        assert!(SinglePieceMmr::of(&general_mmr(1, 1023)).is_some());
        assert!(SinglePieceMmr::of(&general_mmr(2, 1023)).is_none());
        assert!(SinglePieceMmr::of(&general_mmr(1, 1024)).is_none());

        // the constant's term is 2^20, so a constant of 2^43 may overflow
        let with_constant = |constant| {
            let pieces = vec![MmrPiece {
                constant,
                ..piece.clone()
            }];
            SinglePieceMmr::of(&Mmr {
                pieces,
                ..general_mmr(1, 1023)
            })
        };
        assert!(with_constant((1 << 43) - 1).is_some());
        assert!(with_constant(1 << 43).is_none());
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
