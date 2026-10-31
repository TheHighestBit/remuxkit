use std::panic::{self, AssertUnwindSafe};

use super::gpu_kernel::{GpuFailure, KernelGpu};
use super::shared_gpu::SharedGpu;
use crate::backends::ffmpeg::{GpuIdentity, HardwareDecoder, wanted_gpu_name};
use crate::spec::VideoCodec;
use crate::tools::DecodeOn;

/// The backends the GPU kernel runs on. The GUI's binary also links DX12
/// and GL through iced. wgpu's defaults would bring those up too
const BACKENDS: wgpu::Backends = wgpu::Backends::VULKAN.union(wgpu::Backends::METAL);

/// The GPU that the measurement's kernel runs on
pub(crate) struct MeasuringGpu {
    adapter: wgpu::Adapter,
    /// How a job names the GPU: the name its driver gives
    pub(crate) name: String,
    /// The device the kernel shares with the decoder, once it is open
    shared: Option<SharedGpu>,
}

impl MeasuringGpu {
    /// Opens a device on the GPU for a decoder of `codec` and the kernel to
    /// share. The kernel runs on it from then on. Only a Vulkan decode of
    /// `codec` on this GPU can share it
    pub(crate) fn share_with_decoder(&mut self, codec: VideoCodec) -> Result<(), GpuFailure> {
        self.shared = Some(SharedGpu::open(&self.adapter, codec)?);
        Ok(())
    }

    /// The device the kernel shares with the decoder
    pub(crate) fn shared_gpu(&self) -> Option<&SharedGpu> {
        self.shared.as_ref()
    }

    /// Where the kernel runs
    pub(super) fn kernel_gpu(&self) -> KernelGpu<'_> {
        match &self.shared {
            Some(shared) => KernelGpu::Shared(shared),
            None => KernelGpu::Adapter(&self.adapter),
        }
    }
}

/// The GPU a work's measurement runs on, and what hears that the CPU kernel
/// took over from the GPU's
#[derive(Clone, Copy)]
pub(crate) struct GpuMeasuring<'a> {
    pub(crate) gpu: &'a MeasuringGpu,
    /// Called once the work learns that the CPU kernel took over. It may be
    /// called from any of the work's threads, and more than once
    pub(crate) fell_back: &'a (dyn Fn() + Sync),
}

/// How a job names the CPU kernel
const CPU_KERNEL: &str = "CPU";

/// How a job names the CPU once its kernel took over from a GPU kernel that
/// failed
pub(crate) const CPU_AFTER_GPU_FAILED: &str = "CPU (GPU failed)";

/// How a job names the device that measures: `gpu`, or the CPU when `gpu`
/// is `None`
pub(crate) fn measuring_device_name(gpu: Option<&MeasuringGpu>) -> String {
    gpu.map_or(CPU_KERNEL, |gpu| gpu.name.as_str()).to_owned()
}

/// The GPU that measures the frames `hardware` decodes, or the frames of
/// ffmpeg's software decoder when `hardware` is `None`. A software decode
/// measures on the GPU that `decode_on` names, when it names one. `None`
/// leaves the
/// measurement to the CPU kernel, as `measuring_adapter` decides. A panic
/// in wgpu's listing of the GPUs leaves it to the CPU kernel too
pub(crate) fn measuring_gpu(
    hardware: Option<&HardwareDecoder>,
    decode_on: &DecodeOn,
) -> Option<MeasuringGpu> {
    if *decode_on == DecodeOn::Cpu {
        return None;
    }

    // wgpu-hal unwraps the driver's answers while it lists the GPUs
    let listed = panic::catch_unwind(AssertUnwindSafe(|| {
        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
            backends: BACKENDS,
            flags: wgpu::InstanceFlags::empty().with_env(),
            ..Default::default()
        });
        instance.enumerate_adapters(BACKENDS)
    }));
    let mut adapters = listed.ok()?;
    let infos: Vec<wgpu::AdapterInfo> = adapters.iter().map(wgpu::Adapter::get_info).collect();
    let decoding = (hardware.and_then(HardwareDecoder::gpu)).map(|gpu| gpu.identity);
    // a rerun that moved the decode off a GPU the user named still measures
    // on that GPU
    let named = match (hardware, decode_on) {
        (None, DecodeOn::Gpu(name)) => Some(name.as_str()),
        _ => None,
    };
    let picked = measuring_adapter(&infos, decoding, named)?;

    Some(MeasuringGpu {
        adapter: adapters.swap_remove(picked),
        name: infos[picked].name.clone(),
        shared: None,
    })
}

/// The place of the GPU of `gpus` that `name` names, as the decode picker
/// matches a name: the GPU called `name`, ignoring case and a ` (Vulkan)`
/// after it, else the first GPU whose name holds it. The decode picker
/// names a second twin `#2`, and wgpu names both twins alike
fn named_gpu<'a>(
    gpus: impl Iterator<Item = (usize, &'a wgpu::AdapterInfo)> + Clone,
    name: &str,
) -> Option<usize> {
    let wanted = wanted_gpu_name(name);
    let twin = (wanted.rsplit_once(" #")).and_then(|(twins, number)| {
        let number: usize = number.parse().ok()?;
        Some((twins, number.checked_sub(1)?))
    });
    let (twins, twins_before) = twin.unwrap_or((wanted.as_str(), 0));
    let called = |(_, info): &(usize, &wgpu::AdapterInfo)| info.name.to_lowercase() == twins;
    let holding =
        |(_, info): &(usize, &wgpu::AdapterInfo)| info.name.to_lowercase().contains(&wanted);

    let found =
        (gpus.clone().filter(called).nth(twins_before)).or_else(|| gpus.clone().find(holding));
    found.map(|(place, _)| place)
}

/// Whether `info` is a GPU, not a software adapter
fn is_gpu(info: &wgpu::AdapterInfo) -> bool {
    info.device_type != wgpu::DeviceType::Cpu
}

/// The place in `adapters` of the one that measures. A Vulkan decode on
/// the GPU of `decoding` measures on that GPU. With no `decoding`, the GPU
/// called `named` measures, as `named_gpu` finds it. With neither, the
/// first discrete GPU measures, else the first GPU. `None`
/// leaves the measurement to the CPU kernel: no adapter matches, or the
/// match is an integrated GPU that is not Apple's. Software adapters never
/// measure. The CPU kernel is faster than the shader on the CPU
fn measuring_adapter(
    adapters: &[wgpu::AdapterInfo],
    decoding: Option<GpuIdentity>,
    named: Option<&str>,
) -> Option<usize> {
    let gpus = (adapters.iter().enumerate()).filter(|(_, info)| is_gpu(info));
    let picked = match (decoding, named) {
        (Some(identity), _) => {
            let device_id = u32::from(identity.device_id?);
            let mut twins = gpus.filter(|(_, info)| {
                info.backend == wgpu::Backend::Vulkan && info.device == device_id
            });
            twins.nth(identity.twins_before)?.0
        }
        (None, Some(name)) => named_gpu(gpus, name)?,
        (None, None) => {
            let discrete = |(_, info): &(usize, &wgpu::AdapterInfo)| {
                info.device_type == wgpu::DeviceType::DiscreteGpu
            };
            gpus.clone()
                .find(discrete)
                .or_else(|| gpus.clone().next())?
                .0
        }
    };

    // an integrated GPU's kernel was slower than the CPU kernel when the
    // GPU also decoded. Apple's GPU is integrated. Its kernel was 2.5 times
    // as fast as the CPU kernel
    let info = &adapters[picked];
    let integrated = info.device_type == wgpu::DeviceType::IntegratedGpu;
    (!integrated || info.backend == wgpu::Backend::Metal).then_some(picked)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn adapter(name: &str, device: u32, device_type: wgpu::DeviceType) -> wgpu::AdapterInfo {
        wgpu::AdapterInfo {
            name: name.to_owned(),
            vendor: 0,
            device,
            device_type,
            driver: String::new(),
            driver_info: String::new(),
            backend: wgpu::Backend::Vulkan,
        }
    }

    /// A machine with two RTX 3090s around an AMD iGPU, and lavapipe
    fn twin_machine() -> Vec<wgpu::AdapterInfo> {
        vec![
            adapter("llvmpipe", 0, wgpu::DeviceType::Cpu),
            adapter(
                "NVIDIA GeForce RTX 3090",
                0x2204,
                wgpu::DeviceType::DiscreteGpu,
            ),
            adapter(
                "AMD Radeon(TM) Graphics",
                0x164e,
                wgpu::DeviceType::IntegratedGpu,
            ),
            adapter(
                "NVIDIA GeForce RTX 3090",
                0x2204,
                wgpu::DeviceType::DiscreteGpu,
            ),
        ]
    }

    #[test]
    fn a_vulkan_decode_measures_on_the_gpu_its_identity_finds() {
        let adapters = twin_machine();
        let on = |device_id, twins_before| {
            let identity = GpuIdentity {
                device_id,
                twins_before,
            };
            measuring_adapter(&adapters, Some(identity), None)
        };

        assert_eq!(on(Some(0x2204), 0), Some(1));
        assert_eq!(on(Some(0x2204), 1), Some(3));
        assert_eq!(on(Some(0x2204), 2), None, "wgpu hides the third");
        assert_eq!(on(None, 0), None, "a GPU with no device id matches none");
    }

    #[test]
    fn an_integrated_gpu_leaves_the_measurement_to_the_cpu_unless_it_is_apples() {
        let adapters = twin_machine();
        let igpu = GpuIdentity {
            device_id: Some(0x164e),
            twins_before: 0,
        };
        assert_eq!(measuring_adapter(&adapters, Some(igpu), None), None);

        let laptop = [adapter(
            "Intel(R) Graphics",
            0x7d55,
            wgpu::DeviceType::IntegratedGpu,
        )];
        assert_eq!(measuring_adapter(&laptop, None, None), None);

        let mac = [wgpu::AdapterInfo {
            backend: wgpu::Backend::Metal,
            ..adapter("Apple M3", 0, wgpu::DeviceType::IntegratedGpu)
        }];
        assert_eq!(measuring_adapter(&mac, None, None), Some(0));
    }

    #[test]
    fn another_decode_measures_on_the_first_discrete_gpu_never_on_software() {
        assert_eq!(measuring_adapter(&twin_machine(), None, None), Some(1));

        let software = [adapter("llvmpipe", 0, wgpu::DeviceType::Cpu)];
        assert_eq!(measuring_adapter(&software, None, None), None);
        assert_eq!(measuring_adapter(&[], None, None), None);
    }

    #[test]
    fn a_decode_moved_off_a_named_gpu_measures_on_that_gpu() {
        let adapters = twin_machine();
        let named = |name| measuring_adapter(&adapters, None, Some(name));

        assert_eq!(named("NVIDIA GeForce RTX 3090"), Some(1));
        assert_eq!(named("nvidia geforce rtx 3090 #2"), Some(3));
        assert_eq!(named("NVIDIA GeForce RTX 3090 (Vulkan)"), Some(1));
        assert_eq!(named("rtx"), Some(1));
        assert_eq!(named("Radeon"), None, "the iGPU leaves it to the CPU");
        assert_eq!(named("Arc"), None, "no GPU is named so");
    }

    #[test]
    fn a_decode_on_the_cpu_measures_on_the_cpu_with_no_listing() {
        assert!(measuring_gpu(None, &DecodeOn::Cpu).is_none());
    }
}
