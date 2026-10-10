use super::pq::PqInverseEotf;

/// The matrix from linear BT.2020 R, G and B to Dolby's L, M and S. Each
/// row gives one of L, M and S. Dolby Vision RPUs carry it as
/// `rgb_to_lms_coef`, in 16384ths
const RGB_TO_LMS: [[f64; 3]; 3] = [
    [7222.0 / 16384.0, 8771.0 / 16384.0, 390.0 / 16384.0],
    [2654.0 / 16384.0, 12430.0 / 16384.0, 1300.0 / 16384.0],
    [0.0, 422.0 / 16384.0, 15962.0 / 16384.0],
];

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
}
