use super::max_rgb::RowMaxima;
use super::scene_statistics::BlackPixels;

/// The black rows of a band of a frame's rows, and the black columns at the
/// band's sides. A frame's bars come from the edges of all its bands
#[derive(Debug)]
pub(crate) struct BandEdges {
    /// Each row's pixels when every one of them is black. `None` for a row
    /// with a pixel that is not black
    rows: Vec<Option<BlackPixels>>,
    left: SideColumns,
    right: SideColumns,
}

impl BandEdges {
    /// The edges of a band of a frame `width` pixels wide
    pub(crate) fn new(width: usize) -> BandEdges {
        BandEdges {
            rows: Vec::new(),
            left: SideColumns::new(width),
            right: SideColumns::new(width),
        }
    }

    /// Adds the band's next row. `black_row` holds the row's pixels when
    /// every one of them is black
    pub(crate) fn add_row(&mut self, black_row: Option<BlackPixels>, row: &RowMaxima<'_>) {
        if black_row.is_none() {
            let pixels = || {
                (row.max_linear.iter().enumerate())
                    .map(|(column, &linear)| (linear, row.max_lms_e_at(column)))
            };
            self.left.add_row(pixels());
            self.right.add_row(pixels().rev());
        }

        self.rows.push(black_row);
    }

    /// Forgets the previous frame's rows and columns
    pub(crate) fn clear(&mut self) {
        self.rows.clear();
        self.left.clear();
        self.right.clear();
    }
}

/// The black columns at one side of a band, in the band's rows that are not
/// black throughout
#[derive(Debug)]
struct SideColumns {
    /// The black pixels of each column, counted from the side. It holds one
    /// column more than the widest pillar, so a wider run shows
    columns: Vec<BlackPixels>,
    /// The most columns a pillar may take
    widest_pillar: usize,
    /// How many columns from the side are black in every row added
    black_run: usize,
    /// How many columns from the side hold a counted pixel
    counted: usize,
}

impl SideColumns {
    /// The columns at one side of a frame `width` pixels wide
    fn new(width: usize) -> SideColumns {
        let widest_pillar = width / 4;
        let kept = (widest_pillar + 1).min(width);

        SideColumns {
            columns: vec![BlackPixels::default(); kept],
            widest_pillar,
            black_run: kept,
            counted: 0,
        }
    }

    /// Counts the black pixels of a row up to its first pixel that is not
    /// black. `pixels` runs from the side inward. Each pixel is its linear
    /// maxRGB and its largest of L', M' and S'. The largest of L', M' and S'
    /// is `None` for a pixel that is not sampled
    fn add_row(&mut self, pixels: impl Iterator<Item = (f64, Option<f64>)>) {
        let mut black_run = 0;
        for (column, (linear, max_lms_e)) in self.columns[..self.black_run].iter_mut().zip(pixels) {
            if !column.add_if_black(linear, max_lms_e) {
                break;
            }

            black_run += 1;
        }

        self.counted = self.counted.max(black_run);
        self.black_run = black_run;
    }

    fn clear(&mut self) {
        self.columns[..self.counted].fill(BlackPixels::default());
        self.black_run = self.columns.len();
        self.counted = 0;
    }
}

/// The pixels of a frame's bars and pillars. `bands` holds the edges of the
/// frame's bands, top to bottom.
///
/// The bars are as `bar_pixels` finds them. The pillars are the black
/// columns at the left and the right of the rows that are not black
/// throughout. Both pillars are as wide as the narrower of the left and
/// right runs of black columns. No pixel of a black row between the bars is
/// part of a pillar. A frame has no pillars when they are wider than a
/// quarter of its width
pub(crate) fn frame_bars(bands: &[&BandEdges]) -> BlackPixels {
    let mut black = bar_pixels(bands.iter().flat_map(|band| band.rows.iter().copied()));

    let pillar = bands
        .iter()
        .map(|band| band.left.black_run.min(band.right.black_run))
        .min()
        .unwrap_or(0);
    let widest_pillar = bands.first().map_or(0, |band| band.left.widest_pillar);
    let pillar = if pillar > widest_pillar { 0 } else { pillar };
    for band in bands {
        let sides = band.left.columns[..pillar]
            .iter()
            .chain(&band.right.columns[..pillar]);
        for &column in sides {
            black += column;
        }
    }

    black
}

/// The pixels of a frame's bars. `rows` gives the frame's rows, top to
/// bottom. A row is its pixels when every one of them is black. It is
/// `None` otherwise.
///
/// The bars are the black rows at the top and the bottom. Both bars are as
/// tall as the shorter of the top and bottom runs of black rows. A frame
/// has no bars when they are taller than a quarter of its height
pub(crate) fn bar_pixels(
    rows: impl DoubleEndedIterator<Item = Option<BlackPixels>> + Clone,
) -> BlackPixels {
    let height = rows.clone().count();
    let top = rows.clone().take_while(Option::is_some).count();
    let bottom = rows.clone().rev().take_while(Option::is_some).count();
    let bar = top.min(bottom);
    let bar = if bar > height / 4 { 0 } else { bar };

    let mut black = BlackPixels::default();
    for row in rows.clone().take(bar).chain(rows.rev().take(bar)).flatten() {
        black += row;
    }

    black
}

#[cfg(test)]
mod tests {
    use super::super::pq::PqEotf;
    use super::super::scene_statistics::{FrameStatistics, units_up};
    use super::*;

    /// E' of a black pixel in unit 1
    const NOISE: f64 = 0.01;

    /// E' of a pixel of the picture
    const PICTURE: f64 = 0.5;

    /// The bars of a frame of `rows`, cut into bands of `band_rows` rows.
    /// Each row holds the E' of its grey pixels. Every pixel is sampled. A
    /// grey pixel's largest of L', M' and S' is taken to be its E'
    fn bars(rows: &[Vec<f64>], band_rows: usize) -> BlackPixels {
        let eotf = PqEotf::new();
        let mut statistics = FrameStatistics::new();
        let bands: Vec<BandEdges> = rows
            .chunks(band_rows)
            .map(|band| {
                let mut edges = BandEdges::new(rows[0].len());
                for row in band {
                    let max_linear: Vec<f64> = row.iter().map(|&e| eotf.linear(e)).collect();
                    let units: Vec<u32> = max_linear.iter().map(|&l| units_up(l)).collect();
                    let maxima = RowMaxima {
                        max_e: row,
                        max_linear: &max_linear,
                        units: &units,
                        max_lms_e: row,
                        lms_first_column: 0,
                        lms_sample_step: 1,
                        largest: [row.iter().copied().fold(0.0, f64::max); 3],
                    };
                    let black_row = statistics.count_row(&maxima);
                    edges.add_row(black_row, &maxima);
                }

                edges
            })
            .collect();

        frame_bars(&bands.iter().collect::<Vec<_>>())
    }

    /// The `BlackPixels` of `pixels`. Each pixel is given as its E', like
    /// the rows of `bars`
    fn black(pixels: impl IntoIterator<Item = f64>) -> BlackPixels {
        let eotf = PqEotf::new();
        let mut black = BlackPixels::default();
        for e in pixels {
            assert!(black.add_if_black(eotf.linear(e), Some(e)), "{e} is black");
        }

        black
    }

    /// A row `width` pixels wide with `pillar` black pixels at each side
    fn row(width: usize, pillar: usize) -> Vec<f64> {
        let side = vec![0.0; pillar];
        [side.clone(), vec![PICTURE; width - 2 * pillar], side].concat()
    }

    #[test]
    fn the_bars_are_the_black_rows_at_the_top_and_the_bottom() {
        // a noisy bar of 2 rows above a picture of 8 and one below
        let mut noisy = vec![0.0; 16];
        noisy[3] = NOISE;
        let frame = [
            vec![noisy.clone(), vec![0.0; 16]],
            vec![row(16, 0); 8],
            vec![vec![0.0; 16], noisy],
        ]
        .concat();

        for band_rows in [1, 3, 12] {
            let expected = black([0.0; 62].into_iter().chain([NOISE, NOISE]));
            assert_eq!(bars(&frame, band_rows), expected, "bands of {band_rows}");
        }
    }

    #[test]
    fn each_side_takes_the_shorter_black_run() {
        // a dark sky of 3 rows above the picture, a bar of one row below
        let frame = [
            vec![vec![0.0; 8]; 3],
            vec![row(8, 0); 8],
            vec![vec![0.0; 8]],
        ]
        .concat();
        assert_eq!(bars(&frame, 4), black([0.0; 16]));

        // black at the left alone
        let left_dark = [vec![0.0; 3], vec![PICTURE; 5]].concat();
        assert_eq!(bars(&[row(8, 2), left_dark], 1), BlackPixels::default());
    }

    #[test]
    fn the_pillars_are_the_black_columns_of_the_rows_that_hold_picture() {
        // pillars of 2 beside a picture of 12 rows, a black row at its
        // middle
        let mut frame = vec![row(12, 2); 12];
        frame[6] = vec![0.0; 12];

        let expected = black([0.0; 4 * 11]);
        assert_eq!(bars(&frame, 5), expected);
    }

    #[test]
    fn bars_and_pillars_together_take_each_black_pixel_once() {
        let frame = [
            vec![vec![0.0; 16]; 2],
            vec![row(16, 3); 12],
            vec![vec![0.0; 16]; 2],
        ]
        .concat();

        let expected = black([0.0; 4 * 16 + 6 * 12]);
        assert_eq!(bars(&frame, 4), expected);
    }

    #[test]
    fn black_wider_than_a_quarter_is_no_bar() {
        // 3 of 11 rows on each side, and 3 of 11 columns
        let tall = [
            vec![vec![0.0; 11]; 3],
            vec![row(11, 0); 5],
            vec![vec![0.0; 11]; 3],
        ]
        .concat();
        assert_eq!(bars(&tall, 4), BlackPixels::default());

        let wide = vec![row(11, 3); 8];
        assert_eq!(bars(&wide, 4), BlackPixels::default());

        // 2 of 8 columns is a quarter
        let quarter = vec![row(8, 2); 8];
        assert_eq!(bars(&quarter, 4), black([0.0; 32]));
    }

    #[test]
    fn a_black_frame_has_no_bars() {
        let frame = vec![vec![0.0; 8]; 8];
        assert_eq!(bars(&frame, 3), BlackPixels::default());
    }

    #[test]
    fn one_bright_pixel_ends_a_bar_and_a_pillar() {
        let mut edge = vec![0.0; 8];
        edge[7] = PICTURE;
        let frame = [vec![edge.clone()], vec![row(8, 1); 6], vec![edge]].concat();

        // the top and bottom rows hold a bright pixel, so they are no bars.
        // It is their last pixel, so the right side has no pillar
        assert_eq!(bars(&frame, 2), BlackPixels::default());
    }
}
