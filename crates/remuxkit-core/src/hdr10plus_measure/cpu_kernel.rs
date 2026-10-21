use std::ops::Range;

use rayon::prelude::*;
use rayon::{ThreadPool, ThreadPoolBuilder};

use super::CodeConversion;
use super::bars::{self, BandEdges};
use super::frame_planes::FramePlanes;
use super::scene_statistics::{BlockMeans, FrameStatistics};
use super::shot_cuts::LumaBlocks;
use crate::dovi::Failure;

/// How many bands of rows a frame is cut into for the workers. More bands
/// than workers keep each worker busy to the frame's end
const BANDS: usize = 32;

/// The per-pixel half of the measurement on the CPU, in f64. Its workers
/// count the bands of a frame's rows at once
pub(super) struct CpuKernel {
    bands: Vec<Band>,
    workers: ThreadPool,
}

impl CpuKernel {
    /// The kernel for the frames of `conversion`
    pub(super) fn new(conversion: &CodeConversion) -> Result<CpuKernel, Failure> {
        let workers = ThreadPoolBuilder::new()
            .thread_name(|worker| format!("measure {worker}"))
            .build()
            .map_err(|e| {
                Failure::Stream(format!("the measurement's workers did not start: {e}"))
            })?;

        Ok(CpuKernel {
            bands: bands(&conversion.blocks, conversion.size),
            workers,
        })
    }

    /// Counts the pixels of `frame` into `statistics`. `statistics` must
    /// hold no pixel yet. Takes the frame's bars out of the counts. Sums the
    /// frame's blocks into `block_sums`, row by row
    pub(super) fn count_frame(
        &mut self,
        conversion: &CodeConversion,
        frame: &FramePlanes<'_>,
        statistics: &mut FrameStatistics,
        block_sums: &mut Vec<u32>,
    ) {
        let CodeConversion {
            to_rgb,
            eotf,
            lms,
            blocks,
            ..
        } = conversion;
        let bands = &mut self.bands;
        self.workers.install(|| {
            bands.par_iter_mut().for_each(|band| {
                band.edges.clear();
                to_rgb.each_row(frame, band.luma_rows.clone(), eotf, lms, |row| {
                    let black_row = band.statistics.count_row(row);
                    band.block_means.add_row(row.max_e);
                    band.edges.add_row(black_row, row);
                });
                band.statistics.take_brightest_block(&mut band.block_means);
                blocks.sum_block_rows(frame, band.block_rows.clone(), &mut band.sums);
            });
        });

        block_sums.clear();
        for band in bands.iter_mut() {
            statistics.take_band(&mut band.statistics);
            block_sums.extend_from_slice(&band.sums);
        }

        let edges: Vec<&BandEdges> = bands.iter().map(|band| &band.edges).collect();
        statistics.leave_out(bars::frame_bars(&edges));
    }
}

/// A band of a frame's rows, and what its worker counted in them
struct Band {
    luma_rows: Range<usize>,
    block_rows: Range<usize>,
    statistics: FrameStatistics,
    block_means: BlockMeans,
    edges: BandEdges,
    /// The luma sums of the band's blocks
    sums: Vec<u32>,
}

/// The bands a frame of `width` by `height` is cut into. A band holds whole
/// rows of `blocks`. The last band also holds the rows that fill no block
fn bands(blocks: &LumaBlocks, (width, height): (usize, usize)) -> Vec<Band> {
    let block_row_count = blocks.rows();
    let count = BANDS.min(block_row_count).max(1);
    let band = |index: usize| {
        let block_rows = index * block_row_count / count..(index + 1) * block_row_count / count;
        let mut luma_rows = blocks.luma_rows(block_rows.clone());
        if index + 1 == count {
            luma_rows.end = height;
        }

        let sums = vec![0; block_rows.len() * blocks.columns()];
        Band {
            luma_rows,
            block_rows,
            statistics: FrameStatistics::new(),
            block_means: BlockMeans::new(blocks),
            edges: BandEdges::new(width),
            sums,
        }
    };

    (0..count).map(band).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bands_hold_every_row_once_in_order() {
        for (width, height) in [(3840, 1634), (1920, 1081), (64, 48), (7, 3)] {
            let blocks = LumaBlocks::new(width, height);
            let bands = bands(&blocks, (width, height));
            let (mut luma_row, mut block_row) = (0, 0);

            for band in &bands {
                assert_eq!(band.luma_rows.start, luma_row, "{width}x{height}");
                assert_eq!(band.block_rows.start, block_row, "{width}x{height}");
                (luma_row, block_row) = (band.luma_rows.end, band.block_rows.end);
            }
            assert_eq!(luma_row, height, "{width}x{height}");
            assert_eq!(block_row, blocks.rows(), "{width}x{height}");
        }
    }
}
