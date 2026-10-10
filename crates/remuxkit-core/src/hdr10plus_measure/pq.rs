/// ST 2084's m1
const M1: f64 = 2610.0 / 16384.0;

/// ST 2084's m2
const M2: f64 = 2523.0 / 4096.0 * 128.0;

/// ST 2084's c1
const C1: f64 = 3424.0 / 4096.0;

/// ST 2084's c2
const C2: f64 = 2413.0 / 4096.0 * 32.0;

/// ST 2084's c3
const C3: f64 = 2392.0 / 4096.0 * 32.0;

/// How many steps of equal width the EOTF's table splits [0, 1] into
const EOTF_STEPS: usize = 4096;

/// How many bits an f64 keeps of its mantissa
const MANTISSA_BITS: u32 = f64::MANTISSA_DIGITS - 1;

/// What an f64's stored exponent is offset by
const EXPONENT_BIAS: u64 = 1023;

/// How many octaves below 1 the inverse EOTF's table covers
const OCTAVES: u64 = 40;

/// How many bits of the mantissa pick a piece of an octave
const PIECE_BITS: u32 = 7;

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
    use super::*;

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
