use std::cmp::Reverse;
use std::ffi::OsString;
use std::sync::atomic::AtomicBool;

use super::{ListedGpu, Platform, blank_frame_args, context_messages, run_probe};
use crate::tools::ToolProgram;

/// The most Direct3D 11 adapters the survey walks
const MOST_D3D11_ADAPTERS: usize = 16;

/// The folder of Linux's DRM device nodes
const DRI_FOLDER: &str = "/dev/dri";

/// The PCI vendor id of Microsoft's Basic Render Driver, which encodes
/// nothing
const MICROSOFT_VENDOR_ID: u32 = 0x1414;

pub(super) const NVIDIA_VENDOR_ID: u16 = 0x10de;

pub(super) const AMD_VENDOR_ID: u16 = 0x1002;

pub(super) const INTEL_VENDOR_ID: u16 = 0x8086;

/// A GPU's device in the platform's own device space
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum PlatformDevice {
    /// The GPU's Direct3D 11 adapter, on Windows
    D3d11(D3d11Adapter),
    /// The GPU's render node, on Linux
    RenderNode(RenderNode),
    /// The GPU's CUDA device, on Linux
    Cuda(CudaDevice),
}

impl PlatformDevice {
    /// The GPU's PCI vendor id, where the device space gives it. A
    /// Direct3D 11 id wider than 16 bits counts as none
    pub(super) fn vendor_id(&self) -> Option<u16> {
        match self {
            PlatformDevice::D3d11(adapter) => u16::try_from(adapter.vendor_id).ok(),
            PlatformDevice::RenderNode(node) => node.vendor_id,
            PlatformDevice::Cuda(_) => Some(NVIDIA_VENDOR_ID),
        }
    }

    /// The GPU's PCI device id, where the device space gives it. A
    /// Direct3D 11 id wider than 16 bits counts as none
    pub(super) fn device_id(&self) -> Option<u16> {
        match self {
            PlatformDevice::D3d11(adapter) => u16::try_from(adapter.device_id).ok(),
            PlatformDevice::RenderNode(node) => node.device_id,
            PlatformDevice::Cuda(_) => None,
        }
    }

    /// The GPU's name, as the device space gives it
    fn gpu_name(&self) -> &str {
        match self {
            PlatformDevice::D3d11(adapter) => &adapter.name,
            PlatformDevice::RenderNode(node) => &node.gpu_name,
            PlatformDevice::Cuda(cuda) => &cuda.name,
        }
    }

    /// How a listing names the device's GPU when it is a GPU of its own. A
    /// render node's listed name ends in the node's file name: `AMD Radeon
    /// RX 6800 (renderD128)`
    pub(super) fn listed_name(&self) -> String {
        match self {
            PlatformDevice::RenderNode(node) => {
                let file = node.path.rsplit('/').next().unwrap_or(&node.path);
                format!("{} ({file})", node.gpu_name)
            }
            PlatformDevice::D3d11(_) | PlatformDevice::Cuda(_) => self.gpu_name().to_owned(),
        }
    }
}

/// A Direct3D 11 adapter that opened, by its place in DXGI's list
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct D3d11Adapter {
    pub(super) index: usize,
    /// The PCI vendor id. Qualcomm's is wider than 16 bits
    pub(super) vendor_id: u32,
    device_id: u32,
    /// The name DXGI gives the adapter
    name: String,
}

/// A render node whose VA-API device opened
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RenderNode {
    /// The node's path: `/dev/dri/renderD128`
    pub(super) path: String,
    /// The PCI vendor id, from the name of the node's VA-API driver
    pub(super) vendor_id: Option<u16>,
    /// The PCI device id by which ffmpeg's Vulkan derived a GPU from the
    /// node. `None` when the run derived no Vulkan device. It is also
    /// `None` when the driver gives no PCI device id
    device_id: Option<u16>,
    /// The GPU its VA-API driver names: `AMD Radeon RX 6800`
    gpu_name: String,
}

/// A GPU that NVENC lists among CUDA's devices
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CudaDevice {
    /// The device's place among CUDA's devices
    pub(super) index: usize,
    name: String,
}

/// The devices of `platform`'s own device space. Windows lists its Direct3D
/// 11 adapters. Linux lists its render nodes whose VA-API device opens,
/// then its CUDA devices. An NVIDIA GPU's render node is left out. macOS
/// has no device space to walk. With `derive_vulkan` each render node's
/// probe also derives a Vulkan device. The derived device's PCI id pairs
/// the node with a GPU of ffmpeg's Vulkan listing. Once `cancel` is set, a
/// running probe stops and counts as failed
pub(super) fn platform_devices(
    platform: Platform,
    ffmpeg: &ToolProgram,
    derive_vulkan: bool,
    cancel: &AtomicBool,
) -> Vec<PlatformDevice> {
    match platform {
        Platform::Windows => (d3d11_adapters(ffmpeg, cancel).into_iter())
            .map(PlatformDevice::D3d11)
            .collect(),
        Platform::Linux => {
            let nodes = (render_nodes(ffmpeg, derive_vulkan, cancel).into_iter())
                // VA-API on NVIDIA decodes only. Its node would list the GPU
                // a second time, beside its CUDA device
                .filter(|node| node.vendor_id != Some(NVIDIA_VENDOR_ID))
                .map(PlatformDevice::RenderNode);
            let cuda = (cuda_devices(ffmpeg, cancel).into_iter()).map(PlatformDevice::Cuda);
            nodes.chain(cuda).collect()
        }
        Platform::MacOs => Vec::new(),
    }
}

/// The device of each GPU of `gpus`, then the devices no GPU takes. Each
/// GPU takes a free device for which `is_device_of` holds. Among several,
/// it takes the one with the longest GPU name, then the first. GPUs that
/// share a device id or a name take their devices in listing order
pub(super) fn paired_devices(
    gpus: &[ListedGpu],
    devices: Vec<PlatformDevice>,
) -> (Vec<Option<PlatformDevice>>, Vec<PlatformDevice>) {
    let mut free: Vec<Option<PlatformDevice>> = devices.into_iter().map(Some).collect();
    let paired = (gpus.iter())
        .map(|gpu| {
            // the longest name wins, so `RTX 3090` leaves `RTX 3090 Ti` to
            // its own GPU
            let (at, _) = (free.iter().enumerate())
                .filter_map(|(at, device)| Some((at, device.as_ref()?)))
                .filter(|(_, device)| is_device_of(device, gpu))
                .min_by_key(|(at, device)| (Reverse(device.gpu_name().len()), *at))?;
            free[at].take()
        })
        .collect();

    (paired, free.into_iter().flatten().collect())
}

/// Whether `device` is the device of `gpu`. When both give a PCI device id,
/// the ids are equal. When either gives none, the GPU's name holds the
/// device's GPU name, ignoring case. The vendors then agree where both are
/// known
fn is_device_of(device: &PlatformDevice, gpu: &ListedGpu) -> bool {
    if let (Some(device_id), Some(gpu_id)) = (device.device_id(), gpu.device_id) {
        return device_id == gpu_id;
    }

    let vendors_agree = match (device.vendor_id(), vendor_of_name(&gpu.name)) {
        (Some(device_vendor), Some(gpu_vendor)) => device_vendor == gpu_vendor,
        _ => true,
    };
    let gpu_name = gpu.name.to_lowercase();

    vendors_agree && gpu_name.contains(&device.gpu_name().to_lowercase())
}

/// Why an encoder that opens a device of `platform`'s own device space has
/// no trial on a GPU without one
pub(super) fn missing_device(platform: Platform) -> &'static str {
    match platform {
        Platform::Windows => "Direct3D 11 lists no adapter of it",
        Platform::Linux => "no render node of it opens VA-API",
        Platform::MacOs => unreachable!("macOS runs no encoder of a platform device"),
    }
}

/// Why the linked tools run no VA-API here: the library of libva they do
/// not find. Their VA-API calls then fail. The two libraries are loaded
/// once per run. Elsewhere it is `None`
#[cfg(target_os = "linux")]
pub(super) fn missing_libva_reason() -> Option<&'static str> {
    use std::sync::OnceLock;

    // the libraries the VA-API stubs of the linked tools load on their
    // first call
    const LIBVA_LIBRARIES: [&str; 2] = ["libva.so.2", "libva-drm.so.2"];
    static REASON: OnceLock<Option<String>> = OnceLock::new();

    let reason = REASON.get_or_init(|| {
        let missing = LIBVA_LIBRARIES.into_iter().find(|name| {
            // SAFETY: loading libva runs the initialisers that every VA-API
            // program runs. No function of the library is called. It is
            // closed at once
            unsafe { libloading::Library::new(name) }.is_err()
        });
        missing.map(|library| format!("{library} is not installed"))
    });

    reason.as_deref()
}

#[cfg(not(target_os = "linux"))]
pub(super) fn missing_libva_reason() -> Option<&'static str> {
    None
}

/// The Direct3D 11 adapters that DXGI lists and that open. Microsoft's
/// Basic Render Driver is left out. The walk ends at the first index that
/// names no adapter
fn d3d11_adapters(ffmpeg: &ToolProgram, cancel: &AtomicBool) -> Vec<D3d11Adapter> {
    let mut adapters = Vec::new();
    for index in 0..MOST_D3D11_ADAPTERS {
        let device = format!("d3d11va=dx:{index}");
        let args = blank_frame_args(&[&device], "level+info");
        let Some(run) = run_probe(ffmpeg, &args, cancel) else {
            break;
        };
        // past the last adapter, ffmpeg opens the default one and names none
        let Some(adapter) = d3d11_adapter_of_log(index, &run.log) else {
            break;
        };

        if run.succeeded && adapter.vendor_id != MICROSOFT_VENDOR_ID {
            adapters.push(adapter);
        }
    }

    adapters
}

/// The adapter at `index` that a Direct3D 11 log opened, from its line
/// `Using device 10de:2204 (NVIDIA GeForce RTX 3090).`
fn d3d11_adapter_of_log(index: usize, log: &str) -> Option<D3d11Adapter> {
    log.lines()
        .filter(|line| line.starts_with("[D3D11VA @ "))
        .find_map(|line| {
            let (_, ids) = line.split_once("Using device ")?;
            let (vendor_id, rest) = ids.split_once(':')?;
            let (device_id, name) = rest.split_once(' ')?;
            let hex = |id| u32::from_str_radix(id, 16).ok();
            let name = name
                .trim_end_matches('.')
                .strip_prefix('(')?
                .strip_suffix(')')?;
            Some(D3d11Adapter {
                index,
                vendor_id: hex(vendor_id)?,
                device_id: hex(device_id)?,
                name: name.to_owned(),
            })
        })
}

/// The render nodes of `/dev/dri` whose VA-API device opens. They come in
/// the order of their names. One probe per node opens its VA-API device.
/// With `derive_vulkan` the probe also derives a Vulkan device from it.
/// Without libva there are none, and no probe runs
fn render_nodes(ffmpeg: &ToolProgram, derive_vulkan: bool, cancel: &AtomicBool) -> Vec<RenderNode> {
    if missing_libva_reason().is_some() {
        return Vec::new();
    }

    (render_node_paths().into_iter())
        .filter_map(|path| {
            let vaapi = format!("vaapi=va:{path}");
            let devices: &[&str] = match derive_vulkan {
                true => &[&vaapi, "vulkan=vk@va"],
                false => &[&vaapi],
            };
            let run = run_probe(ffmpeg, &blank_frame_args(devices, "verbose"), cancel)?;
            render_node_of_log(path, &run.log)
        })
        .collect()
}

/// The paths of the render nodes of `/dev/dri`, in the order of their names
pub(super) fn render_node_paths() -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(DRI_FOLDER) else {
        return Vec::new();
    };
    let mut paths: Vec<String> = (entries.filter_map(Result::ok))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| name.starts_with("renderD"))
        .map(|name| format!("{DRI_FOLDER}/{name}"))
        .collect();
    paths.sort();

    paths
}

/// The render node at `path`, from the verbose log of a run that opened its
/// VA-API device. The VA-API driver's name gives the vendor and the GPU's
/// name. The device id is the one by which ffmpeg's Vulkan derived a GPU,
/// when the run derived one. A driver without a PCI device id leaves out
/// the `Requested device` line. ffmpeg's Vulkan then picks a GPU by its
/// vendor or its index. `None` when the log names no VA-API driver
fn render_node_of_log(path: String, log: &str) -> Option<RenderNode> {
    let driver = context_messages(log, "VAAPI")
        .find_map(|message| message.strip_prefix("VAAPI driver: "))?
        .trim_end_matches('.');
    let device_id = context_messages(log, "Vulkan").find_map(|message| {
        let id = message.strip_prefix("Requested device: 0x")?;
        u16::from_str_radix(id, 16).ok()
    });

    Some(RenderNode {
        vendor_id: vendor_of_name(driver),
        device_id,
        gpu_name: gpu_name_of_vaapi_driver(driver).to_owned(),
        path,
    })
}

/// The PCI vendor id of `gpu`. It is the one `device` gives, else the
/// vendor in the GPU's name
pub(super) fn gpu_vendor_id(gpu: &ListedGpu, device: Option<&PlatformDevice>) -> Option<u16> {
    (device.and_then(PlatformDevice::vendor_id)).or_else(|| vendor_of_name(&gpu.name))
}

/// The PCI vendor id of the GPU in a GPU's name or in a VA-API driver's
/// name. Examples are `NVIDIA GeForce RTX 3090`, `Intel iHD driver for
/// Intel(R) Gen Graphics - 24.1.0 ()` and `Mesa Gallium driver 24.0.5 for
/// AMD Radeon RX 6800 (radeonsi, navi21, …)`. Older Mesa releases name an
/// AMD GPU `Radeon …` alone. `None` for a name of another vendor
fn vendor_of_name(name: &str) -> Option<u16> {
    if name.contains("Intel") {
        Some(INTEL_VENDOR_ID)
    } else if name.contains("AMD") || name.contains("Radeon") {
        Some(AMD_VENDOR_ID)
    } else if name.contains("NVIDIA") || name.contains("NVDEC") {
        Some(NVIDIA_VENDOR_ID)
    } else {
        None
    }
}

/// The GPU in a VA-API driver's name, such as `AMD Radeon RX 6800` or
/// `Intel(R) Gen Graphics`. It is the words after the name's last ` for `,
/// up to a version or a parenthesis. It is the whole name when the name
/// has no ` for `
fn gpu_name_of_vaapi_driver(driver: &str) -> &str {
    let Some((_, gpu)) = driver.rsplit_once(" for ") else {
        return driver;
    };
    let gpu = gpu.split(" - ").next().unwrap_or(gpu);
    let gpu = gpu.split(" (").next().unwrap_or(gpu);

    gpu.trim()
}

/// The CUDA devices, as NVENC lists them. One probe lists them with `-gpu
/// list`
fn cuda_devices(ffmpeg: &ToolProgram, cancel: &AtomicBool) -> Vec<CudaDevice> {
    let mut args: Vec<OsString> = ["-v", "info"].map(OsString::from).into();
    let input = ["-f", "lavfi", "-i", "nullsrc=s=16x16", "-frames:v", "1"];
    args.extend(input.map(OsString::from));
    args.extend(["-c:v", "hevc_nvenc", "-gpu", "list"].map(OsString::from));
    args.extend(["-f", "null", "-"].map(OsString::from));
    // the listing ends the run with an error
    let Some(run) = run_probe(ffmpeg, &args, cancel) else {
        return Vec::new();
    };

    cuda_devices_of_log(&run.log)
}

/// The CUDA devices of NVENC's listing: `[ GPU #0 - < NVIDIA GeForce RTX
/// 3090 > has Compute SM 8.6 ]`
fn cuda_devices_of_log(log: &str) -> Vec<CudaDevice> {
    context_messages(log, "hevc_nvenc")
        .filter_map(|message| {
            let (index, rest) = message.strip_prefix("[ GPU #")?.split_once(" - < ")?;
            let (name, _) = rest.split_once(" > ")?;
            Some(CudaDevice {
                index: index.parse().ok()?,
                name: name.to_owned(),
            })
        })
        .collect()
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::tests::gpu;
    use super::*;

    pub(in crate::backends::ffmpeg::hardware) fn adapter(
        index: usize,
        vendor_id: u16,
        device_id: u16,
    ) -> D3d11Adapter {
        D3d11Adapter {
            index,
            vendor_id: vendor_id.into(),
            device_id: device_id.into(),
            name: format!("adapter {index}"),
        }
    }

    /// A render node of an Intel GPU, from which ffmpeg's Vulkan derived the
    /// GPU of device id `device_id`
    pub(in crate::backends::ffmpeg::hardware) fn intel_node(
        path: &str,
        device_id: u16,
    ) -> RenderNode {
        RenderNode {
            device_id: Some(device_id),
            ..intel_node_without_vulkan(path)
        }
    }

    /// A render node of an Intel GPU, opened through VA-API alone
    pub(in crate::backends::ffmpeg::hardware) fn intel_node_without_vulkan(
        path: &str,
    ) -> RenderNode {
        RenderNode {
            path: path.to_owned(),
            vendor_id: Some(INTEL_VENDOR_ID),
            device_id: None,
            gpu_name: "Intel(R) Gen Graphics".to_owned(),
        }
    }

    /// The CUDA device at `index`, named `name`
    pub(in crate::backends::ffmpeg::hardware) fn cuda(index: usize, name: &str) -> CudaDevice {
        CudaDevice {
            index,
            name: name.to_owned(),
        }
    }

    /// The verbose lines of a run that opens an Intel Arc A770's render
    /// node through VA-API and derives a Vulkan device from it. They are
    /// written from ffmpeg 8.1's sources (hwcontext_vaapi.c:468,
    /// hwcontext_vulkan.c:1440, :1475)
    const ARC_NODE: &str = "\
[VAAPI @ 0x55d1c0a3e2c0] VAAPI driver: Intel iHD driver for Intel(R) Gen Graphics - 24.1.0 ().
[VAAPI @ 0x55d1c0a3e2c0] Driver not found in known nonstandard list, using standard behaviour.
[Vulkan @ 0x55d1c0a41a80] GPU listing:
[Vulkan @ 0x55d1c0a41a80]     0: Intel(R) Arc(tm) A770 Graphics (DG2) (discrete) (0x56a0)
[Vulkan @ 0x55d1c0a41a80] Requested device: 0x56a0
[Vulkan @ 0x55d1c0a41a80] Device 0 selected: Intel(R) Arc(tm) A770 Graphics (DG2) (discrete) (0x56a0)
";

    /// The verbose lines of a run on an AMD GPU's render node whose VA-API
    /// driver gives no PCI id. ffmpeg's Vulkan then picks an AMD GPU by its
    /// vendor (hwcontext_vulkan.c:1451)
    const AMD_NODE_WITHOUT_PCI_ID: &str = "\
[VAAPI @ 0x5612a8e1c2c0] VAAPI driver: Mesa Gallium driver 24.0.5 for AMD Radeon RX 6800 (radeonsi, navi21, LLVM 17.0.6, DRM 3.57, 6.8.0-45-generic).
[Vulkan @ 0x5612a8e1fa80] Requested vendor: 0x1002
[Vulkan @ 0x5612a8e1fa80] Device 0 selected: AMD Radeon RX 6800 (RADV NAVI21) (discrete) (0x73bf)
";

    /// ffmpeg 8.1's listing of the CUDA devices here, by `hevc_nvenc -gpu
    /// list` at `info`
    const CUDA_LISTING: &str = "\
  Stream #0:0 -> #0:0 (wrapped_avframe (native) -> hevc (hevc_nvenc))
[hevc_nvenc @ 000002a2ff864ec0] [ GPU #0 - < NVIDIA GeForce RTX 3090 > has Compute SM 8.6 ]
[vost#0:0/hevc_nvenc @ 000002a2ff84a100] [enc:hevc_nvenc @ 000002a2ff844400] Error while opening encoder - maybe incorrect parameters such as bit_rate, rate, width or height.
";

    #[test]
    fn a_direct3d_adapter_is_read_from_its_using_device_line() {
        let log = "\
[D3D11VA @ 0000023c2488fb80] [verbose] Selecting d3d11va adapter 0
[D3D11VA @ 0000023c2488fb80] [info] Using device 10de:2204 (NVIDIA GeForce RTX 3090).
";
        let expected = D3d11Adapter {
            name: "NVIDIA GeForce RTX 3090".to_owned(),
            ..adapter(0, NVIDIA_VENDOR_ID, 0x2204)
        };
        assert_eq!(d3d11_adapter_of_log(0, log), Some(expected));
        let render_driver = "[D3D11VA @ 000002bb03511cc0] [info] Using device 1414:008c (Microsoft Basic Render Driver).";
        let render_driver = d3d11_adapter_of_log(1, render_driver).unwrap();
        assert_eq!(render_driver.vendor_id, MICROSOFT_VENDOR_ID);
        // Qualcomm's vendor id is wider than 16 bits
        let adreno = "[D3D11VA @ 000002bb03511cc0] [info] Using device 4d4f4351:36334330 (Qualcomm(R) Adreno(TM) X1-85 GPU).";
        let adreno = PlatformDevice::D3d11(d3d11_adapter_of_log(2, adreno).unwrap());
        assert_eq!((adreno.vendor_id(), adreno.device_id()), (None, None));
        // past the last adapter
        let past = "[D3D11VA @ 0000029be9820980] [verbose] Selecting d3d11va adapter 3";
        assert_eq!(d3d11_adapter_of_log(3, past), None);
    }

    #[test]
    fn a_render_node_is_named_by_its_drivers_vendor_and_the_device_it_requests() {
        let path = "/dev/dri/renderD128";
        let node = render_node_of_log(path.to_owned(), ARC_NODE).unwrap();
        assert_eq!(node, intel_node(path, 0x56a0));
        // without a PCI id, the node has no device id. It pairs by its GPU's
        // name
        let node = render_node_of_log(path.to_owned(), AMD_NODE_WITHOUT_PCI_ID).unwrap();
        assert_eq!(node.vendor_id, Some(AMD_VENDOR_ID));
        assert_eq!(node.device_id, None);
        let node = PlatformDevice::RenderNode(node);
        assert_eq!(node.listed_name(), "AMD Radeon RX 6800 (renderD128)");
        let no_driver = render_node_of_log(path.to_owned(), "[info] no VA-API here");
        assert_eq!(no_driver, None);

        let older_mesa =
            "Mesa Gallium driver 20.0.8 for Radeon RX 580 Series (POLARIS10, DRM 3.35.0)";
        assert_eq!(vendor_of_name(older_mesa), Some(AMD_VENDOR_ID));
        assert_eq!(
            vendor_of_name("VA-API NVDEC driver [direct backend]"),
            Some(NVIDIA_VENDOR_ID)
        );
        let vdpau = "Splitted-Desktop Systems VDPAU backend";
        assert_eq!(vendor_of_name(vdpau), None);
        assert_eq!(gpu_name_of_vaapi_driver(vdpau), vdpau);
    }

    #[test]
    fn nvenc_lists_the_cuda_devices_by_their_place() {
        let listed = cuda_devices_of_log(CUDA_LISTING);
        assert_eq!(listed, [cuda(0, "NVIDIA GeForce RTX 3090")]);
    }

    #[test]
    fn gpus_pair_with_their_devices_by_device_id_and_twins_by_order() {
        let gpus = [
            gpu(0, "GPU X", true, 0x1111),
            gpu(1, "iGPU", false, 0x2222),
            gpu(2, "GPU X #2", true, 0x1111),
        ];
        let adapters = vec![
            adapter(0, AMD_VENDOR_ID, 0x2222),
            adapter(1, NVIDIA_VENDOR_ID, 0x1111),
            adapter(2, NVIDIA_VENDOR_ID, 0x1111),
        ];
        let (paired, unpaired) = paired_devices(
            &gpus,
            adapters.into_iter().map(PlatformDevice::D3d11).collect(),
        );
        let indices: Vec<Option<usize>> = (paired.into_iter())
            .map(|device| match device {
                Some(PlatformDevice::D3d11(adapter)) => Some(adapter.index),
                _ => None,
            })
            .collect();
        assert_eq!(indices, [Some(1), Some(0), Some(2)]);
        assert!(unpaired.is_empty());

        // the first render node of the twins' id pairs with the first twin
        let node = PlatformDevice::RenderNode(intel_node("/dev/dri/renderD128", 0x1111));
        let (paired, unpaired) = paired_devices(&gpus, vec![node.clone()]);
        assert_eq!(paired, [Some(node), None, None]);
        assert!(unpaired.is_empty());
    }

    #[test]
    fn a_device_without_an_id_pairs_by_name_and_the_rest_stay_unpaired() {
        let rtx = gpu(0, "NVIDIA GeForce RTX 3090", true, 0x2204);
        let radeon = ListedGpu {
            device_id: None,
            ..gpu(1, "AMD Radeon RX 6800 (RADV NAVI21)", true, 0)
        };
        let amd_node =
            render_node_of_log("/dev/dri/renderD129".to_owned(), AMD_NODE_WITHOUT_PCI_ID);
        let amd_node = PlatformDevice::RenderNode(amd_node.unwrap());
        // an Intel node whose GPU name no listed GPU holds
        let intel_node =
            PlatformDevice::RenderNode(intel_node_without_vulkan("/dev/dri/renderD128"));
        let rtx_cuda = PlatformDevice::Cuda(cuda(0, "NVIDIA GeForce RTX 3090"));
        let devices = vec![intel_node.clone(), amd_node.clone(), rtx_cuda.clone()];
        let (paired, unpaired) = paired_devices(&[rtx, radeon], devices);
        assert_eq!(paired, [Some(rtx_cuda), Some(amd_node)]);
        assert_eq!(unpaired, [intel_node]);

        // a device of another vendor does not pair, whatever its name
        let radeon = ListedGpu {
            device_id: None,
            ..gpu(0, "AMD Radeon RX 6800 (RADV NAVI21)", true, 0)
        };
        let other_vendor = PlatformDevice::Cuda(cuda(0, "RX 6800"));
        let (paired, _) = paired_devices(&[radeon], vec![other_vendor]);
        assert_eq!(paired, [None]);

        // a name another name holds leaves the longer name to its own GPU
        let ti = gpu(0, "NVIDIA GeForce RTX 3090 Ti", true, 0x2203);
        let plain = gpu(1, "NVIDIA GeForce RTX 3090", true, 0x2204);
        let cudas = [
            cuda(0, "NVIDIA GeForce RTX 3090"),
            cuda(1, "NVIDIA GeForce RTX 3090 Ti"),
        ]
        .map(PlatformDevice::Cuda);
        let (paired, unpaired) = paired_devices(&[ti, plain], cudas.to_vec());
        let [plain_cuda, ti_cuda] = cudas;
        assert_eq!(paired, [Some(ti_cuda), Some(plain_cuda)]);
        assert!(unpaired.is_empty());
    }

    /// `REMUXKIT_LIBVA` says whether this machine has libva: `installed` or
    /// `missing`. Without it the test checks nothing
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "needs REMUXKIT_LIBVA"]
    fn libva_is_found_only_where_it_is_installed() {
        let missing = match std::env::var("REMUXKIT_LIBVA").as_deref() {
            Ok("installed") => false,
            Ok("missing") => true,
            Ok(other) => panic!("REMUXKIT_LIBVA is `installed` or `missing`, not `{other}`"),
            Err(_) => return,
        };

        assert_eq!(missing_libva_reason().is_some(), missing);
    }
}
