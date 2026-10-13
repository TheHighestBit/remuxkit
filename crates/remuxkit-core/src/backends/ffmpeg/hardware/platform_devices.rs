use std::ffi::OsString;
use std::path::Path;
use std::sync::atomic::AtomicBool;

use super::{
    ListedGpu, Platform, blank_frame_args, context_messages, run_probe, with_repeats_numbered,
};

/// The most Direct3D 11 adapters the survey walks
const MOST_D3D11_ADAPTERS: usize = 16;

/// The folder of Linux's DRM device nodes
const DRI_FOLDER: &str = "/dev/dri";

/// The PCI vendor id of Microsoft's Basic Render Driver, which encodes
/// nothing
const MICROSOFT_VENDOR_ID: u16 = 0x1414;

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
    /// The GPU's place among CUDA's devices, on Linux. A GPU has one only
    /// when ffmpeg's Vulkan lists no GPU
    Cuda(usize),
}

impl PlatformDevice {
    /// The GPU's PCI vendor id, where the device space gives it
    pub(super) fn vendor_id(&self) -> Option<u16> {
        match self {
            PlatformDevice::D3d11(adapter) => Some(adapter.vendor_id),
            PlatformDevice::RenderNode(node) => node.vendor_id,
            PlatformDevice::Cuda(_) => Some(NVIDIA_VENDOR_ID),
        }
    }

    /// The GPU's PCI device id, where the device space gives it
    fn device_id(&self) -> Option<u16> {
        match self {
            PlatformDevice::D3d11(adapter) => Some(adapter.device_id),
            PlatformDevice::RenderNode(node) => node.device_id,
            PlatformDevice::Cuda(_) => None,
        }
    }
}

/// A Direct3D 11 adapter that opened, by its place in DXGI's list
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct D3d11Adapter {
    pub(super) index: usize,
    pub(super) vendor_id: u16,
    device_id: u16,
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
    /// The GPU its VA-API driver names, then the node's file name: `AMD
    /// Radeon RX 6800 (renderD128)`
    name: String,
}

/// The device of each GPU of `gpus`, a Vulkan listing, in the device space
/// of `platform`. Windows walks its Direct3D 11 adapters, and Linux its
/// render nodes. macOS has no device space to walk. ffmpeg runs from the
/// path `ffmpeg`. Once `cancel` is set, a running probe stops and counts as
/// failed
pub(super) fn platform_devices(
    platform: Platform,
    ffmpeg: &Path,
    gpus: &[ListedGpu],
    cancel: &AtomicBool,
) -> Vec<Option<PlatformDevice>> {
    let devices: Vec<PlatformDevice> = match platform {
        Platform::Windows => (d3d11_adapters(ffmpeg, cancel).into_iter())
            .map(PlatformDevice::D3d11)
            .collect(),
        Platform::Linux => (render_nodes(ffmpeg, true, cancel).into_iter())
            .map(PlatformDevice::RenderNode)
            .collect(),
        Platform::MacOs => Vec::new(),
    };

    paired_by_device_id(gpus, &devices)
}

/// The GPUs of `platform`'s own device space, each with its device. The
/// listing is for a machine whose ffmpeg's Vulkan lists no GPU. Windows
/// lists its Direct3D 11 adapters. Linux lists its render nodes whose
/// VA-API device opens, then its CUDA devices. ffmpeg runs from the path
/// `ffmpeg`. Once `cancel` is set, a running probe stops and counts as
/// failed
pub(super) fn platform_gpus(
    platform: Platform,
    ffmpeg: &Path,
    cancel: &AtomicBool,
) -> Vec<(ListedGpu, PlatformDevice)> {
    let named: Vec<(String, PlatformDevice)> = match platform {
        Platform::Windows => (d3d11_adapters(ffmpeg, cancel).into_iter())
            .map(|adapter| (adapter.name.clone(), PlatformDevice::D3d11(adapter)))
            .collect(),
        Platform::Linux => {
            let nodes = (render_nodes(ffmpeg, false, cancel).into_iter())
                .map(|node| (node.name.clone(), PlatformDevice::RenderNode(node)));
            let cuda = (cuda_devices(ffmpeg, cancel).into_iter())
                .map(|(index, name)| (name, PlatformDevice::Cuda(index)));
            nodes.chain(cuda).collect()
        }
        Platform::MacOs => Vec::new(),
    };

    listed_with_devices(named)
}

/// Each device of `named` as a GPU of its own, with its name and in its
/// order. Each GPU comes with its device
fn listed_with_devices(named: Vec<(String, PlatformDevice)>) -> Vec<(ListedGpu, PlatformDevice)> {
    let gpus = (named.iter().enumerate())
        .map(|(index, (name, device))| ListedGpu {
            index,
            name: name.clone(),
            discrete: false,
            device_id: device.device_id(),
        })
        .collect();

    (with_repeats_numbered(gpus).into_iter())
        .zip(named.into_iter().map(|(_, device)| device))
        .collect()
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

/// The Direct3D 11 adapters that DXGI lists and that open. Microsoft's
/// Basic Render Driver is left out. The walk ends at the first index that
/// names no adapter
fn d3d11_adapters(ffmpeg: &Path, cancel: &AtomicBool) -> Vec<D3d11Adapter> {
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
            let hex = |id| u16::from_str_radix(id, 16).ok();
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
/// With `derive_vulkan` the probe also derives a Vulkan device from it. A
/// node from which ffmpeg's Vulkan derives no GPU by its PCI device id is
/// then left out
fn render_nodes(ffmpeg: &Path, derive_vulkan: bool, cancel: &AtomicBool) -> Vec<RenderNode> {
    let Ok(entries) = std::fs::read_dir(DRI_FOLDER) else {
        return Vec::new();
    };
    let mut paths: Vec<String> = (entries.filter_map(Result::ok))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| name.starts_with("renderD"))
        .map(|name| format!("{DRI_FOLDER}/{name}"))
        .collect();
    paths.sort();

    (paths.into_iter())
        .filter_map(|path| {
            let vaapi = format!("vaapi=va:{path}");
            let devices: &[&str] = match derive_vulkan {
                true => &[&vaapi, "vulkan=vk@va"],
                false => &[&vaapi],
            };
            let run = run_probe(ffmpeg, &blank_frame_args(devices, "verbose"), cancel)?;
            let node = render_node_of_log(path, &run.log)?;
            (node.device_id.is_some() || !derive_vulkan).then_some(node)
        })
        .collect()
}

/// The render node at `path`, from the verbose log of a run that opened its
/// VA-API device. The VA-API driver's name gives the vendor. The node's
/// name is made of the GPU its VA-API driver names and the node's file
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
    let node_name = path.rsplit('/').next().unwrap_or(&path);
    let name = format!("{} ({node_name})", gpu_name_of_vaapi_driver(driver));

    Some(RenderNode {
        vendor_id: vendor_of_vaapi_driver(driver),
        device_id,
        name,
        path,
    })
}

/// The PCI vendor id of a VA-API driver's GPU, from the driver's name:
/// `Intel iHD driver for Intel(R) Gen Graphics - 24.1.0 ()`, `Mesa Gallium
/// driver 24.0.5 for AMD Radeon RX 6800 (radeonsi, navi21, …)`. Older Mesa
/// releases name an AMD GPU `Radeon …` alone. `None` for a name of
/// another vendor
fn vendor_of_vaapi_driver(name: &str) -> Option<u16> {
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

/// The CUDA devices, each with its place among them and its name, as
/// NVENC lists them. One probe lists them with `-gpu list`
fn cuda_devices(ffmpeg: &Path, cancel: &AtomicBool) -> Vec<(usize, String)> {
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
fn cuda_devices_of_log(log: &str) -> Vec<(usize, String)> {
    context_messages(log, "hevc_nvenc")
        .filter_map(|message| {
            let (index, rest) = message.strip_prefix("[ GPU #")?.split_once(" - < ")?;
            let (name, _) = rest.split_once(" > ")?;
            Some((index.parse().ok()?, name.to_owned()))
        })
        .collect()
}

/// The device of each GPU of `gpus`, by PCI device id. GPUs that share a
/// device id take that id's devices in listing order. A GPU without a
/// device id has no device
fn paired_by_device_id(
    gpus: &[ListedGpu],
    devices: &[PlatformDevice],
) -> Vec<Option<PlatformDevice>> {
    (gpus.iter().enumerate())
        .map(|(at, gpu)| {
            let device_id = gpu.device_id?;
            let same_id = |other: &&ListedGpu| other.device_id == Some(device_id);
            let earlier = gpus[..at].iter().filter(same_id).count();
            (devices.iter())
                .filter(|device| device.device_id() == Some(device_id))
                .nth(earlier)
                .cloned()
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
            vendor_id,
            device_id,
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
            name: "Intel(R) Gen Graphics (renderD128)".to_owned(),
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
        // past the last adapter
        let past = "[D3D11VA @ 0000029be9820980] [verbose] Selecting d3d11va adapter 3";
        assert_eq!(d3d11_adapter_of_log(3, past), None);
    }

    #[test]
    fn a_render_node_is_named_by_its_drivers_vendor_and_the_device_it_requests() {
        let path = "/dev/dri/renderD128";
        let node = render_node_of_log(path.to_owned(), ARC_NODE).unwrap();
        assert_eq!(node, intel_node(path, 0x56a0));
        // without a PCI id, the node maps to no GPU of a Vulkan listing
        let node = render_node_of_log(path.to_owned(), AMD_NODE_WITHOUT_PCI_ID).unwrap();
        assert_eq!(node.vendor_id, Some(AMD_VENDOR_ID));
        assert_eq!(node.device_id, None);
        assert_eq!(node.name, "AMD Radeon RX 6800 (renderD128)");
        let no_driver = render_node_of_log(path.to_owned(), "[info] no VA-API here");
        assert_eq!(no_driver, None);

        let older_mesa =
            "Mesa Gallium driver 20.0.8 for Radeon RX 580 Series (POLARIS10, DRM 3.35.0)";
        assert_eq!(vendor_of_vaapi_driver(older_mesa), Some(AMD_VENDOR_ID));
        assert_eq!(
            vendor_of_vaapi_driver("VA-API NVDEC driver [direct backend]"),
            Some(NVIDIA_VENDOR_ID)
        );
        let vdpau = "Splitted-Desktop Systems VDPAU backend";
        assert_eq!(vendor_of_vaapi_driver(vdpau), None);
        assert_eq!(gpu_name_of_vaapi_driver(vdpau), vdpau);
    }

    #[test]
    fn nvenc_lists_the_cuda_devices_by_their_place() {
        assert_eq!(
            cuda_devices_of_log(CUDA_LISTING),
            [(0, "NVIDIA GeForce RTX 3090".to_owned())]
        );
    }

    #[test]
    fn each_device_of_the_platform_is_a_gpu_of_its_own_and_twins_are_numbered() {
        let twin = |index| PlatformDevice::D3d11(adapter(index, NVIDIA_VENDOR_ID, 0x2204));
        let named = vec![
            ("GPU X".to_owned(), twin(0)),
            ("GPU X".to_owned(), twin(1)),
            ("iGPU".to_owned(), PlatformDevice::Cuda(0)),
        ];
        let listed = listed_with_devices(named.clone());
        let gpus: Vec<(usize, &str, Option<u16>)> = (listed.iter())
            .map(|(gpu, _)| (gpu.index, gpu.name.as_str(), gpu.device_id))
            .collect();
        let expected_gpus = [
            (0, "GPU X", Some(0x2204)),
            (1, "GPU X #2", Some(0x2204)),
            (2, "iGPU", None),
        ];
        assert_eq!(gpus, expected_gpus);
        let devices: Vec<PlatformDevice> = listed.into_iter().map(|(_, device)| device).collect();
        let expected_devices: Vec<PlatformDevice> =
            named.into_iter().map(|(_, device)| device).collect();
        assert_eq!(devices, expected_devices);
    }

    #[test]
    fn gpus_pair_with_their_devices_by_device_id_and_twins_by_order() {
        let gpus = [
            gpu(0, "GPU X", true, 0x1111),
            gpu(1, "iGPU", false, 0x2222),
            gpu(2, "GPU X #2", true, 0x1111),
        ];
        let adapters = [
            adapter(0, AMD_VENDOR_ID, 0x2222),
            adapter(1, NVIDIA_VENDOR_ID, 0x1111),
            adapter(2, NVIDIA_VENDOR_ID, 0x1111),
        ]
        .map(PlatformDevice::D3d11);
        let indices: Vec<Option<usize>> = (paired_by_device_id(&gpus, &adapters).into_iter())
            .map(|device| match device {
                Some(PlatformDevice::D3d11(adapter)) => Some(adapter.index),
                _ => None,
            })
            .collect();
        assert_eq!(indices, [Some(1), Some(0), Some(2)]);
        assert_eq!(paired_by_device_id(&gpus, &[]), [None, None, None]);

        // the first render node of the twins' id pairs with the first twin
        let node = PlatformDevice::RenderNode(intel_node("/dev/dri/renderD128", 0x1111));
        let paired = paired_by_device_id(&gpus, std::slice::from_ref(&node));
        assert_eq!(paired, [Some(node), None, None]);
    }
}
