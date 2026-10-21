use fearless_simd::{
    Bytes, Select, Simd, SimdBase, SimdCombine, SimdCvtFloat, SimdFloat, SimdFrom, SimdMask, f64x2,
    f64x4, u64x4,
};

/// ST 2084's m1
pub(super) const M1: f64 = 2610.0 / 16384.0;

/// ST 2084's m2
pub(super) const M2: f64 = 2523.0 / 4096.0 * 128.0;

/// ST 2084's c1
pub(super) const C1: f64 = 3424.0 / 4096.0;

/// ST 2084's c2
pub(super) const C2: f64 = 2413.0 / 4096.0 * 32.0;

/// ST 2084's c3
pub(super) const C3: f64 = 2392.0 / 4096.0 * 32.0;

/// How many steps of equal width the EOTF's table splits [0, 1] into
pub(super) const EOTF_STEPS: usize = 4096;

/// How many bits an f64 keeps of its mantissa
const MANTISSA_BITS: u32 = f64::MANTISSA_DIGITS - 1;

/// What an f64's stored exponent is offset by
const EXPONENT_BIAS: u64 = 1023;

/// How many octaves below 1 the inverse EOTF's table covers
pub(super) const OCTAVES: u64 = 40;

/// How many bits of the mantissa pick a piece of an octave
pub(super) const PIECE_BITS: u32 = 7;

/// The bits of the mantissa below those that pick the piece
const FRACTION_BITS: u32 = MANTISSA_BITS - PIECE_BITS;

/// ST 2084's EOTF over [0, 1], as a cubic Hermite table of exact values
/// and slopes. Its largest error is under 2e-12
pub(crate) struct PqEotf {
    /// The cubic of each step, in powers of how far into the step `e` is.
    /// The step's value at its start comes first. Then come the factors of
    /// the first, second and third power
    steps: Vec<[f64; 4]>,
    /// The E' up to which the EOTF is 0. Below it, the table's cubic is a
    /// few 1e-15 off 0. A statistic rounded up would be one unit too high
    black: f64,
}

impl PqEotf {
    pub(crate) fn new() -> PqEotf {
        let step = 1.0 / EOTF_STEPS as f64;
        // the value and the slope over one step at each node
        let node = |index: usize| {
            let e = index as f64 * step;
            (pq_eotf(e), pq_eotf_slope(e) * step)
        };
        let cubic = |index: usize| {
            let ((value, slope), (next_value, next_slope)) = (node(index), node(index + 1));
            [
                value,
                slope,
                3.0 * (next_value - value) - 2.0 * slope - next_slope,
                2.0 * (value - next_value) + slope + next_slope,
            ]
        };

        PqEotf {
            steps: (0..EOTF_STEPS).map(cubic).collect(),
            black: C1.powf(M2),
        }
    }

    /// The linear value of `e`. `e` lies in [0, 1]. A linear value of 1 is
    /// 10 000 cd/m²
    pub(crate) fn linear(&self, e: f64) -> f64 {
        if e <= self.black {
            return 0.0;
        }

        let x = e * EOTF_STEPS as f64;
        let index = (x as usize).min(EOTF_STEPS - 1);
        let t = x - index as f64;
        let [value, first, second, third] = self.steps[index];

        value + t * (first + t * (second + t * third))
    }

    /// The cubic of each of the table's steps, as `linear` takes them
    pub(super) fn steps(&self) -> &[[f64; 4]] {
        &self.steps
    }

    /// The E' up to which the EOTF is 0
    pub(super) fn black(&self) -> f64 {
        self.black
    }

    /// `linear` of each of the four values of `e`. The results are
    /// `linear`'s bit for bit: the same operations in the same order
    #[inline(always)]
    pub(super) fn linear_x4<S: Simd>(&self, e: f64x4<S>) -> f64x4<S> {
        let simd = e.simd;
        let x = e * EOTF_STEPS as f64;
        // `linear` picks the step with `x as usize`. That truncates `x`, as
        // `trunc` does
        let last_step = f64x4::splat(simd, (EOTF_STEPS - 1) as f64);
        let index = x.trunc().min(last_step);
        let t = x - index;
        let index = <[f64; 4]>::from(index);
        let s0 = f64x4::from_slice(simd, &self.steps[index[0] as usize]);
        let s1 = f64x4::from_slice(simd, &self.steps[index[1] as usize]);
        let s2 = f64x4::from_slice(simd, &self.steps[index[2] as usize]);
        let s3 = f64x4::from_slice(simd, &self.steps[index[3] as usize]);
        // `s0` to `s3` hold one lane's cubic each. The deinterleaves
        // transpose them into one vector per factor
        let (even_01, odd_01) = s0.deinterleave(s1);
        let (even_23, odd_23) = s2.deinterleave(s3);
        let (value, second) = even_01.deinterleave(even_23);
        let (first, third) = odd_01.deinterleave(odd_23);
        let linear = value + t * (first + t * (second + t * third));
        let black = e.simd_le(f64x4::splat(simd, self.black));

        black.select(f64x4::splat(simd, 0.0), linear)
    }
}

/// ST 2084's inverse EOTF over [0, 1], as a table of straight pieces. Each
/// octave from 2^-40 to 1 is split into 128 pieces of equal width. The
/// exponent and the top bits of a value's mantissa pick its piece. The
/// table's largest error is under 1e-6. A value below 2^-40 is encoded
/// exactly
pub(crate) struct PqInverseEotf {
    /// The E' at each piece's start, and how far E' rises over the piece
    pieces: Vec<[f64; 2]>,
    /// The E' of a linear 0. Black bars hold many such pixels
    black: f64,
}

impl PqInverseEotf {
    pub(crate) fn new() -> PqInverseEotf {
        let piece = |index: u64| {
            let exponent = (index >> PIECE_BITS) as i32 - OCTAVES as i32;
            let place = (index & ((1 << PIECE_BITS) - 1)) as f64;
            let width = (1_u64 << PIECE_BITS) as f64;
            let at = |offset: f64| 2_f64.powi(exponent) * (1.0 + offset / width);
            let start = pq_inverse_eotf(at(place));

            [start, pq_inverse_eotf(at(place + 1.0)) - start]
        };

        PqInverseEotf {
            pieces: (0..OCTAVES << PIECE_BITS).map(piece).collect(),
            black: pq_inverse_eotf(0.0),
        }
    }

    /// The E' of `linear`. `linear` lies in [0, 1]. A linear value of 1 is
    /// 10 000 cd/m²
    pub(crate) fn encode(&self, linear: f64) -> f64 {
        if linear >= 1.0 {
            return 1.0;
        }
        if linear <= 0.0 {
            return self.black;
        }

        let bits = linear.to_bits();
        // the octave counted up from 2^-40. A value below 2^-40 or below 0
        // has none
        let octave = (bits >> MANTISSA_BITS).checked_sub(EXPONENT_BIAS - OCTAVES);
        let Some(octave) = octave.filter(|&octave| octave < OCTAVES) else {
            return pq_inverse_eotf(linear.max(0.0));
        };
        let piece = (bits >> FRACTION_BITS) & ((1 << PIECE_BITS) - 1);
        let fraction = (bits & ((1 << FRACTION_BITS) - 1)) as f64 / (1_u64 << FRACTION_BITS) as f64;
        let [start, rise] = self.pieces[((octave << PIECE_BITS) | piece) as usize];

        start + fraction * rise
    }

    /// Each piece of the table, as `encode` takes them: octave by octave
    /// from 2^-40, 128 pieces an octave
    pub(super) fn pieces(&self) -> &[[f64; 2]] {
        &self.pieces
    }

    /// The E' of a linear 0
    pub(super) fn black(&self) -> f64 {
        self.black
    }

    /// `encode` of each of the four values of `linear`. The results are
    /// `encode`'s bit for bit: the same operations in the same order. A
    /// value below the table's first octave, or a NaN, takes `encode`
    /// itself
    #[inline(always)]
    pub(super) fn encode_x4<S: Simd>(&self, linear: f64x4<S>) -> f64x4<S> {
        let simd = linear.simd;
        let bits: u64x4<S> = linear.bitcast();
        // the exponent and the top bits of the mantissa pick the piece,
        // counted from the table's first
        let first_piece = u64x4::splat(simd, (EXPONENT_BIAS - OCTAVES) << PIECE_BITS);
        let shifted = bits >> FRACTION_BITS;
        let (zero, one) = (f64x4::splat(simd, 0.0), f64x4::splat(simd, 1.0));
        let white = linear.simd_ge(one);
        let black = linear.simd_le(zero);
        let below_table = shifted.simd_lt(first_piece);
        let on_table = linear.simd_gt(zero) & linear.simd_lt(one) & !below_table;
        let piece = on_table.select(shifted - first_piece, u64x4::splat(simd, 0));

        let fraction_bits = bits & u64x4::splat(simd, (1 << FRACTION_BITS) - 1);
        let fraction = f64x4::float_from(fraction_bits) / (1_u64 << FRACTION_BITS) as f64;
        let piece = <[u64; 4]>::from(piece);
        let p0 = f64x2::from_slice(simd, &self.pieces[piece[0] as usize]);
        let p1 = f64x2::from_slice(simd, &self.pieces[piece[1] as usize]);
        let p2 = f64x2::from_slice(simd, &self.pieces[piece[2] as usize]);
        let p3 = f64x2::from_slice(simd, &self.pieces[piece[3] as usize]);
        // `p0` to `p3` hold one lane's piece each. The deinterleave
        // transposes them into the starts and the rises
        let (start, rise) = p0.combine(p1).deinterleave(p2.combine(p3));
        let e = start + fraction * rise;
        let e = white.select(one, e);
        let e = black.select(f64x4::splat(simd, self.black), e);

        let exact_lanes = (!(on_table | white | black)).to_bitmask();
        if exact_lanes == 0 {
            return e;
        }

        let (mut values, inputs) = (<[f64; 4]>::from(e), <[f64; 4]>::from(linear));
        for (lane, (value, input)) in values.iter_mut().zip(inputs).enumerate() {
            if exact_lanes & (1 << lane) != 0 {
                *value = self.encode(input);
            }
        }

        f64x4::simd_from(simd, values)
    }
}

/// ST 2084's EOTF of `e`. `e` lies in [0, 1]. A linear value of 1 is
/// 10 000 cd/m²
fn pq_eotf(e: f64) -> f64 {
    let p = e.powf(1.0 / M2);

    ((p - C1).max(0.0) / (C2 - C3 * p)).powf(1.0 / M1)
}

/// The slope of `pq_eotf` at `e`. It is 0 where the EOTF is 0
fn pq_eotf_slope(e: f64) -> f64 {
    let p = e.powf(1.0 / M2);
    if p <= C1 {
        return 0.0;
    }

    let ratio = (p - C1) / (C2 - C3 * p);
    let ratio_slope = (C2 - C1 * C3) / (C2 - C3 * p).powi(2);
    let p_slope = e.powf(1.0 / M2 - 1.0) / M2;

    ratio.powf(1.0 / M1 - 1.0) / M1 * ratio_slope * p_slope
}

/// ST 2084's inverse EOTF of `linear`. `linear` lies in [0, 1]
fn pq_inverse_eotf(linear: f64) -> f64 {
    let y = linear.powf(M1);

    ((C1 + C2 * y) / (1.0 + C3 * y)).powf(M2)
}

#[cfg(test)]
mod tests {
    use fearless_simd::dispatch;

    use super::*;

    #[test]
    fn four_at_a_time_the_tables_give_the_same_bits_on_every_simd_level() {
        let (eotf, inverse) = (PqEotf::new(), PqInverseEotf::new());
        // the nodes, the values between them, and the edges of black
        let samples = 40_960;
        let e_values: Vec<f64> = (0..=samples)
            .map(|i| f64::from(i) / f64::from(samples))
            .chain([eotf.black, eotf.black.next_up(), eotf.black.next_down()])
            .collect();
        // every octave of the table, the octaves below it, and its edges
        let linear_values: Vec<f64> = (0..=4_400)
            .map(|i| 2_f64.powf(-44.0 * f64::from(i) / 4_400.0))
            .chain([0.0, 1.0, 1.5, 2_f64.powi(-40), 2_f64.powi(-40).next_down()])
            .chain([1.0_f64.next_down(), 1e-300, -0.5, f64::NAN])
            .collect();

        // each value in every lane
        let fours = |values: &[f64]| -> Vec<[f64; 4]> {
            values
                .windows(4)
                .map(|window| window.try_into().unwrap())
                .collect()
        };
        let (e_fours, linear_fours) = (fours(&e_values), fours(&linear_values));
        for level in crate::testing::simd_levels() {
            for &four in &e_fours {
                let scalar = four.map(|e| eotf.linear(e).to_bits());
                let vector = dispatch!(level, simd => {
                    <[f64; 4]>::from(eotf.linear_x4(f64x4::simd_from(simd, four)))
                });
                assert_eq!(vector.map(f64::to_bits), scalar, "{level:?} {four:?}");
            }

            for &four in &linear_fours {
                let scalar = four.map(|linear| inverse.encode(linear).to_bits());
                let vector = dispatch!(level, simd => {
                    <[f64; 4]>::from(inverse.encode_x4(f64x4::simd_from(simd, four)))
                });
                assert_eq!(vector.map(f64::to_bits), scalar, "{level:?} {four:?}");
            }
        }
    }

    #[test]
    fn the_table_holds_the_eotf_to_two_trillionths() {
        let eotf = PqEotf::new();
        // a prime, so the samples fall between the nodes
        let samples = 1_000_003;
        let worst = (0..=samples)
            .map(|i| f64::from(i) / f64::from(samples))
            .map(|e| (eotf.linear(e) - pq_eotf(e)).abs())
            .fold(0.0, f64::max);

        assert!(worst < 2e-12, "{worst}");
        assert_eq!(eotf.linear(0.0), 0.0);
        assert_eq!(eotf.linear(1.0), 1.0);
        // 7e-7 lies just under the E' where the EOTF leaves 0
        assert_eq!(pq_eotf(7e-7), 0.0);
        assert_eq!(eotf.linear(7e-7), 0.0, "the EOTF's black is exactly 0");
    }

    #[test]
    fn the_inverse_table_holds_the_inverse_eotf_to_a_millionth() {
        let inverse = PqInverseEotf::new();
        // spread evenly over the exponent, from 2^-44 to 1
        let samples = 1_000_003;
        let worst = (0..=samples)
            .map(|i| 2_f64.powf(-44.0 * f64::from(i) / f64::from(samples)))
            .map(|linear| (inverse.encode(linear) - pq_inverse_eotf(linear)).abs())
            .fold(0.0, f64::max);

        assert!(worst < 1e-6, "{worst}");
        assert_eq!(inverse.encode(1.0), 1.0);
        assert_eq!(inverse.encode(0.0), pq_inverse_eotf(0.0));
        for e in [0.1, 0.5, 0.75] {
            let linear = pq_eotf(e);
            assert!((inverse.encode(linear) - e).abs() < 1e-6, "{e}");
        }
    }
}
