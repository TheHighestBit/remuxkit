use fearless_simd::{Simd, SimdBase, f64x4};

use super::pq::PqInverseEotf;

/// The matrix from linear BT.2020 R, G and B to Dolby's L, M and S. Each
/// row gives one of L, M and S. Dolby Vision RPUs carry it as
/// `rgb_to_lms_coef`, in 16384ths
pub(super) const RGB_TO_LMS: [[f64; 3]; 3] = [
    [7222.0 / 16384.0, 8771.0 / 16384.0, 390.0 / 16384.0],
    [2654.0 / 16384.0, 12430.0 / 16384.0, 1300.0 / 16384.0],
    [0.0, 422.0 / 16384.0, 15962.0 / 16384.0],
];

/// How many pixels apart the L1 average's samples in a row are. Converting
/// every pixel to L', M' and S' doubled the measurement's CPU time
pub(super) const LMS_SAMPLE_STEP: usize = 4;

/// The first column the L1 average samples in each row, by the row's index
/// modulo 4. Over 4 rows the samples take each corner of a 2 by 2 square
/// once. 4:2:0 chroma is exact at some corners and interpolated at the
/// others. Each corner then weighs a quarter, as it does in the mean of
/// every pixel. Sampling even rows and columns alone moved the L1 average
/// of 27 shots in 56 by a code against every pixel's mean, 24 of them up.
/// This pattern moved none
pub(super) const FIRST_SAMPLED_COLUMNS: [usize; 4] = [0, 1, 3, 2];

/// The first column of the row at `row_index` that the L1 average samples
pub(super) fn first_sampled_column(row_index: usize) -> usize {
    FIRST_SAMPLED_COLUMNS[row_index % FIRST_SAMPLED_COLUMNS.len()]
}

/// The conversion of linear R, G and B to the largest of L', M' and S' in
/// Dolby's LMS. The mean of the largest over the picture inside the bars is
/// Dolby Vision's L1 average
pub(crate) struct MaxLms {
    inverse_eotf: PqInverseEotf,
}

impl MaxLms {
    pub(crate) fn new() -> MaxLms {
        MaxLms {
            inverse_eotf: PqInverseEotf::new(),
        }
    }

    /// The largest of L', M' and S' of the pixel with linear R, G and B
    /// `rgb`. The inverse EOTF rises, so the largest E' is the largest
    /// linear value's
    pub(crate) fn max_lms_e(&self, [r, g, b]: [f64; 3]) -> f64 {
        let [l, m, s] =
            RGB_TO_LMS.map(|[from_r, from_g, from_b]| from_r * r + from_g * g + from_b * b);

        self.inverse_eotf.encode(l.max(m).max(s))
    }

    pub(super) fn inverse_eotf(&self) -> &PqInverseEotf {
        &self.inverse_eotf
    }

    /// `max_lms_e` of each of four pixels. `r`, `g` and `b` hold the four
    /// pixels' linear R, G and B. The results are `max_lms_e`'s bit for
    /// bit: the same operations in the same order
    #[inline(always)]
    pub(super) fn max_lms_e_x4<S: Simd>(&self, [r, g, b]: [f64x4<S>; 3]) -> f64x4<S> {
        let [l_row, m_row, s_row] = RGB_TO_LMS;
        let l = r * l_row[0] + g * l_row[1] + b * l_row[2];
        let m = r * m_row[0] + g * m_row[1] + b * m_row[2];
        let s = r * s_row[0] + g * s_row[1] + b * s_row[2];

        self.inverse_eotf.encode_x4(l.max(m).max(s))
    }
}

#[cfg(test)]
mod tests {
    use super::super::pq::PqEotf;
    use super::*;

    #[test]
    fn a_grey_keeps_its_e_and_a_colour_takes_its_largest_lms() {
        let (eotf, lms) = (PqEotf::new(), MaxLms::new());
        let linear = |e: f64| eotf.linear(e);

        // M's and S's rows of the matrix add up to 1, L's to one 16384th
        // less
        for e in [0.0, 0.25, 0.5, 1.0] {
            assert!((lms.max_lms_e([linear(e); 3]) - e).abs() < 1e-6, "{e}");
        }

        // a saturated red's L takes most of it, and blue reaches S alone
        let red = lms.max_lms_e([linear(0.6), 0.0, 0.0]);
        let l = linear(0.6) * RGB_TO_LMS[0][0];
        assert!((red - PqInverseEotf::new().encode(l)).abs() < 1e-12);
        let blue = lms.max_lms_e([0.0, 0.0, linear(0.6)]);
        assert!(blue > red, "S keeps 97 % of blue, L 44 % of red");
    }

    #[test]
    fn four_rows_sample_each_corner_of_a_square_once() {
        let mut corners: Vec<(usize, usize)> = (0..4)
            .map(|row| (first_sampled_column(row) % 2, row % 2))
            .collect();
        corners.sort_unstable();

        assert_eq!(corners, [(0, 0), (0, 1), (1, 0), (1, 1)]);
        // a first column of LMS_SAMPLE_STEP or more is never sampled
        assert!(
            FIRST_SAMPLED_COLUMNS
                .iter()
                .all(|&column| column < LMS_SAMPLE_STEP)
        );
    }
}
