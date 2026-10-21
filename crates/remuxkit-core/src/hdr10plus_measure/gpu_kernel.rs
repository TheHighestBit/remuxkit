use std::collections::VecDeque;
use std::fmt;
use std::mem::{self, ManuallyDrop};
use std::ops::Range;
use std::panic::{self, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering::Release};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use bytemuck::{Pod, Zeroable};
use wgpu::util::DeviceExt as _;

use super::CodeConversion;
use super::frame_planes::{KeptFrame, PlaneLayout, TakenFrame};
use super::gpu_counts::{ColumnCounts, FrameCounts, GpuCounts, RowCounts};
use super::max_lms::{FIRST_SAMPLED_COLUMNS, RGB_TO_LMS};
use super::max_rgb::{B_CB, CHROMA_ZERO, G_CB, G_CR, R_CR, TEN_BIT_CODES};
use super::pq::{C1, C2, C3, EOTF_STEPS, M1, M2, OCTAVES, PIECE_BITS};
use super::scene_statistics::{BLACK_UNITS, LARGEST_UNIT, UNIT_COUNT};
use super::shared_gpu::{PlaneCopier, SharedGpu};

/// How many frames are on the GPU at once. While the GPU measures one, the
/// measuring thread places the frame before it
pub(super) const FRAMES_IN_FLIGHT: usize = 2;

/// How long a frame may take on the GPU. A GPU that takes longer counts as
/// hung. The slowest frame timed took 25 ms
pub(super) const FRAME_TIMEOUT: Duration = Duration::from_secs(10);

/// The threads of a `measure_rows` or a `find_pillar_and_max_scl`
/// workgroup
const WORKGROUP_SIZE: usize = 256;

/// The threads of a `sum_pillars` workgroup
const PILLAR_WORKGROUP_SIZE: usize = 64;

/// How many chunks of a row one thread of `measure_rows` takes at most
const MAX_CHUNKS_PER_THREAD: usize = 8;

/// Where the EOTF's cubics start in the kernel's tables, in f32s. The Y' of
/// each luma code comes first
const EOTF_TABLE: usize = TEN_BIT_CODES as usize;

/// Where the inverse EOTF's pieces start in the kernel's tables. Each cubic
/// of the EOTF takes four f32s
const INVERSE_TABLE: usize = EOTF_TABLE + 4 * EOTF_STEPS;

/// Where the matrix to L, M and S starts in the kernel's tables. Each piece
/// of the inverse EOTF takes two f32s
const LMS_MATRIX: usize = INVERSE_TABLE + 2 * ((OCTAVES as usize) << PIECE_BITS);

/// How many f32s the kernel's tables hold
const TABLES_LEN: usize = LMS_MATRIX + 3 * 3;

/// How many bits an f32 keeps of its mantissa
const F32_MANTISSA_BITS: u32 = f32::MANTISSA_DIGITS - 1;

/// What an f32's stored exponent is offset by
const F32_EXPONENT_BIAS: u64 = 127;

/// The binding of the first of the kernel's outputs. The outputs follow
/// it, in `Outputs::in_binding_order`
const FIRST_OUTPUT_BINDING: u32 = 5;

/// How many outputs the kernel writes
const OUTPUT_COUNT: usize = 6;

/// What the kernel knows of the frames, as gpu_kernel.wgsl's `Params` holds
/// it
#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
struct Params {
    width: u32,
    height: u32,
    chroma_width: u32,
    chroma_height: u32,
    side: u32,
    block_columns: u32,
    block_rows: u32,
    chunks: u32,
    kept_columns: u32,
    widest_pillar: u32,
    chroma_across: u32,
    chroma_down: u32,
    chroma_scale: f32,
    /// The number of the submission. Each submit writes it anew
    frame_number: u32,
}

/// Why the GPU kernel did not start, or stopped measuring
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GpuFailure(pub(super) String);

impl GpuFailure {
    /// `what`, then wgpu's `error` on one line. wgpu's errors span several
    /// lines. A job's warning takes one
    pub(super) fn of(what: &str, error: impl fmt::Display) -> GpuFailure {
        let error = error.to_string();
        let words: Vec<&str> = error.split_whitespace().collect();

        GpuFailure(format!("{what}: {}", words.join(" ")))
    }
}

impl fmt::Display for GpuFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Runs `work`, which calls wgpu. A panic in it becomes a `GpuFailure`
/// with wgpu's message
fn catch_wgpu_panic<T>(work: impl FnOnce() -> Result<T, GpuFailure>) -> Result<T, GpuFailure> {
    panic::catch_unwind(AssertUnwindSafe(work)).unwrap_or_else(|payload| {
        let message = (payload.downcast_ref::<&str>().copied())
            .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
            .unwrap_or("no message");
        Err(GpuFailure::of("wgpu panicked", message))
    })
}

/// The first error the device reported to wgpu's callbacks
#[derive(Clone, Default)]
pub(super) struct DeviceError(Arc<Mutex<Option<GpuFailure>>>);

impl DeviceError {
    fn record(&self, failure: GpuFailure) {
        let mut first = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        first.get_or_insert(failure);
    }

    fn check(&self) -> Result<(), GpuFailure> {
        match &*self.0.lock().unwrap_or_else(PoisonError::into_inner) {
            Some(failure) => Err(failure.clone()),
            None => Ok(()),
        }
    }
}

/// A buffer the kernel writes each frame, and where a readback buffer holds
/// its copy
pub(super) struct Output {
    buffer: wgpu::Buffer,
    /// In bytes
    pub(super) readback: Range<usize>,
}

/// The kernel's outputs
pub(super) struct Outputs {
    pub(super) histogram: Output,
    pub(super) rows: Output,
    pub(super) block_sums: Output,
    pub(super) frame: Output,
    pub(super) columns: Output,
    pub(super) pixel_units: Output,
    /// How many bytes a readback buffer of the outputs takes
    readback_len: usize,
}

impl Outputs {
    /// The outputs, from binding `FIRST_OUTPUT_BINDING` on
    fn in_binding_order(&self) -> [&Output; OUTPUT_COUNT] {
        [
            &self.histogram,
            &self.rows,
            &self.block_sums,
            &self.frame,
            &self.columns,
            &self.pixel_units,
        ]
    }
}

/// A frame on the GPU, or a slot free for one
struct Slot {
    readback: wgpu::Buffer,
    /// The frame, kept until its counts are read back. The CPU kernel
    /// measures it when the GPU fails
    kept: Option<KeptFrame>,
    /// The buffer of the slot's last copy of a frame, for its next copy
    spare: Vec<u8>,
    submitted: Option<Submitted>,
}

/// A frame's submission, and the map of its readback buffer
struct Submitted {
    index: wgpu::SubmissionIndex,
    /// The number the frame's counts carry back
    frame_number: u32,
    mapped: Receiver<Result<(), wgpu::BufferAsyncError>>,
}

/// The size of the frames, and how the kernel's work is cut
#[derive(Debug, Clone, Copy)]
pub(super) struct FrameShape {
    pub(super) width: usize,
    pub(super) height: usize,
    chroma_width: usize,
    chroma_height: usize,
    /// How many `measure_rows` workgroups a frame takes. Each takes a row of
    /// blocks. The last one also takes the rows that fill no block
    row_groups: usize,
    /// How many columns at each side the pillars' sums keep
    pub(super) kept_columns: usize,
}

/// The kernel's three entry points
struct Pipelines {
    measure_rows: wgpu::ComputePipeline,
    find_pillar_and_max_scl: wgpu::ComputePipeline,
    sum_pillars: wgpu::ComputePipeline,
}

/// The per-pixel half of the measurement on a GPU, in f32. It measures
/// 4:2:0 frames of 10-bit codes. All frames have one size and one
/// `PlaneLayout`. Up to `FRAMES_IN_FLIGHT` frames are on the GPU at once.
///
/// wgpu panics on a lost device unless handlers are installed. The kernel
/// installs them. A panic in wgpu fails the method that called wgpu with a
/// `GpuFailure`
pub(super) struct GpuKernel {
    device: wgpu::Device,
    /// Leaked by `Drop` when a frame hung
    queue: ManuallyDrop<wgpu::Queue>,
    /// Whether a frame, or its copy, took longer than `FRAME_TIMEOUT` on
    /// the GPU
    hung: bool,
    error: DeviceError,
    pipelines: Pipelines,
    params: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
    /// The Y', Cb and Cr planes. With P010, the second holds Cb and Cr, and
    /// the third is the same texture
    planes: [wgpu::Texture; 3],
    outputs: Outputs,
    shape: FrameShape,
    slots: Vec<Slot>,
    /// The slots of the frames on the GPU, oldest first
    in_flight: VecDeque<usize>,
    /// How many frames were submitted
    submitted_frames: u32,
    /// The layout every frame must have
    layout: PlaneLayout,
    /// Copies frames from their decoder's images into the planes. Only a
    /// P010 kernel on its decoder's device has one
    copier: Option<PlaneCopier>,
    /// The kernel's hold on a device it shares with the decoder. It goes
    /// once `Drop` has dropped or leaked the copier
    _hold: Option<KernelHold>,
    /// The step a test makes fail next
    #[cfg(test)]
    failing: Option<FailingStep>,
}

/// Where the GPU kernel runs
#[derive(Clone, Copy)]
pub(super) enum KernelGpu<'a> {
    /// On a device of its own
    Adapter(&'a wgpu::Adapter),
    /// On the device it shares with the decoder
    Shared(&'a SharedGpu),
}

/// A device that the kernel runs on, with its queue and its errors
pub(super) struct KernelDevice {
    pub(super) device: wgpu::Device,
    pub(super) queue: wgpu::Queue,
    pub(super) error: DeviceError,
    /// The kernel's hold on a device it shares with the decoder. `None` on
    /// a device of the kernel's own
    pub(super) hold: Option<KernelHold>,
}

/// A kernel's hold on the device it shares with the decoder. The copier
/// submits to wgpu's queue without wgpu's lock. One kernel at a time holds
/// the device for that. Dropping the hold frees the device
pub(super) struct KernelHold(pub(super) Arc<AtomicBool>);

impl Drop for KernelHold {
    fn drop(&mut self) {
        self.0.store(false, Release);
    }
}

/// A step of the kernel that a test makes fail
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FailingStep {
    /// The submit, once it holds its frame
    Submit,
    /// The wait for a frame, as a GPU that hangs fails it
    Wait,
}

impl GpuKernel {
    /// The kernel on `gpu` for the frames of `conversion`. Its tables are
    /// `conversion`'s, in f32. A P010 kernel on the device the decoder
    /// shares also takes the frames that stay in the decoder's images
    pub(super) fn new(
        gpu: KernelGpu<'_>,
        conversion: &CodeConversion,
        layout: PlaneLayout,
    ) -> Result<GpuKernel, GpuFailure> {
        catch_wgpu_panic(|| GpuKernel::create(gpu, conversion, layout, false))
    }

    /// `new`, with each frame's pixel units read back too
    #[cfg(test)]
    pub(super) fn with_pixel_units(
        gpu: KernelGpu<'_>,
        conversion: &CodeConversion,
        layout: PlaneLayout,
    ) -> Result<GpuKernel, GpuFailure> {
        catch_wgpu_panic(|| GpuKernel::create(gpu, conversion, layout, true))
    }

    /// `new`. `write_units` makes the kernel write each frame's pixel units,
    /// and the readback hold them
    fn create(
        gpu: KernelGpu<'_>,
        conversion: &CodeConversion,
        layout: PlaneLayout,
        write_units: bool,
    ) -> Result<GpuKernel, GpuFailure> {
        let (width, height) = conversion.size;
        let side = conversion.blocks.side();
        let chunks = width.div_ceil(side);
        if chunks > WORKGROUP_SIZE * MAX_CHUNKS_PER_THREAD {
            return Err(GpuFailure(format!(
                "a frame {width} pixels wide has more blocks than the kernel takes"
            )));
        }

        let KernelDevice {
            device,
            queue,
            error,
            hold,
        } = match gpu {
            KernelGpu::Adapter(adapter) => open_device(adapter)?,
            KernelGpu::Shared(shared) => shared.kernel_device()?,
        };
        let largest_side = device.limits().max_texture_dimension_2d as usize;
        if width > largest_side || height > largest_side {
            return Err(GpuFailure(format!(
                "the GPU takes no texture of {width} by {height}"
            )));
        }

        // the error scopes take the errors of what is created below
        let scopes = [
            (wgpu::ErrorFilter::Validation, "validation"),
            (wgpu::ErrorFilter::OutOfMemory, "out of memory"),
        ];
        for (filter, _) in scopes {
            device.push_error_scope(filter);
        }

        let widest_pillar = width / 4;
        let shape = FrameShape {
            width,
            height,
            chroma_width: conversion.to_rgb.chroma_width(),
            chroma_height: conversion.to_rgb.chroma_height(),
            row_groups: height.div_ceil(side),
            kept_columns: (widest_pillar + 1).min(width),
        };
        let (chroma_across, chroma_down) = conversion.to_rgb.siting().offsets();
        let frame_params = Params {
            width: width as u32,
            height: height as u32,
            chroma_width: shape.chroma_width as u32,
            chroma_height: shape.chroma_height as u32,
            side: side as u32,
            block_columns: conversion.blocks.columns() as u32,
            block_rows: conversion.blocks.rows() as u32,
            chunks: chunks as u32,
            kept_columns: shape.kept_columns as u32,
            widest_pillar: widest_pillar as u32,
            chroma_across: chroma_across as u32,
            chroma_down: chroma_down as u32,
            chroma_scale: conversion.to_rgb.chroma_scale() as f32,
            frame_number: 0,
        };
        let params = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("measurement params"),
            contents: bytemuck::bytes_of(&frame_params),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        });
        let tables = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("measurement tables"),
            contents: bytemuck::cast_slice(&kernel_tables(conversion)),
            usage: wgpu::BufferUsages::STORAGE,
        });
        let outputs = create_outputs(&device, conversion, shape, write_units);
        let planes = create_planes(&device, shape, layout);
        let (pipelines, bind_group_layout) =
            create_pipelines(&device, conversion, layout, write_units);
        let views = planes
            .each_ref()
            .map(|plane| plane.create_view(&wgpu::TextureViewDescriptor::default()));
        let inputs = [
            params.as_entire_binding(),
            wgpu::BindingResource::TextureView(&views[0]),
            wgpu::BindingResource::TextureView(&views[1]),
            wgpu::BindingResource::TextureView(&views[2]),
            tables.as_entire_binding(),
        ];
        let written = outputs
            .in_binding_order()
            .map(|output| output.buffer.as_entire_binding());
        let entries: Vec<wgpu::BindGroupEntry> = (0..)
            .zip(inputs)
            .chain((FIRST_OUTPUT_BINDING..).zip(written))
            .map(|(binding, resource)| wgpu::BindGroupEntry { binding, resource })
            .collect();
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("measurement bindings"),
            layout: &bind_group_layout,
            entries: &entries,
        });

        let slots = (0..FRAMES_IN_FLIGHT)
            .map(|_| Slot {
                readback: device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("measurement readback"),
                    size: outputs.readback_len as u64,
                    usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                }),
                kept: None,
                spare: Vec::new(),
                submitted: None,
            })
            .collect();

        let copier = match gpu {
            KernelGpu::Shared(shared) if layout == PlaneLayout::P010 => {
                // a P010 kernel's third plane is its second
                Some(shared.plane_copier([&planes[0], &planes[1]])?)
            }
            _ => None,
        };

        for (_, filter_name) in scopes.iter().rev() {
            if let Some(e) = pollster::block_on(device.pop_error_scope()) {
                let what = format!("the kernel did not start on the GPU ({filter_name})");
                return Err(GpuFailure::of(&what, e));
            }
        }
        error.check()?;

        Ok(GpuKernel {
            device,
            queue: ManuallyDrop::new(queue),
            hung: false,
            error,
            pipelines,
            params,
            bind_group,
            planes,
            outputs,
            shape,
            slots,
            in_flight: VecDeque::new(),
            submitted_frames: 0,
            layout,
            copier,
            _hold: hold,
            #[cfg(test)]
            failing: None,
        })
    }

    /// Whether a frame can be submitted
    pub(super) fn has_free_slot(&self) -> bool {
        self.in_flight.len() < FRAMES_IN_FLIGHT
    }

    /// Whether a frame is on the GPU
    pub(super) fn holds_frames(&self) -> bool {
        !self.in_flight.is_empty()
    }

    /// Starts the measurement of `frame`. A slot must be free. The kernel
    /// keeps a frame in memory before anything can fail. A frame in its
    /// decoder's image is copied on the GPU, then dropped
    pub(super) fn submit(&mut self, frame: TakenFrame<'_>) -> Result<(), GpuFailure> {
        let slot_index = (0..self.slots.len())
            .find(|slot| !self.in_flight.contains(slot))
            .expect("a slot is free");
        let FrameShape { width, height, .. } = self.shape;
        assert_eq!(
            frame.size_and_layout(),
            ((width, height), self.layout),
            "a frame of the kernel's size and layout"
        );

        let slot = &mut self.slots[slot_index];
        let in_image = match frame {
            TakenFrame::InImage(frame) => Some(frame),
            frame => {
                slot.kept = Some(frame.keep(mem::take(&mut slot.spare)));
                None
            }
        };
        self.in_flight.push_back(slot_index);
        #[cfg(test)]
        if self.fails(FailingStep::Submit) {
            return Err(GpuFailure("a test failed the submit".to_owned()));
        }

        match in_image {
            Some(mut frame) => {
                let copier = (self.copier.as_mut())
                    .expect("a kernel on its decoder's device takes frames in images");
                let copied = copier.copy(&mut frame);
                self.hung = copier.timed_out();
                copied?;
            }
            None => self.upload_frame(slot_index)?,
        }
        self.submitted_frames = self.submitted_frames.wrapping_add(1);
        let frame_number = self.submitted_frames;
        catch_wgpu_panic(|| {
            let number_at = mem::offset_of!(Params, frame_number) as u64;
            self.queue
                .write_buffer(&self.params, number_at, &frame_number.to_le_bytes());

            let readback = &self.slots[slot_index].readback;
            let index = self.queue.submit([self.encode_frame(readback)]);
            let (sender, mapped) = mpsc::channel();
            readback.map_async(wgpu::MapMode::Read, .., move |result| {
                // the receiver is gone once the kernel is dropped
                let _ = sender.send(result);
            });
            self.slots[slot_index].submitted = Some(Submitted {
                index,
                frame_number,
                mapped,
            });

            self.error.check()
        })
    }

    /// Writes the planes of the frame that slot `slot_index` keeps into the
    /// plane textures
    fn upload_frame(&self, slot_index: usize) -> Result<(), GpuFailure> {
        let kept = self.slots[slot_index].kept.as_ref();
        let planes = kept.expect("the slot keeps its frame").planes();

        catch_wgpu_panic(|| {
            let textures = self.planes.iter().zip(planes.planes).zip(planes.strides);
            for ((texture, samples), stride) in textures.take(self.layout.plane_count()) {
                self.queue.write_texture(
                    texture.as_image_copy(),
                    samples,
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(stride as u32),
                        rows_per_image: Some(texture.height()),
                    },
                    texture.size(),
                );
            }

            Ok(())
        })
    }

    /// The commands that measure the frame in the planes and copy its
    /// counts into `readback`
    fn encode_frame(&self, readback: &wgpu::Buffer) -> wgpu::CommandBuffer {
        let mut encoder = self.device.create_command_encoder(&Default::default());
        encoder.clear_buffer(&self.outputs.histogram.buffer, 0, None);
        encoder.clear_buffer(&self.outputs.frame.buffer, 0, None);
        {
            let mut pass = encoder.begin_compute_pass(&Default::default());
            pass.set_bind_group(0, &self.bind_group, &[]);
            pass.set_pipeline(&self.pipelines.measure_rows);
            pass.dispatch_workgroups(self.shape.row_groups as u32, 1, 1);
            pass.set_pipeline(&self.pipelines.find_pillar_and_max_scl);
            pass.dispatch_workgroups(1, 1, 1);
            pass.set_pipeline(&self.pipelines.sum_pillars);
            let pillar_groups = self.shape.kept_columns.div_ceil(PILLAR_WORKGROUP_SIZE);
            pass.dispatch_workgroups(pillar_groups as u32, 2, 1);
        }

        for output in self.outputs.in_binding_order() {
            let Range { start, end } = output.readback;
            if end > start {
                let size = (end - start) as u64;
                encoder.copy_buffer_to_buffer(&output.buffer, 0, readback, start as u64, size);
            }
        }

        if let Some(copier) = &self.copier {
            copier.ready_planes(&mut encoder);
        }

        encoder.finish()
    }

    /// Waits for the oldest frame on the GPU and hands its counts to
    /// `read`. Its slot is then free
    pub(super) fn read_oldest<T>(
        &mut self,
        read: impl FnOnce(&GpuCounts<'_>) -> T,
    ) -> Result<T, GpuFailure> {
        let slot_index = *self.in_flight.front().expect("a frame is on the GPU");
        let submitted = (self.slots[slot_index].submitted.take()).expect("the frame was submitted");
        let waited = catch_wgpu_panic(|| {
            Ok(self.device.poll(wgpu::PollType::Wait {
                submission_index: Some(submitted.index),
                timeout: Some(FRAME_TIMEOUT),
            }))
        });
        #[cfg(test)]
        let waited = if self.fails(FailingStep::Wait) {
            Ok(Err(wgpu::PollError::Timeout))
        } else {
            waited
        };
        self.hung = matches!(waited, Ok(Err(wgpu::PollError::Timeout)));
        // a lost device makes the wait fail or wgpu panic. The loss's own
        // reason says more
        self.error.check()?;
        waited?.map_err(|e| GpuFailure::of("the GPU did not finish a frame", e))?;
        match submitted.mapped.try_recv() {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return Err(GpuFailure::of("the GPU's counts were not read", e)),
            Err(_) => return Err(GpuFailure("the GPU's counts were never read".to_owned())),
        }

        let slot = &self.slots[slot_index];
        let mapped = catch_wgpu_panic(|| Ok(slot.readback.get_mapped_range(..)))?;
        let counts = GpuCounts::new(&mapped, &self.outputs, self.shape);
        counts.check(submitted.frame_number)?;
        // once its counts are taken the frame is no longer kept, so a later
        // failure cannot measure it again
        self.in_flight.pop_front();
        let counted = read(&counts);
        drop(mapped);
        catch_wgpu_panic(|| {
            slot.readback.unmap();
            Ok(())
        })?;
        // a decoded frame goes back to its decoder once it is dropped
        let slot = &mut self.slots[slot_index];
        if let Some(buffer) = slot.kept.take().and_then(KeptFrame::into_spare_buffer) {
            slot.spare = buffer;
        }

        Ok(counted)
    }

    /// Whether a test makes `step` fail now
    #[cfg(test)]
    fn fails(&mut self, step: FailingStep) -> bool {
        self.failing.take_if(|failing| *failing == step).is_some()
    }

    /// Makes `step` fail the next time it runs
    #[cfg(test)]
    pub(super) fn fail_next(&mut self, step: FailingStep) {
        self.failing = Some(step);
    }

    /// Loses the device, as a driver reset would
    #[cfg(test)]
    pub(super) fn lose_device(&self) {
        self.device.destroy();
    }

    /// The frames whose counts were not read back, oldest first. `None`
    /// when one of them was copied from its decoder's image, which is gone
    pub(super) fn into_kept_frames(mut self) -> Option<Vec<KeptFrame>> {
        let in_flight = mem::take(&mut self.in_flight);

        (in_flight.into_iter())
            .map(|slot| self.slots[slot].kept.take())
            .collect()
    }
}

impl Drop for GpuKernel {
    /// wgpu's queue waits for its last submission when it is dropped. It
    /// panics when the submission never ends. The queue of a GPU that hung
    /// is leaked instead
    fn drop(&mut self) {
        // the copier waits for its copies, which a hung GPU never ends
        let copier = self.copier.take();
        if self.hung {
            mem::forget(copier);
            return;
        }

        drop(copier);

        // a panic in the drop leaves the queue dropped or leaked. Both end
        // the kernel
        // SAFETY: `queue` is dropped here alone, once, and not used after
        let _ = panic::catch_unwind(AssertUnwindSafe(|| unsafe {
            ManuallyDrop::drop(&mut self.queue);
        }));
    }
}

/// Opens a device on `adapter` for the kernel alone, with `watch_device`'s
/// handlers
fn open_device(adapter: &wgpu::Adapter) -> Result<KernelDevice, GpuFailure> {
    let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        label: Some("HDR10+ measurement"),
        required_limits: adapter.limits(),
        ..Default::default()
    }))
    .map_err(|e| GpuFailure::of("the GPU's device did not open", e))?;
    let error = watch_device(&device);

    Ok(KernelDevice {
        device,
        queue,
        error,
        hold: None,
    })
}

/// Installs wgpu's handlers on `device`. The `DeviceError` takes the first
/// error that they get: an uncaptured error, or the device's loss. Without
/// a handler, wgpu panics on such an error
pub(super) fn watch_device(device: &wgpu::Device) -> DeviceError {
    let error = DeviceError::default();
    let uncaptured = error.clone();
    device.on_uncaptured_error(Arc::new(move |e| {
        uncaptured.record(GpuFailure::of("the GPU failed", e));
    }));
    let lost = error.clone();
    device.set_device_lost_callback(move |_, message| {
        lost.record(GpuFailure::of("the GPU's device was lost", message));
    });

    error
}

/// The buffers the kernel writes each frame. Their copies lie one after the
/// other in a readback buffer, each from a multiple of 16 bytes.
/// `write_units` makes room for each frame's pixel units
fn create_outputs(
    device: &wgpu::Device,
    conversion: &CodeConversion,
    shape: FrameShape,
    write_units: bool,
) -> Outputs {
    let mut readback_len: usize = 0;
    let mut output = |label: &str, len: usize, cleared_by: wgpu::BufferUsages| {
        let start = readback_len.next_multiple_of(16);
        readback_len = start + len;
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some(label),
            // a binding of 0 bytes is invalid
            size: len.max(4) as u64,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC | cleared_by,
            mapped_at_creation: false,
        });

        Output {
            buffer,
            readback: start..start + len,
        }
    };

    let (cleared, kept) = (wgpu::BufferUsages::COPY_DST, wgpu::BufferUsages::empty());
    let row_len = size_of::<RowCounts>() * shape.height;
    let column_len = size_of::<ColumnCounts>() * 2 * shape.kept_columns;
    let pixel_units_len = if write_units {
        4 * shape.width * shape.height
    } else {
        0
    };
    let histogram = output("measurement histogram", 4 * UNIT_COUNT, cleared);
    let rows = output("measurement rows", row_len, kept);
    let block_sums = output("measurement block sums", 4 * conversion.blocks.len(), kept);
    let frame = output(
        "measurement frame counts",
        size_of::<FrameCounts>(),
        cleared,
    );
    let columns = output("measurement pillar columns", column_len, kept);
    let pixel_units = output("measurement pixel units", pixel_units_len, kept);

    Outputs {
        histogram,
        rows,
        block_sums,
        frame,
        columns,
        pixel_units,
        readback_len,
    }
}

/// The textures of a frame's Y', Cb and Cr planes, of 16-bit samples. A
/// P010 frame's Cb and Cr share one texture of sample pairs. It is returned
/// twice
fn create_planes(
    device: &wgpu::Device,
    shape: FrameShape,
    layout: PlaneLayout,
) -> [wgpu::Texture; 3] {
    use wgpu::TextureFormat::{R16Uint, Rg16Uint};

    let plane = |label: &str, width: usize, height: usize, format: wgpu::TextureFormat| {
        device.create_texture(&wgpu::TextureDescriptor {
            label: Some(label),
            size: wgpu::Extent3d {
                width: width as u32,
                height: height as u32,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        })
    };

    let (chroma_width, chroma_height) = (shape.chroma_width, shape.chroma_height);
    let luma = plane("measured Y' plane", shape.width, shape.height, R16Uint);
    match layout {
        PlaneLayout::Planar => [
            luma,
            plane("measured Cb plane", chroma_width, chroma_height, R16Uint),
            plane("measured Cr plane", chroma_width, chroma_height, R16Uint),
        ],
        PlaneLayout::P010 => {
            let chroma = plane(
                "measured Cb Cr plane",
                chroma_width,
                chroma_height,
                Rg16Uint,
            );
            [luma, chroma.clone(), chroma]
        }
    }
}

/// The kernel's pipelines, and the layout of their bindings. `write_units`
/// makes `measure_rows` write each pixel's unit
fn create_pipelines(
    device: &wgpu::Device,
    conversion: &CodeConversion,
    layout: PlaneLayout,
    write_units: bool,
) -> (Pipelines, wgpu::BindGroupLayout) {
    let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("measurement kernel"),
        source: wgpu::ShaderSource::Wgsl(kernel_source(conversion).into()),
    });
    let buffer = |binding: u32, ty: wgpu::BufferBindingType| wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::Buffer {
            ty,
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    };
    let texture = |binding: u32| wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Uint,
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    };
    let written = wgpu::BufferBindingType::Storage { read_only: false };
    let mut entries = vec![
        buffer(0, wgpu::BufferBindingType::Uniform),
        texture(1),
        texture(2),
        texture(3),
        buffer(4, wgpu::BufferBindingType::Storage { read_only: true }),
    ];
    let outputs = (FIRST_OUTPUT_BINDING..).take(OUTPUT_COUNT);
    entries.extend(outputs.map(|binding| buffer(binding, written)));
    let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("measurement bindings"),
        entries: &entries,
    });

    let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("measurement pipelines"),
        bind_group_layouts: &[&bind_group_layout],
        push_constant_ranges: &[],
    });
    let constants = [
        ("WRITE_UNITS", f64::from(u8::from(write_units))),
        ("SAMPLE_SHIFT", f64::from(layout.sample_shift())),
        (
            "CHROMA_INTERLEAVED",
            f64::from(u8::from(layout == PlaneLayout::P010)),
        ),
    ];
    let pipeline = |entry_point: &str| {
        device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some(entry_point),
            layout: Some(&pipeline_layout),
            module: &module,
            entry_point: Some(entry_point),
            compilation_options: wgpu::PipelineCompilationOptions {
                constants: &constants,
                ..Default::default()
            },
            cache: None,
        })
    };
    let pipelines = Pipelines {
        measure_rows: pipeline("measure_rows"),
        find_pillar_and_max_scl: pipeline("find_pillar_and_max_scl"),
        sum_pillars: pipeline("sum_pillars"),
    };

    (pipelines, bind_group_layout)
}

/// gpu_kernel.wgsl, after a declaration of each constant it takes from
/// Rust. Some are this file's. The rest are the CPU kernel's
fn kernel_source(conversion: &CodeConversion) -> String {
    let first_sampled_columns: u32 = (FIRST_SAMPLED_COLUMNS.iter().enumerate())
        .map(|(row, &column)| (column as u32) << (4 * row))
        .sum();
    let unsigned = [
        ("WORKGROUP_SIZE", WORKGROUP_SIZE as u64),
        ("PILLAR_WORKGROUP_SIZE", PILLAR_WORKGROUP_SIZE as u64),
        ("MAX_CHUNKS_PER_THREAD", MAX_CHUNKS_PER_THREAD as u64),
        ("TEN_BIT_CODES", TEN_BIT_CODES.into()),
        ("EOTF_TABLE", EOTF_TABLE as u64),
        ("INVERSE_TABLE", INVERSE_TABLE as u64),
        ("LMS_MATRIX", LMS_MATRIX as u64),
        ("EOTF_STEPS", EOTF_STEPS as u64),
        ("FIRST_OCTAVE_EXPONENT", F32_EXPONENT_BIAS - OCTAVES),
        ("PIECE_BITS", PIECE_BITS.into()),
        ("FRACTION_BITS", (F32_MANTISSA_BITS - PIECE_BITS).into()),
        ("LARGEST_UNIT", LARGEST_UNIT.into()),
        ("BLACK_UNITS", BLACK_UNITS.into()),
        ("FIRST_SAMPLED_COLUMNS", first_sampled_columns.into()),
    ];
    let floats = [
        ("CHROMA_ZERO", CHROMA_ZERO),
        ("R_CR", R_CR),
        ("G_CB", G_CB),
        ("G_CR", G_CR),
        ("B_CB", B_CB),
        ("EOTF_BLACK", conversion.eotf.black()),
        ("LMS_BLACK", conversion.lms.inverse_eotf().black()),
        ("M1", M1),
        ("M2", M2),
        ("C1", C1),
        ("C2", C2),
        ("C3", C3),
    ];

    let mut source = String::new();
    for (name, value) in unsigned {
        source.push_str(&format!("const {name}: u32 = {value}u;\n"));
    }
    // Debug prints the shortest decimal that parses back to the same f32
    for (name, value) in floats {
        source.push_str(&format!("const {name}: f32 = {:?};\n", value as f32));
    }

    source + include_str!("gpu_kernel.wgsl")
}

/// The f32 tables the kernel reads, from `conversion`'s f64 ones. They hold
/// each luma code's Y', then the EOTF's cubics, then the inverse EOTF's
/// pieces, then the matrix to L, M and S
fn kernel_tables(conversion: &CodeConversion) -> Vec<f32> {
    let luma = conversion.to_rgb.luma_of_code();
    let cubics = conversion.eotf.steps().iter().flatten();
    let pieces = conversion.lms.inverse_eotf().pieces().iter().flatten();
    let matrix = RGB_TO_LMS.iter().flatten();
    let tables: Vec<f32> = (luma.iter().chain(cubics).chain(pieces).chain(matrix))
        .map(|&value| value as f32)
        .collect();
    assert_eq!(tables.len(), TABLES_LEN, "the tables' layout");

    tables
}
