use bytemuck::{Pod, Zeroable};

use super::bars::bar_pixels;
use super::gpu_kernel::{FrameShape, GpuFailure, Output, Outputs};
use super::scene_statistics::{BLACK_UNITS, BlackPixels, FrameStatistics, WholeFrame};

/// What a row of pixels counted, as gpu_kernel.wgsl's `RowCounts` holds it
#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
pub(super) struct RowCounts {
    brightest_unit: u32,
    in_unit_one: u32,
    first_not_black: u32,
    not_black_end: u32,
    sum: f32,
    max_lms_sum: f32,
    max_lms_samples: u32,
}

impl RowCounts {
    /// The row's pixels when every one of them is black, as `bar_pixels`
    /// takes a row. `width` is the row's length
    fn black_pixels(&self, width: usize) -> Option<BlackPixels> {
        (self.brightest_unit <= BLACK_UNITS).then(|| BlackPixels {
            pixels: width as u64,
            in_unit_one: self.in_unit_one.into(),
            sum: self.sum.into(),
            max_lms_sum: self.max_lms_sum.into(),
            max_lms_samples: self.max_lms_samples.into(),
        })
    }
}

/// What a column of a pillar counted, as gpu_kernel.wgsl's `ColumnCounts`
/// holds it
#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
pub(super) struct ColumnCounts {
    pixels: u32,
    in_unit_one: u32,
    sum: f32,
    max_lms_sum: f32,
    max_lms_samples: u32,
}

impl From<&ColumnCounts> for BlackPixels {
    fn from(column: &ColumnCounts) -> BlackPixels {
        BlackPixels {
            pixels: column.pixels.into(),
            in_unit_one: column.in_unit_one.into(),
            sum: column.sum.into(),
            max_lms_sum: column.max_lms_sum.into(),
            max_lms_samples: column.max_lms_samples.into(),
        }
    }
}

/// What a frame counted as a whole, as gpu_kernel.wgsl's `FrameCounts`
/// holds it
#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
pub(super) struct FrameCounts {
    /// The number of the submission that counted the frame
    frame_number: u32,
    pillar: u32,
    /// As f32 bits
    largest_e: [u32; 3],
    largest_channel_units: [u32; 3],
    /// As f32 bits
    brightest_block: u32,
    /// The units of the largest R, G and B
    max_scl: [u32; 3],
}

/// A frame's counts as the kernel read them back
pub(super) struct GpuCounts<'a> {
    histogram: &'a [u32],
    rows: &'a [RowCounts],
    block_sums: &'a [u32],
    frame: &'a FrameCounts,
    /// The left pillar's columns from the side inward, then the right
    /// pillar's
    columns: &'a [ColumnCounts],
    #[cfg(test)]
    pixel_units: &'a [u32],
    shape: FrameShape,
}

impl<'a> GpuCounts<'a> {
    /// The counts in `bytes`, a readback buffer that holds `outputs`
    pub(super) fn new(bytes: &'a [u8], outputs: &Outputs, shape: FrameShape) -> GpuCounts<'a> {
        let copy = |output: &Output| &bytes[output.readback.clone()];

        GpuCounts {
            histogram: bytemuck::cast_slice(copy(&outputs.histogram)),
            rows: bytemuck::cast_slice(copy(&outputs.rows)),
            block_sums: bytemuck::cast_slice(copy(&outputs.block_sums)),
            frame: bytemuck::from_bytes(copy(&outputs.frame)),
            columns: bytemuck::cast_slice(copy(&outputs.columns)),
            #[cfg(test)]
            pixel_units: bytemuck::cast_slice(copy(&outputs.pixel_units)),
            shape,
        }
    }

    /// Fails unless these are the counts of submission `frame_number`, and
    /// the histogram holds every pixel of the frame. A fault can end a
    /// frame's commands early. Some backends report no error for it
    pub(super) fn check(&self, frame_number: u32) -> Result<(), GpuFailure> {
        if self.frame.frame_number != frame_number {
            return Err(GpuFailure(format!(
                "the GPU gave the counts of submission {} for {frame_number}",
                self.frame.frame_number
            )));
        }

        let counted: u64 = self.histogram.iter().map(|&count| u64::from(count)).sum();
        let pixels = (self.shape.width * self.shape.height) as u64;
        if counted != pixels {
            return Err(GpuFailure(format!(
                "the GPU counted {counted} pixels of a frame of {pixels}"
            )));
        }

        Ok(())
    }

    /// Counts the frame's pixels into `statistics`. `statistics` must hold
    /// no pixel yet. Takes the frame's bars out of the counts
    pub(super) fn count_into(&self, statistics: &mut FrameStatistics) {
        statistics.count_whole_frame(self.whole_frame());
        statistics.leave_out(self.bars());
    }

    /// The frame's counts. The rows' sums add up in f64, top to bottom
    fn whole_frame(&self) -> WholeFrame<'a> {
        let brightest_unit = (self.rows.iter())
            .map(|row| row.brightest_unit as usize)
            .max()
            .unwrap_or(0);
        let (mut sum, mut max_lms_sum, mut max_lms_samples) = (0.0, 0.0, 0);
        for row in self.rows {
            sum += f64::from(row.sum);
            max_lms_sum += f64::from(row.max_lms_sum);
            max_lms_samples += u64::from(row.max_lms_samples);
        }

        WholeFrame {
            histogram: &self.histogram[..=brightest_unit],
            pixels: (self.shape.width * self.shape.height) as u64,
            sum,
            max_lms_sum,
            max_lms_samples,
            largest_units: self.frame.max_scl,
            brightest_block: f64::from(f32::from_bits(self.frame.brightest_block)),
        }
    }

    /// The pixels of the frame's bars and pillars, as `bars::frame_bars`
    /// finds them
    fn bars(&self) -> BlackPixels {
        let width = self.shape.width;
        let mut black = bar_pixels(self.rows.iter().map(|row| row.black_pixels(width)));

        let pillar = self.frame.pillar as usize;
        let (left, right) = self.columns.split_at(self.shape.kept_columns);
        for column in left[..pillar].iter().chain(&right[..pillar]) {
            black += BlackPixels::from(column);
        }

        black
    }

    /// The luma sum of each of the frame's blocks, row by row
    pub(super) fn block_sums(&self) -> &'a [u32] {
        self.block_sums
    }

    /// Each pixel's unit, row by row. Empty unless the kernel writes them
    #[cfg(test)]
    pub(super) fn pixel_units(&self) -> &'a [u32] {
        self.pixel_units
    }
}
