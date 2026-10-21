use super::cpu_kernel::CpuKernel;
use super::frame_planes::{Chroma, FramePlanes, HeldFrame, PlaneLayout, TakenFrame, p010_sample};
use super::gpu_kernel::{FailingStep, GpuKernel};
use super::max_rgb::{ChromaSiting, sample_code};
use super::pq::EOTF_STEPS;
use super::scene_statistics::{FrameStatistics, FrameSummary, LARGEST_UNIT};
use super::{
    CodeConversion, FinishedLoop, FrameKernel, GpuCounts, KernelGpu, MeasuredPicture,
    MeasuringLoop, PqEotf,
};

const NAME: &str = "video #0";

const SITINGS: [ChromaSiting; 6] = [
    ChromaSiting::Left,
    ChromaSiting::Center,
    ChromaSiting::TopLeft,
    ChromaSiting::Top,
    ChromaSiting::BottomLeft,
    ChromaSiting::Bottom,
];

/// The adapters the kernel's tests run on: every Vulkan or Metal GPU at
/// hand. A machine without one takes its software adapters. Linux has
/// lavapipe, a Vulkan adapter. Windows has WARP, a DX12 adapter. WARP takes
/// seconds to compile the kernel
fn test_adapters() -> Vec<wgpu::Adapter> {
    let backends = wgpu::Backends::VULKAN | wgpu::Backends::METAL | wgpu::Backends::DX12;
    let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
        backends,
        flags: wgpu::InstanceFlags::empty(),
        ..Default::default()
    });
    let (software, hardware): (Vec<wgpu::Adapter>, Vec<wgpu::Adapter>) =
        (instance.enumerate_adapters(backends).into_iter())
            .filter(|adapter| {
                let info = adapter.get_info();
                info.backend != wgpu::Backend::Dx12 || info.device_type == wgpu::DeviceType::Cpu
            })
            .partition(|adapter| adapter.get_info().device_type == wgpu::DeviceType::Cpu);
    let adapters = if hardware.is_empty() {
        software
    } else {
        hardware
    };
    assert!(
        !adapters.is_empty(),
        "the kernel's tests need a GPU or a software adapter, such as lavapipe"
    );

    adapters
}

/// How a message names `adapter`
fn adapter_name(adapter: &wgpu::Adapter) -> String {
    let info = adapter.get_info();
    format!("{} ({:?})", info.name, info.backend)
}

fn conversion(size: (usize, usize), full_range: bool, siting: ChromaSiting) -> CodeConversion {
    CodeConversion::new(size, MeasuredPicture { full_range, siting })
}

/// An endless xorshift sequence from `seed`
fn xorshift(seed: u64) -> impl FnMut() -> u64 {
    let mut state = seed | 1;
    move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    }
}

/// A frame of `conversion`'s size whose luma codes come from `luma` and
/// whose Cb and Cr codes come from `chroma`, by column and row
fn frame_of(
    conversion: &CodeConversion,
    luma: impl Fn(usize, usize) -> u16,
    chroma: impl Fn(usize, usize) -> (u16, u16),
) -> Vec<u8> {
    let (width, height) = conversion.size;
    let (chroma_width, chroma_height) = (width.div_ceil(2), height.div_ceil(2));
    let luma_codes = (0..height).flat_map(|y| (0..width).map(move |x| (x, y)));
    let chroma_places = || (0..chroma_height).flat_map(|y| (0..chroma_width).map(move |x| (x, y)));
    let cb = chroma_places().map(|(x, y)| chroma(x, y).0);
    let cr = chroma_places().map(|(x, y)| chroma(x, y).1);

    (luma_codes.map(|(x, y)| luma(x, y)))
        .chain(cb)
        .chain(cr)
        .flat_map(u16::to_le_bytes)
        .collect()
}

/// A frame of `conversion`'s size whose samples are anywhere in 16 bits:
/// junk in the top six bits, and codes past white that clip
fn random_frame(conversion: &CodeConversion, seed: u64) -> Vec<u8> {
    let (width, height) = conversion.size;
    let samples = width * height + 2 * width.div_ceil(2) * height.div_ceil(2);
    let mut next = xorshift(seed);

    (0..samples)
        .flat_map(|_| (next() as u16).to_le_bytes())
        .collect()
}

/// Each pixel's unit as the CPU kernel counts it, row by row
fn cpu_units(conversion: &CodeConversion, frame: &[u8]) -> Vec<u32> {
    let mut units = Vec::new();
    let CodeConversion {
        to_rgb, eotf, lms, ..
    } = conversion;
    let frame = FramePlanes::packed(frame, conversion.size);
    to_rgb.each_row(&frame, 0..conversion.size.1, eotf, lms, |row| {
        units.extend_from_slice(row.units);
    });

    units
}

/// What a kernel counted in a frame, and the frame's block sums
#[derive(Debug, PartialEq)]
struct Counted {
    summary: FrameSummary,
    block_sums: Vec<u32>,
    /// Each pixel's unit. Empty for the CPU kernel
    units: Vec<u32>,
}

fn count_on_cpu(conversion: &CodeConversion, frame: &[u8]) -> Counted {
    let mut kernel = CpuKernel::new(conversion).unwrap();
    let mut statistics = FrameStatistics::new();
    let mut block_sums = Vec::new();
    let frame = FramePlanes::packed(frame, conversion.size);
    kernel.count_frame(conversion, &frame, &mut statistics, &mut block_sums);

    Counted {
        summary: statistics.summary(&conversion.eotf),
        block_sums,
        units: Vec::new(),
    }
}

/// What `kernel` counts in each of `frames`, with as many frames on the GPU
/// at once as the kernel takes
fn count_on_gpu(
    kernel: &mut GpuKernel,
    conversion: &CodeConversion,
    frames: &[impl AsRef<[u8]>],
) -> Vec<Counted> {
    let size = conversion.size;
    let frames = (frames.iter()).map(|frame| TakenFrame::Packed {
        bytes: frame.as_ref(),
        size,
    });

    count_taken_on_gpu(kernel, conversion, frames)
}

/// `count_on_gpu` of `frames`, which the kernel takes as they are
fn count_taken_on_gpu<'a>(
    kernel: &mut GpuKernel,
    conversion: &CodeConversion,
    frames: impl IntoIterator<Item = TakenFrame<'a>>,
) -> Vec<Counted> {
    let read = |counts: &GpuCounts<'_>| {
        let mut statistics = FrameStatistics::new();
        counts.count_into(&mut statistics);
        Counted {
            summary: statistics.summary(&conversion.eotf),
            block_sums: counts.block_sums().to_vec(),
            units: counts.pixel_units().to_vec(),
        }
    };
    let mut counted = Vec::new();
    for frame in frames {
        if !kernel.has_free_slot() {
            counted.push(kernel.read_oldest(read).unwrap());
        }
        kernel.submit(frame).unwrap();
    }
    while kernel.holds_frames() {
        counted.push(kernel.read_oldest(read).unwrap());
    }

    counted
}

/// Asserts that every unit of `gpu` is within one of `cpu`'s
fn assert_units_within_one(gpu: &[u32], cpu: &[u32], context: &str) {
    assert_eq!(gpu.len(), cpu.len(), "{context}");
    let off = gpu
        .iter()
        .zip(cpu)
        .position(|(&gpu, &cpu)| gpu.abs_diff(cpu) > 1);
    if let Some(pixel) = off {
        panic!(
            "{context}: pixel {pixel} is unit {} on the GPU and {} on the CPU",
            gpu[pixel], cpu[pixel]
        );
    }
}

/// Asserts that the GPU's counts of a frame are the CPU's within the f32
/// bound: a unit for each percentile and MaxSCL, the same bars and block
/// sums, and sums within a millionth
fn assert_counts_agree(gpu: &Counted, cpu: &Counted, context: &str) {
    let (gpu_summary, cpu_summary) = (&gpu.summary, &cpu.summary);
    assert_eq!(
        gpu_summary.pixels, cpu_summary.pixels,
        "{context}: the bars differ"
    );
    assert_eq!(
        gpu_summary.max_lms_samples, cpu_summary.max_lms_samples,
        "{context}: the bars differ"
    );
    assert_eq!(gpu.block_sums, cpu.block_sums, "{context}");
    let pairs = (gpu_summary.percentiles.iter().chain(&gpu_summary.max_scl))
        .zip(cpu_summary.percentiles.iter().chain(&cpu_summary.max_scl));
    for (gpu_value, cpu_value) in pairs {
        assert!(
            gpu_value.abs_diff(*cpu_value) <= 1,
            "{context}: {gpu_summary:?} against {cpu_summary:?}"
        );
    }

    let close = |gpu_value: f64, cpu_value: f64, scale: f64| {
        (gpu_value - cpu_value).abs() <= 1e-6 * scale.max(1.0)
    };
    let pixels = cpu_summary.pixels as f64;
    let samples = cpu_summary.max_lms_samples as f64;
    assert!(
        close(gpu_summary.sum, cpu_summary.sum, pixels)
            && close(gpu_summary.max_lms_sum, cpu_summary.max_lms_sum, samples)
            && close(
                gpu_summary.brightest_block,
                cpu_summary.brightest_block,
                1.0
            ),
        "{context}: {gpu_summary:?} against {cpu_summary:?}"
    );
}

#[test]
fn each_pixel_is_within_a_unit_of_the_cpus_at_every_siting_and_range() {
    for adapter in test_adapters() {
        let name = adapter_name(&adapter);
        for size in [(1, 1), (7, 5), (130, 37)] {
            for siting in SITINGS {
                for full_range in [false, true] {
                    let conversion = conversion(size, full_range, siting);
                    let frames = [11, 23].map(|seed| random_frame(&conversion, seed));
                    let mut kernel = GpuKernel::with_pixel_units(
                        KernelGpu::Adapter(&adapter),
                        &conversion,
                        PlaneLayout::Planar,
                    )
                    .unwrap();
                    let counted = count_on_gpu(&mut kernel, &conversion, &frames);

                    for (frame, gpu) in frames.iter().zip(&counted) {
                        let context = format!("{name} {size:?} {siting:?} full {full_range}");
                        assert_units_within_one(
                            &gpu.units,
                            &cpu_units(&conversion, frame),
                            &context,
                        );
                        assert_counts_agree(gpu, &count_on_cpu(&conversion, frame), &context);
                    }
                }
            }
        }
    }
}

/// The padding after each row of a test's P010 planes, but each plane's
/// last: the Y' plane's, then the Cb Cr plane's. They differ, so a stride
/// taken from the wrong plane shows
const P010_ROW_PADDING: [usize; 2] = [64, 36];

/// A P010 frame that a kernel holds whole
struct P010Frame {
    luma: Vec<u8>,
    /// Cb and Cr in turn
    chroma: Vec<u8>,
    strides: [usize; 2],
    size: (usize, usize),
}

impl HeldFrame for P010Frame {
    fn planes(&self) -> FramePlanes<'_> {
        let [luma_stride, chroma_stride] = self.strides;

        FramePlanes {
            layout: PlaneLayout::P010,
            size: self.size,
            planes: [&self.luma, &self.chroma, &[]],
            strides: [luma_stride, chroma_stride, 0],
        }
    }
}

/// The P010 frame of the codes of `frame`, a planar frame of `size`
fn p010_twin(frame: &[u8], size: (usize, usize)) -> P010Frame {
    let planar = FramePlanes::packed(frame, size);
    let p010 = |sample: [u8; 2]| p010_sample(sample_code(sample));
    // the rows of a plane, each with `padding` bytes after it but the last.
    // Returns the plane and its stride
    let padded = |rows: Vec<Vec<u8>>, padding: usize| {
        let padded_rows = rows
            .iter()
            .map(|row| [&row[..], &[0xee; 64][..padding]].concat());
        let mut plane = padded_rows.collect::<Vec<_>>().concat();
        plane.truncate(plane.len() - padding);
        (plane, rows[0].len() + padding)
    };

    let mut scratch = Vec::new();
    let luma_rows = (0..size.1)
        .map(|row| {
            let samples = planar.luma_row(row, &mut scratch);
            samples.iter().flat_map(|&sample| p010(sample)).collect()
        })
        .collect();
    let chroma_rows = (0..size.1.div_ceil(2))
        .map(|row| {
            let cb = planar.chroma_row(Chroma::Cb, row, &mut scratch).to_vec();
            let cr = planar.chroma_row(Chroma::Cr, row, &mut scratch);
            let pairs = cb.iter().zip(cr);
            pairs
                .flat_map(|(&cb, &cr)| [p010(cb), p010(cr)])
                .flatten()
                .collect()
        })
        .collect();

    let [luma_padding, chroma_padding] = P010_ROW_PADDING;
    let (luma, luma_stride) = padded(luma_rows, luma_padding);
    let (chroma, chroma_stride) = padded(chroma_rows, chroma_padding);
    P010Frame {
        luma,
        chroma,
        strides: [luma_stride, chroma_stride],
        size,
    }
}

#[test]
fn a_p010_frame_counts_as_its_planar_twin() {
    for adapter in test_adapters() {
        let conversion = conversion((130, 37), false, ChromaSiting::Left);
        let frames = [11, 23, 37].map(|seed| random_frame(&conversion, seed));
        let mut planar_kernel = GpuKernel::with_pixel_units(
            KernelGpu::Adapter(&adapter),
            &conversion,
            PlaneLayout::Planar,
        )
        .unwrap();
        let mut p010_kernel = GpuKernel::with_pixel_units(
            KernelGpu::Adapter(&adapter),
            &conversion,
            PlaneLayout::P010,
        )
        .unwrap();

        let planar = count_on_gpu(&mut planar_kernel, &conversion, &frames);
        let p010_frames = frames.iter().map(|frame| {
            let frame: Box<dyn HeldFrame> = Box::new(p010_twin(frame, conversion.size));
            TakenFrame::Held(frame)
        });
        let p010 = count_taken_on_gpu(&mut p010_kernel, &conversion, p010_frames);

        assert_eq!(p010, planar, "{}", adapter_name(&adapter));
    }
}

/// A frame in which row `y` has luma code `y`, and chroma column `k` has
/// the Cb and Cr of `chroma[k]` down the whole frame. With
/// `ChromaSiting::TopLeft`, chroma sits on the even columns. An even
/// column's chroma is then exact. An odd column takes the mean of its two
/// neighbours
fn sweep_frame(conversion: &CodeConversion, chroma: &[(u16, u16)]) -> Vec<u8> {
    frame_of(conversion, |_, y| y as u16, |x, _| chroma[x])
}

/// The Cb and Cr of each sweep frame. One of them runs over the codes
/// `step` apart. The other holds one code. Each code `fixed_step` apart is
/// held once as Cb and once as Cr
fn sweep_chroma(step: usize, fixed_step: usize) -> Vec<Vec<(u16, u16)>> {
    let codes = |step| {
        (0..=1023_u16)
            .step_by(step)
            .chain([1023])
            .collect::<Vec<u16>>()
    };
    let swept = codes(step);
    let mut sweeps = Vec::new();
    for fixed in codes(fixed_step) {
        sweeps.push(swept.iter().map(|&code| (fixed, code)).collect());
        sweeps.push(swept.iter().map(|&code| (code, fixed)).collect());
    }

    sweeps
}

/// A Y', Cb and Cr whose unit the GPU rounds above the CPU's
#[derive(Debug, Clone, Copy)]
struct RoundedUp {
    codes: [u16; 3],
    full_range: bool,
}

/// Measures the frames of `sweep_chroma(step, fixed_step)` on each
/// adapter, in both ranges. Each pixel must be within a unit of the CPU's.
/// Returns, per adapter, the codes of the exact pixels whose unit the GPU
/// rounds above the CPU's
fn sweep_every_luma_code(
    adapters: &[wgpu::Adapter],
    step: usize,
    fixed_step: usize,
) -> Vec<Vec<RoundedUp>> {
    let sweeps = sweep_chroma(step, fixed_step);
    let size = (2 * sweeps[0].len(), 1024);
    let mut rounded_up = vec![Vec::new(); adapters.len()];
    for full_range in [false, true] {
        let conversion = conversion(size, full_range, ChromaSiting::TopLeft);
        let mut kernels: Vec<GpuKernel> = (adapters.iter())
            .map(|adapter| {
                GpuKernel::with_pixel_units(
                    KernelGpu::Adapter(adapter),
                    &conversion,
                    PlaneLayout::Planar,
                )
                .unwrap()
            })
            .collect();
        for chroma in &sweeps {
            let frame = sweep_frame(&conversion, chroma);
            let cpu = cpu_units(&conversion, &frame);
            let kernels = kernels.iter_mut().zip(adapters).zip(&mut rounded_up);
            for ((kernel, adapter), rounded_up) in kernels {
                let counted = count_on_gpu(kernel, &conversion, std::slice::from_ref(&frame));
                let units = &counted[0].units;
                let context = format!("{} full {full_range}", adapter_name(adapter));
                assert_units_within_one(units, &cpu, &context);
                let exact_pixels = (0..units.len()).step_by(2);
                for pixel in exact_pixels.filter(|&pixel| units[pixel] > cpu[pixel]) {
                    let (x, y) = (pixel % size.0, pixel / size.0);
                    let (cb, cr) = chroma[x / 2];
                    rounded_up.push(RoundedUp {
                        codes: [y as u16, cb, cr],
                        full_range,
                    });
                }
            }
        }
    }

    rounded_up
}

/// Asserts that flat frames of about 32 of `rounded_up`, spread over all of
/// them, pass the scene's check on `adapter`. A flat frame's 99.98 % point
/// is its one unit. MaxSCL from another evaluation than the histogram's
/// would fail the check where the GPU rounds up
fn assert_flat_frames_pass_the_scene_check(adapter: &wgpu::Adapter, rounded_up: &[RoundedUp]) {
    // every f32 table rounds some pixels above the f64 one
    assert!(!rounded_up.is_empty(), "{}", adapter_name(adapter));
    let step = (rounded_up.len() / 32).max(1);
    for found in rounded_up.iter().step_by(step) {
        let [y, cb, cr] = found.codes;
        let picture = MeasuredPicture {
            full_range: found.full_range,
            siting: ChromaSiting::TopLeft,
        };
        let gpu = Some(KernelGpu::Adapter(adapter));
        let mut measuring =
            MeasuringLoop::new((8, 8), PlaneLayout::Planar, NAME, picture, gpu).unwrap();
        let frame = frame_of(&measuring.conversion, |_, _| y, |_, _| (cb, cr));
        measuring.add_packed_frame(&frame).unwrap();
        let context = format!("{} {found:?}", adapter_name(adapter));
        let finished = measuring
            .finish()
            .unwrap_or_else(|e| panic!("{context}: {e:?}"));
        assert!(finished.gpu_fallback.is_none(), "{context}");
    }
}

#[test]
fn every_luma_code_against_a_sweep_of_chroma_is_within_a_unit_and_passes_the_scene_check() {
    let adapters = test_adapters();
    let rounded_up = sweep_every_luma_code(&adapters, 8, 128);

    for (adapter, rounded_up) in adapters.iter().zip(rounded_up) {
        assert_flat_frames_pass_the_scene_check(adapter, &rounded_up);
    }
}

/// Every Y' code against every Cb code and every Cr code
#[test]
#[ignore = "slow: about 2 billion pixels in each range"]
fn every_luma_code_against_every_chroma_code_is_within_a_unit() {
    let adapters = test_adapters();
    let rounded_up = sweep_every_luma_code(&adapters, 1, 1);

    for (adapter, rounded_up) in adapters.iter().zip(rounded_up) {
        let name = adapter_name(adapter);
        eprintln!("{name}: the GPU rounds {} pixels up", rounded_up.len());
        assert_flat_frames_pass_the_scene_check(adapter, &rounded_up);
    }
}

/// The size of the edge frames. 2.39:1 in it has bars of a quarter of the
/// height minus a row
const EDGE_FRAME_SIZE: (usize, usize) = (192, 108);

/// Synthetic frames of `EDGE_FRAME_SIZE` that each try an edge of the
/// counting
fn edge_frames(conversion: &CodeConversion) -> Vec<(&'static str, Vec<u8>)> {
    assert_eq!(conversion.size, EDGE_FRAME_SIZE);
    let (width, height) = conversion.size;
    let grey = |luma: u16| frame_of(conversion, |_, _| luma, |_, _| (512, 512));
    let picture = |x: usize, y: usize| 400 + ((7 * x + 13 * y) % 300) as u16;
    let bars = |rows: usize| {
        move |x: usize, y: usize| {
            if y < rows || y >= height - rows {
                64
            } else {
                picture(x, y)
            }
        }
    };
    let mut next = xorshift(0x9e37_79b9);
    let grain: Vec<u16> = (0..width * height)
        .map(|_| 300 + (next() % 3) as u16)
        .collect();
    let neutral = |_: usize, _: usize| (512, 512);

    vec![
        ("black", grey(64)),
        ("flat grey", grey(500)),
        ("white", grey(940)),
        (
            "clipped codes",
            frame_of(
                conversion,
                |x, _| if x % 2 == 0 { 1023 } else { 0 },
                |x, y| ((x * 97 % 1024) as u16, (y * 89 % 1024) as u16),
            ),
        ),
        (
            "grain on grey",
            frame_of(conversion, |x, y| grain[y * width + x], neutral),
        ),
        ("bars", frame_of(conversion, bars(12), neutral)),
        ("2.39 bars", frame_of(conversion, bars(height / 8), neutral)),
        (
            "pillars",
            frame_of(
                conversion,
                |x, y| {
                    if x < 20 || x >= width - 20 {
                        64
                    } else {
                        picture(x, y)
                    }
                },
                neutral,
            ),
        ),
        (
            "bars and pillars",
            frame_of(
                conversion,
                |x, y| {
                    if x < 10 || x >= width - 10 {
                        64
                    } else {
                        bars(8)(x, y)
                    }
                },
                neutral,
            ),
        ),
        (
            "bars taller than a quarter",
            frame_of(conversion, bars(30), neutral),
        ),
        (
            "noisy bars",
            frame_of(
                conversion,
                |x, y| {
                    if y < 6 || y >= height - 6 {
                        64 + ((x + y) % 3) as u16
                    } else {
                        picture(x, y)
                    }
                },
                neutral,
            ),
        ),
        // greys around unit 1's top edge, a row each
        (
            "units 1 and 2",
            frame_of(conversion, |_, y| 100 + (y % 40) as u16, neutral),
        ),
    ]
}

#[test]
fn edge_frames_count_as_on_the_cpu_within_the_f32_bound() {
    for adapter in test_adapters() {
        for (siting, full_range) in [(ChromaSiting::Left, false), (ChromaSiting::TopLeft, true)] {
            let conversion = conversion(EDGE_FRAME_SIZE, full_range, siting);
            let frames = edge_frames(&conversion);
            let mut kernel = GpuKernel::with_pixel_units(
                KernelGpu::Adapter(&adapter),
                &conversion,
                PlaneLayout::Planar,
            )
            .unwrap();
            let only_frames: Vec<&[u8]> = frames.iter().map(|(_, frame)| &frame[..]).collect();
            let counted = count_on_gpu(&mut kernel, &conversion, &only_frames);

            for ((what, frame), gpu) in frames.iter().zip(&counted) {
                let context = format!("{} {what} {siting:?}", adapter_name(&adapter));
                assert_units_within_one(&gpu.units, &cpu_units(&conversion, frame), &context);
                assert_counts_agree(gpu, &count_on_cpu(&conversion, frame), &context);
            }
        }
    }
}

/// A frame of `conversion`'s size with bars of `bar` rows and pillars of
/// `pillar` columns around a picture
fn boxed_frame(conversion: &CodeConversion, bar: usize, pillar: usize) -> Vec<u8> {
    let (width, height) = conversion.size;
    let boxed = |x: usize, y: usize| {
        let inside = (pillar..width - pillar).contains(&x) && (bar..height - bar).contains(&y);
        if inside {
            400 + ((7 * x + 13 * y) % 300) as u16
        } else {
            64
        }
    };

    frame_of(conversion, boxed, |x, y| {
        (480 + (x % 64) as u16, 520 + (y % 64) as u16)
    })
}

#[test]
fn frames_with_blocks_of_several_pixels_count_as_on_the_cpu_within_the_f32_bound() {
    // blocks of 2 and of 4 pixels a side, with rows and columns that fill
    // no block
    let sizes = [(1923, 85), (3843, 203)];
    for adapter in test_adapters() {
        for size in sizes {
            let conversion = conversion(size, false, ChromaSiting::Left);
            let frames = [
                random_frame(&conversion, 7),
                boxed_frame(&conversion, size.1 / 8, 0),
                boxed_frame(&conversion, 0, size.0 / 9),
                boxed_frame(&conversion, 30, 40),
            ];
            let mut kernel = GpuKernel::with_pixel_units(
                KernelGpu::Adapter(&adapter),
                &conversion,
                PlaneLayout::Planar,
            )
            .unwrap();
            let counted = count_on_gpu(&mut kernel, &conversion, &frames);

            for (index, (frame, gpu)) in frames.iter().zip(&counted).enumerate() {
                let context = format!("{} {size:?} frame {index}", adapter_name(&adapter));
                assert_units_within_one(&gpu.units, &cpu_units(&conversion, frame), &context);
                assert_counts_agree(gpu, &count_on_cpu(&conversion, frame), &context);
            }
        }
    }
}

/// Eight frames of `conversion`'s size in two shots: four grey frames, then
/// four of a picture
fn two_shots(conversion: &CodeConversion) -> Vec<Vec<u8>> {
    let grey = frame_of(conversion, |_, _| 509, |_, _| (512, 512));
    let picture = frame_of(
        conversion,
        |x, y| 400 + ((7 * x + 13 * y) % 300) as u16,
        |x, y| (480 + (x % 64) as u16, 520 + (y % 64) as u16),
    );

    [vec![grey; 4], vec![picture; 4]].concat()
}

/// How a test fails the GPU
#[derive(Debug, Clone, Copy)]
enum GpuFault {
    /// The device is lost, as in a driver reset
    Lost,
    /// The next submit fails
    FailedSubmit,
    /// The next wait for a frame times out
    Hang,
}

/// The measurement of `frames` on `gpu`, or on the CPU when it is `None`.
/// `fault` fails the GPU once that many frames are added. With
/// `PlaneLayout::P010`, each frame's P010 twin is handed over whole
fn measure_frames(
    conversion: &CodeConversion,
    frames: &[Vec<u8>],
    layout: PlaneLayout,
    gpu: Option<&wgpu::Adapter>,
    fault: Option<(usize, GpuFault)>,
) -> FinishedLoop {
    let picture = MeasuredPicture {
        full_range: false,
        siting: ChromaSiting::Left,
    };
    let gpu = gpu.map(KernelGpu::Adapter);
    let mut measuring = MeasuringLoop::new(conversion.size, layout, NAME, picture, gpu).unwrap();
    for (index, frame) in frames.iter().enumerate() {
        if let Some((at, fault)) = fault
            && at == index
            && let FrameKernel::Gpu(kernel) = &mut measuring.kernel
        {
            match fault {
                GpuFault::Lost => kernel.lose_device(),
                GpuFault::FailedSubmit => kernel.fail_next(FailingStep::Submit),
                GpuFault::Hang => kernel.fail_next(FailingStep::Wait),
            }
        }
        match layout {
            PlaneLayout::Planar => measuring.add_packed_frame(frame).unwrap(),
            PlaneLayout::P010 => {
                let twin = Box::new(p010_twin(frame, conversion.size));
                measuring.add_frame(TakenFrame::Held(twin)).unwrap();
            }
        }
    }

    measuring.finish().unwrap()
}

/// Asserts that two measurements found the same scenes, their values
/// within a unit
fn assert_scenes_agree(gpu: &FinishedLoop, cpu: &FinishedLoop, context: &str) {
    assert_eq!(gpu.scenes.len(), cpu.scenes.len(), "{context}");
    for (gpu_scene, cpu_scene) in gpu.scenes.iter().zip(&cpu.scenes) {
        assert_eq!(gpu_scene.frames, cpu_scene.frames, "{context}");
        let (gpu_values, cpu_values) = (gpu_scene.values, cpu_scene.values);
        let each_value = |values: &super::Hdr10PlusValues| {
            (values.max_scl.into_iter())
                .chain(values.distribution)
                .chain([values.average_max_rgb])
                .collect::<Vec<u32>>()
        };
        for (gpu_value, cpu_value) in
            std::iter::zip(each_value(&gpu_values), each_value(&cpu_values))
        {
            assert!(
                gpu_value.abs_diff(cpu_value) <= 1,
                "{context}: {gpu_values:?} against {cpu_values:?}"
            );
        }

        let (gpu_level1, cpu_level1) = (gpu_scene.measured().level1, cpu_scene.measured().level1);
        assert!(
            gpu_level1.max_pq.abs_diff(cpu_level1.max_pq) <= 1,
            "{context}"
        );
        assert!(
            gpu_level1.avg_pq.abs_diff(cpu_level1.avg_pq) <= 1,
            "{context}"
        );
    }
}

#[test]
fn a_measurement_on_the_gpu_finds_the_cpus_scenes() {
    let conversion = conversion((64, 48), false, ChromaSiting::Left);
    let frames = two_shots(&conversion);
    let cpu = measure_frames(&conversion, &frames, PlaneLayout::Planar, None, None);
    assert_eq!(cpu.scenes.len(), 2);

    for adapter in test_adapters() {
        let gpu = measure_frames(
            &conversion,
            &frames,
            PlaneLayout::Planar,
            Some(&adapter),
            None,
        );
        assert!(gpu.gpu_fallback.is_none());
        assert_scenes_agree(&gpu, &cpu, &adapter_name(&adapter));
    }
}

#[test]
fn the_cpu_measures_every_frame_left_once_the_gpu_fails() {
    let conversion = conversion((64, 48), false, ChromaSiting::Left);
    let frames = two_shots(&conversion);
    let cpu = measure_frames(&conversion, &frames, PlaneLayout::Planar, None, None);

    for adapter in test_adapters() {
        let name = adapter_name(&adapter);
        for layout in [PlaneLayout::Planar, PlaneLayout::P010] {
            for fault in [GpuFault::Lost, GpuFault::FailedSubmit, GpuFault::Hang] {
                for at in [1, 3, 7] {
                    let gpu = Some(&adapter);
                    let failed =
                        measure_frames(&conversion, &frames, layout, gpu, Some((at, fault)));
                    let context = format!("{name} {layout:?} {fault:?} at {at}");
                    let fallback = failed.gpu_fallback.as_ref().expect(&context);
                    assert!(fallback.first_cpu_frame <= at, "{context}: {fallback:?}");
                    assert_scenes_agree(&failed, &cpu, &context);
                }
            }
        }
    }
}

#[test]
fn a_frame_too_wide_for_the_gpu_is_measured_on_the_cpu() {
    let adapter = &test_adapters()[0];
    let widest = adapter.limits().max_texture_dimension_2d as usize;
    let conversion = conversion((widest + 2, 2), false, ChromaSiting::Left);
    let started = GpuKernel::new(
        KernelGpu::Adapter(adapter),
        &conversion,
        PlaneLayout::Planar,
    );
    assert!(started.is_err(), "{}", adapter_name(adapter));

    let picture = MeasuredPicture {
        full_range: false,
        siting: ChromaSiting::Left,
    };
    let measuring = MeasuringLoop::new(
        conversion.size,
        PlaneLayout::Planar,
        NAME,
        picture,
        Some(KernelGpu::Adapter(adapter)),
    )
    .unwrap();
    assert!(matches!(measuring.kernel, FrameKernel::Cpu(_)));
    assert!(measuring.gpu_fallback.is_some());
}

/// `units_up` of the EOTF of `e`, in f32, as gpu_kernel.wgsl computes it.
/// `fused` adds with fused multiply-adds, as a driver may
fn f32_units(steps: &[f32], black: f32, e: f32, fused: bool) -> u32 {
    if e <= black {
        return 0;
    }

    let x = e * EOTF_STEPS as f32;
    let step = (x as usize).min(EOTF_STEPS - 1);
    let t = x - step as f32;
    let [value, first, second, third] = [0, 1, 2, 3].map(|i| steps[4 * step + i]);
    let linear = if fused {
        third.mul_add(t, second).mul_add(t, first).mul_add(t, value)
    } else {
        value + t * (first + t * (second + t * third))
    };
    let units = (linear * LARGEST_UNIT as f32).max(0.0);
    let whole = units as u32;

    (whole + u32::from((whole as f32) < units)).min(LARGEST_UNIT)
}

/// Every f32 E' in [0, 1], about a billion of them
#[test]
#[ignore = "slow: every f32 E' in [0, 1]"]
fn the_f32_tables_units_rise_with_e() {
    use rayon::prelude::*;

    let eotf = PqEotf::new();
    let steps: Vec<f32> = eotf.steps().iter().flatten().map(|&v| v as f32).collect();
    let black = eotf.black() as f32;
    let last = 1.0_f32.to_bits();
    for fused in [false, true] {
        let chunks = (0..=last).step_by(1 << 20).collect::<Vec<u32>>();
        let falls: Vec<u32> = chunks
            .par_iter()
            .flat_map_iter(|&start| {
                let end = start.saturating_add(1 << 20).min(last);
                let units = |bits: u32| f32_units(&steps, black, f32::from_bits(bits), fused);
                (start..end).filter(move |&bits| units(bits + 1) < units(bits))
            })
            .collect();
        assert!(
            falls.is_empty(),
            "fused {fused}: the units fall after {} E' values",
            falls.len()
        );
    }
}
