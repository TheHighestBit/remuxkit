use std::collections::VecDeque;
use std::mem;
use std::ops::Range;

use super::frame_planes::FramePlanes;
use super::max_rgb::{TEN_BIT_CODES, sample_code};

/// About how many blocks wide a picture is. A block's side is the width
/// over this, rounded
const BLOCKS_ACROSS: usize = 960;

/// How many frames on each side of a frame its change is compared with
const NEIGHBOURS: usize = 2;

/// How many of the newest changes the detector keeps. A decision needs its
/// frame's change and the changes of `NEIGHBOURS` frames on each side
const KEPT_CHANGES: usize = 2 * NEIGHBOURS + 1;

/// A frame opens a scene only when its change is at least this many times
/// its neighbours' mean change
const MIN_CHANGE_RATIO: f64 = 2.5;

/// How large a frame's step must be to open a scene, in percent of the
/// 1024 codes of a 10-bit sample. A small light flickering in a dark shot
/// steps by 0.5 to 2 %
const MIN_STEP: f64 = 2.0;

/// Added to the neighbours' mean change before a frame's change is divided
/// by it. A still shot's mean change is 0
const MEAN_OFFSET: f64 = 0.001;

/// The square blocks the detector sums a picture's luma over
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LumaBlocks {
    /// How many luma samples a block's side spans
    side: usize,
    columns: usize,
    rows: usize,
    /// How many luma samples a row of the picture has
    width: usize,
}

impl LumaBlocks {
    /// The blocks of a picture of `width` by `height` luma samples. A
    /// block's side is `width` over `BLOCKS_ACROSS`, rounded. It is at
    /// least one sample. Rows and columns that do not fill a block are left
    /// out
    pub(crate) fn new(width: usize, height: usize) -> LumaBlocks {
        let side = ((width + BLOCKS_ACROSS / 2) / BLOCKS_ACROSS).max(1);

        LumaBlocks {
            side,
            columns: width / side,
            rows: height / side,
            width,
        }
    }

    /// How many blocks the picture has
    pub(crate) fn len(&self) -> usize {
        self.columns * self.rows
    }

    /// How many rows of blocks the picture has
    pub(crate) fn rows(&self) -> usize {
        self.rows
    }

    /// How many blocks a row of blocks has
    pub(crate) fn columns(&self) -> usize {
        self.columns
    }

    /// How many luma samples a block's side spans
    pub(crate) fn side(&self) -> usize {
        self.side
    }

    /// The rows of luma samples that `block_rows` cover
    pub(crate) fn luma_rows(&self, block_rows: Range<usize>) -> Range<usize> {
        block_rows.start * self.side..block_rows.end * self.side
    }

    /// How many luma samples the blocks cover
    fn samples(&self) -> usize {
        self.len() * self.side * self.side
    }

    /// Sums the luma codes of each block of `frame` in `block_rows`. `sums`
    /// receives one sum per block of those rows, row by row
    pub(crate) fn sum_block_rows(
        &self,
        frame: &FramePlanes<'_>,
        block_rows: Range<usize>,
        sums: &mut [u32],
    ) {
        debug_assert_eq!(frame.size.0, self.width);
        let mut scratch = Vec::new();
        for (block_row, row_sums) in block_rows.zip(sums.chunks_exact_mut(self.columns)) {
            row_sums.fill(0);
            let first = block_row * self.side;
            for row in first..first + self.side {
                let samples = frame.luma_row(row, &mut scratch);
                add_row_to_block_sums(self.side, row_sums, samples);
            }
        }
    }
}

/// Adds each block of `side` luma samples of `samples` to its sum in `sums`
fn add_row_to_block_sums(side: usize, sums: &mut [u32], samples: &[[u8; 2]]) {
    // a 4K picture's side is 4, a 1080p picture's 2
    match side {
        4 => add_row_to_sums_of_blocks::<4>(sums, samples),
        2 => add_row_to_sums_of_blocks::<2>(sums, samples),
        _ => {
            for (sum, block) in sums.iter_mut().zip(samples.chunks_exact(side)) {
                *sum += block
                    .iter()
                    .map(|&s| u32::from(sample_code(s)))
                    .sum::<u32>();
            }
        }
    }
}

/// Adds each block of `SIDE` luma samples of `samples` to its sum in
/// `sums`. A side known when compiling lets the loop vectorize across
/// blocks
fn add_row_to_sums_of_blocks<const SIDE: usize>(sums: &mut [u32], samples: &[[u8; 2]]) {
    let (blocks, _) = samples.as_chunks::<SIDE>();
    for (sum, block) in sums.iter_mut().zip(blocks) {
        *sum += block
            .iter()
            .map(|&s| u32::from(sample_code(s)))
            .sum::<u32>();
    }
}

/// Finds the frames that open a scene, one frame at a time in display
/// order.
///
/// A frame's change is the mean absolute difference of its block means
/// from the frame before, in percent of the 1024 codes of a 10-bit sample.
/// The first frame's change is 0. A frame's step is the smaller of its
/// change and the absolute difference between its change and the change
/// of the frame before.
///
/// A frame opens a scene when its change is at least `MIN_CHANGE_RATIO`
/// times the mean change of the `NEIGHBOURS` frames on each side, and its
/// step is at least `MIN_STEP`. The mean leaves out the first frame and
/// any frame past the last. The first frame always opens a scene
pub(crate) struct ShotCuts {
    blocks: LumaBlocks,
    /// The block sums of the frame added last
    last_sums: Option<Vec<u32>>,
    /// The change of each frame from the frame before, for the newest
    /// frames a decision still needs
    changes: VecDeque<f64>,
    /// The index of the frame whose change comes first in `changes`
    first_in_changes: usize,
    /// How many frames have been added
    frames: usize,
}

impl ShotCuts {
    pub(crate) fn new(blocks: LumaBlocks) -> ShotCuts {
        ShotCuts {
            blocks,
            last_sums: None,
            changes: VecDeque::with_capacity(KEPT_CHANGES),
            first_in_changes: 0,
            frames: 0,
        }
    }

    /// Adds the next frame. `sums` holds the sum of each of its blocks.
    /// Afterwards `sums` holds the block sums of the frame before. It is
    /// empty after the first frame. Returns whether the frame `NEIGHBOURS`
    /// frames before it opens a scene. The result is `None` until that frame
    /// exists
    pub(crate) fn add_frame(&mut self, sums: &mut Vec<u32>) -> Option<bool> {
        let change = (self.last_sums.as_ref()).map_or(0.0, |before| self.change(before, sums));
        if self.changes.len() == KEPT_CHANGES {
            self.changes.pop_front();
            self.first_in_changes += 1;
        }

        self.changes.push_back(change);
        mem::swap(self.last_sums.get_or_insert_default(), sums);
        self.frames += 1;
        let decided = self.frames.checked_sub(NEIGHBOURS + 1)?;

        Some(self.opens_scene(decided))
    }

    /// Decides the frames `add_frame` left undecided, in order. They are
    /// the last `NEIGHBOURS` frames, or every frame of a shorter stream.
    /// Each entry is whether that frame opens a scene
    pub(crate) fn finish(&self) -> Vec<bool> {
        let undecided = self.frames.saturating_sub(NEIGHBOURS)..self.frames;

        undecided.map(|frame| self.opens_scene(frame)).collect()
    }

    /// The change of a frame from the frame before. `before` and `sums`
    /// hold the block sums of the two frames
    fn change(&self, before: &[u32], sums: &[u32]) -> f64 {
        let difference: u64 = before
            .iter()
            .zip(sums)
            .map(|(&a, &b)| u64::from(a.abs_diff(b)))
            .sum();
        let samples = self.blocks.samples().max(1) as f64;

        difference as f64 / samples * 100.0 / f64::from(TEN_BIT_CODES)
    }

    /// Whether `frame` opens a scene. `changes` must still hold the change
    /// of `frame` and of each added frame within `NEIGHBOURS` of it
    fn opens_scene(&self, frame: usize) -> bool {
        if frame == 0 {
            return true;
        }

        let change_of = |index: usize| self.changes[index - self.first_in_changes];
        let change = change_of(frame);
        let step = change.min((change - change_of(frame - 1)).abs());
        let first_neighbour = frame.saturating_sub(NEIGHBOURS).max(1);
        let last_neighbour = (frame + NEIGHBOURS).min(self.frames - 1);
        let (sum, count) = (first_neighbour..=last_neighbour)
            .filter(|&neighbour| neighbour != frame)
            .map(change_of)
            .fold((0.0, 0_u32), |(sum, count), neighbour_change| {
                (sum + neighbour_change, count + 1)
            });
        let mean = sum / f64::from(count.max(1));

        change / (mean + MEAN_OFFSET) >= MIN_CHANGE_RATIO && step >= MIN_STEP
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hdr10plus_measure::frame_planes::PlaneLayout;

    /// Four block codes close together
    const CLOSE_CODES: [u32; 4] = [400, 420, 440, 460];

    /// Four block codes far apart
    const SPREAD_CODES: [u32; 4] = [100, 700, 300, 900];

    /// The indices of the frames that open a scene. Each entry of `sums` is
    /// one frame's block sums. A frame is one row of blocks of one sample
    fn cuts(sums: &[Vec<u32>]) -> Vec<usize> {
        let mut shot_cuts = ShotCuts::new(LumaBlocks::new(sums[0].len(), 1));
        let mut opens = Vec::new();
        for frame in sums {
            opens.extend(shot_cuts.add_frame(&mut frame.clone()));
        }

        opens.extend(shot_cuts.finish());
        assert_eq!(opens.len(), sums.len());

        opens
            .into_iter()
            .enumerate()
            .filter_map(|(frame, opens_scene)| opens_scene.then_some(frame))
            .collect()
    }

    /// `frames` frames of four one-sample blocks. Each frame holds `codes`
    /// plus its index times `shift`. Odd frames are one code higher, as
    /// grain
    fn shot(codes: [u32; 4], frames: i32, shift: i32) -> Vec<Vec<u32>> {
        (0..frames)
            .map(|frame| {
                let offset = shift * frame + frame % 2;
                codes
                    .map(|code| code.saturating_add_signed(offset))
                    .to_vec()
            })
            .collect()
    }

    #[test]
    fn a_blocks_side_is_the_width_over_960_rounded() {
        let side = |width, height| LumaBlocks::new(width, height).side;

        assert_eq!(side(3840, 2160), 4);
        assert_eq!(side(1920, 1080), 2);
        assert_eq!(side(1280, 720), 1);
        assert_eq!(side(100, 50), 1);
        assert_eq!(LumaBlocks::new(3840, 1634).rows(), 408);
    }

    #[test]
    fn a_blocks_sum_holds_its_square_and_leaves_out_a_partial_one() {
        // 1922 by 3: blocks of 2, the last column and the last row left out
        let blocks = LumaBlocks::new(1922, 3);
        let codes: Vec<u16> = (0..3)
            .flat_map(|row| (0..1922).map(move |x| x / 2 + row))
            .collect();
        let plane: Vec<u8> = codes.iter().flat_map(|code| code.to_le_bytes()).collect();
        let luma_only = FramePlanes {
            layout: PlaneLayout::Planar,
            size: (1922, 3),
            planes: [&plane, &[], &[]],
            strides: [2 * 1922, 0, 0],
        };
        let mut sums = vec![0; blocks.len()];
        blocks.sum_block_rows(&luma_only, 0..blocks.rows(), &mut sums);

        assert_eq!((blocks.len(), blocks.rows()), (961, 1));
        // columns 2b and 2b + 1 of rows 0 and 1
        let expected: Vec<u32> = (0..961).map(|b| 4 * b + 2).collect();
        assert_eq!(sums, expected);
    }

    #[test]
    fn a_hard_cut_opens_a_scene_and_grain_does_not() {
        let frames = [shot(CLOSE_CODES, 10, 0), shot(SPREAD_CODES, 10, 0)];

        assert_eq!(cuts(&frames.concat()), [0, 10]);
    }

    #[test]
    fn steady_motion_and_a_fade_open_no_scene() {
        let pan = shot(CLOSE_CODES, 20, 6);
        let fade_to_black = shot(CLOSE_CODES, 20, -20);

        assert_eq!(cuts(&pan), [0]);
        assert_eq!(cuts(&fade_to_black), [0]);
    }

    #[test]
    fn a_flash_opens_a_scene_and_its_end_does_not() {
        let mut frames = shot(CLOSE_CODES, 20, 0);
        frames[10] = vec![900; 4];

        assert_eq!(cuts(&frames), [0, 10]);
    }

    #[test]
    fn a_light_flickering_in_a_dark_shot_opens_no_scene() {
        // a lamp lights one block for one frame in four, a step of about 1 %
        let mut flickering = shot([100, 110, 120, 130], 16, 0);
        for frame in [4, 8, 12] {
            flickering[frame][0] += 40;
        }
        let frames = [flickering, shot([60, 200, 80, 180], 10, 0)];

        assert_eq!(cuts(&frames.concat()), [0, 16]);
    }

    #[test]
    fn the_last_frames_are_decided_with_the_neighbours_they_have() {
        let frames = [shot(CLOSE_CODES, 10, 0), shot(SPREAD_CODES, 1, 0)];

        assert_eq!(cuts(&frames.concat()), [0, 10]);
        assert_eq!(cuts(&[vec![500; 4]]), [0]);
        assert_eq!(cuts(&[vec![500; 4], vec![100; 4]]), [0, 1]);
    }
}
