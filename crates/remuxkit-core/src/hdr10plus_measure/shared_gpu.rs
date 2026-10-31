use std::ffi::{CStr, c_void};
use std::io::Read;
use std::iter;
use std::mem::ManuallyDrop;
use std::panic::{self, AssertUnwindSafe};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::AcqRel};

use ash::vk::{self, Handle as _, TaggedStructure as _};
use remuxkit_ffmpeg::decode::{DecodeError, DecodedFrame, Decoder, DecoderConfig, Opened};
use remuxkit_ffmpeg::vulkan::{
    ImageRelease, QueueFamily, SharedVulkanDevice, VulkanDevice, VulkanImage,
};
use wgpu::hal::api::Vulkan;
use wgpu::hal::vulkan::CreateDeviceCallbackArgs;

use super::gpu_kernel::{
    DeviceError, FRAME_TIMEOUT, GpuFailure, KernelDevice, KernelHold, watch_device,
};
use crate::spec::VideoCodec;

/// The device extensions that ffmpeg's Vulkan decoders need, besides the
/// extension of their codec
const DECODE_EXTENSIONS: [&CStr; 2] = [
    ash::khr::video_queue::NAME,
    ash::khr::video_decode_queue::NAME,
];

/// VK_KHR_video_maintenance2, which ash 0.38 predates. With it, ffmpeg
/// hands each AV1 frame's decode its sequence header. Without it, the
/// bundle's AV1 decode gave other inter frames than the CPU's on an RTX
/// 3090 (driver 621.01), on ffmpeg's own device too. The decode trial
/// refuses a decoder that decodes so
const VIDEO_MAINTENANCE_2: &CStr = c"VK_KHR_video_maintenance2";

/// What a Vulkan decode of one codec needs of the shared device
struct VulkanDecodeNeeds {
    /// The device extension of the codec's decode
    extension: &'static CStr,
    /// The operation of a queue family that decodes the codec
    operation: vk::VideoCodecOperationFlagsKHR,
}

/// What a Vulkan decode of `codec` needs of the shared device
fn vulkan_decode_needs(codec: VideoCodec) -> VulkanDecodeNeeds {
    match codec {
        VideoCodec::Hevc => VulkanDecodeNeeds {
            extension: ash::khr::video_decode_h265::NAME,
            operation: vk::VideoCodecOperationFlagsKHR::DECODE_H265,
        },
        VideoCodec::Av1 => VulkanDecodeNeeds {
            extension: ash::khr::video_decode_av1::NAME,
            operation: vk::VideoCodecOperationFlagsKHR::DECODE_AV1,
        },
    }
}

/// VkPhysicalDeviceVideoMaintenance2FeaturesKHR, which ash 0.38 predates
#[repr(C)]
#[derive(Copy, Clone)]
struct VideoMaintenance2Features {
    s_type: vk::StructureType,
    p_next: *mut c_void,
    video_maintenance2: vk::Bool32,
}

impl Default for VideoMaintenance2Features {
    fn default() -> VideoMaintenance2Features {
        VideoMaintenance2Features {
            s_type: VideoMaintenance2Features::STRUCTURE_TYPE,
            p_next: std::ptr::null_mut(),
            video_maintenance2: vk::FALSE,
        }
    }
}

impl VideoMaintenance2Features {
    fn video_maintenance2(mut self, video_maintenance2: bool) -> VideoMaintenance2Features {
        self.video_maintenance2 = video_maintenance2.into();
        self
    }
}

// SAFETY: s_type and p_next come first, as in BaseOutStructure. The type is
// VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VIDEO_MAINTENANCE_2_FEATURES_KHR
unsafe impl vk::TaggedStructure for VideoMaintenance2Features {
    const STRUCTURE_TYPE: vk::StructureType = vk::StructureType::from_raw(1_000_586_000);
}

// SAFETY: VkPhysicalDeviceVideoMaintenance2FeaturesKHR extends
// VkDeviceCreateInfo
unsafe impl vk::ExtendsDeviceCreateInfo for VideoMaintenance2Features {}

/// The format of ffmpeg's P010 images. Each of its two planes holds 10-bit
/// codes in the top bits of 16-bit samples
const P010_IMAGE: vk::Format = vk::Format::G10X6_B10X6R10X6_2PLANE_420_UNORM_3PACK16;

/// How many copies can be on the GPU at once. The kernel has two frames on
/// the GPU at most
const COPIES_IN_FLIGHT: usize = 4;

/// How long the copier waits for a copy, in nanoseconds
const COPY_TIMEOUT_NANOS: u64 = FRAME_TIMEOUT.as_nanos() as u64;

/// The priority of each queue that the shared device adds for ffmpeg
static QUEUE_PRIORITY: [f32; 1] = [1.0];

/// A Vulkan device that a decoder and the GPU kernel share. wgpu made it
/// with what ffmpeg's decoder needs, and ffmpeg adopted it. wgpu submits to
/// its one queue of family 0. ffmpeg submits to queues of other families.
/// ffmpeg's context keeps the device alive for its decoders and frames
pub(crate) struct SharedGpu {
    decoder_device: SharedVulkanDevice,
    device: wgpu::Device,
    /// Dropped by `Drop`
    queue: ManuallyDrop<wgpu::Queue>,
    error: DeviceError,
    /// Whether a kernel holds the device
    kernel_holds: Arc<AtomicBool>,
}

impl SharedGpu {
    /// Opens the device on `adapter` for a decode of `codec`. Fails when the
    /// GPU decodes no `codec` on Vulkan, has no queue families apart from
    /// wgpu's for ffmpeg, or the device does not open
    pub(crate) fn open(
        adapter: &wgpu::Adapter,
        codec: VideoCodec,
    ) -> Result<SharedGpu, GpuFailure> {
        // SAFETY: the hal adapter is only read, and dropped before the
        // device is made
        let hal_adapter = unsafe { adapter.as_hal::<Vulkan>() }
            .ok_or_else(|| GpuFailure("the GPU is not on Vulkan".to_owned()))?;
        let capabilities = hal_adapter.physical_device_capabilities();
        if capabilities.properties().api_version < vk::API_VERSION_1_3 {
            return Err(GpuFailure("the GPU's Vulkan is older than 1.3".to_owned()));
        }
        let needs = vulkan_decode_needs(codec);
        let mut extensions = [&DECODE_EXTENSIONS[..], &[needs.extension]].concat();
        if let Some(missing) =
            (extensions.iter()).find(|&&extension| !capabilities.supports_extension(extension))
        {
            let missing = missing.to_string_lossy();
            return Err(GpuFailure(format!("the GPU's Vulkan lacks {missing}")));
        }

        let instance = hal_adapter.shared_instance().raw_instance();
        // SAFETY: the physical device is the adapter's, of `instance`. It has
        // the video queue extension
        let family_capabilities =
            unsafe { queue_family_capabilities(instance, hal_adapter.raw_physical_device()) };
        let families =
            decoder_families(&family_capabilities, needs.operation).ok_or_else(|| {
                GpuFailure("the GPU has no queues apart from wgpu's for decoding".to_owned())
            })?;

        // ffmpeg takes an extension's feature to be on when it is listed. Its
        // own device lists both where the GPU has them
        let maintenance1 = capabilities.supports_extension(ash::khr::video_maintenance1::NAME);
        let maintenance2 = capabilities.supports_extension(VIDEO_MAINTENANCE_2);
        let listed = [
            (maintenance1, ash::khr::video_maintenance1::NAME),
            (maintenance2, VIDEO_MAINTENANCE_2),
        ];
        let present = (listed.into_iter()).filter_map(|(has, name)| has.then_some(name));
        extensions.extend(present);
        let extensions = &extensions;
        let queues: &Vec<vk::DeviceQueueCreateInfo<'static>> = &(families.distinct())
            .map(|family| {
                vk::DeviceQueueCreateInfo::default()
                    .queue_family_index(family)
                    .queue_priorities(&QUEUE_PRIORITY)
            })
            .collect();
        // ffmpeg submits and waits through synchronization2, and never
        // checks that it is on. wgpu does not turn it on
        let synchronization2 =
            &mut vk::PhysicalDeviceSynchronization2Features::default().synchronization2(true);
        let video_maintenance1 =
            &mut vk::PhysicalDeviceVideoMaintenance1FeaturesKHR::default().video_maintenance1(true);
        let video_maintenance2 = &mut VideoMaintenance2Features::default().video_maintenance2(true);

        let features = wgpu::Features::empty();
        // SAFETY: the callback adds extensions the GPU has, queues of its
        // families past wgpu's, and features of Vulkan 1.3. It takes nothing
        // away
        let opened = unsafe {
            hal_adapter.open_with_callback(
                features,
                &wgpu::MemoryHints::Performance,
                Some(Box::new(move |args: CreateDeviceCallbackArgs| {
                    for &extension in extensions {
                        if !args.extensions.contains(&extension) {
                            args.extensions.push(extension);
                        }
                    }
                    args.queue_create_infos.extend(queues.iter().copied());
                    *args.create_info = args.create_info.push_next(synchronization2);
                    if maintenance1 {
                        *args.create_info = args.create_info.push_next(video_maintenance1);
                    }
                    if maintenance2 {
                        *args.create_info = args.create_info.push_next(video_maintenance2);
                    }
                })),
            )
        }
        .map_err(|e| GpuFailure::of("the shared device did not open", e))?;
        drop(hal_adapter);
        let descriptor = wgpu::DeviceDescriptor {
            label: Some("HDR10+ measurement and decode"),
            required_features: features,
            required_limits: adapter.limits(),
            ..Default::default()
        };
        // SAFETY: `opened` is a device of `adapter`, opened with `features`
        let (device, queue) = unsafe { adapter.create_device_from_hal(opened, &descriptor) }
            .map_err(|e| GpuFailure::of("the shared device did not open", e))?;
        let error = watch_device(&device);

        let decoder_device = adopt_device(&device, families)?;
        Ok(SharedGpu {
            decoder_device,
            device,
            queue: ManuallyDrop::new(queue),
            error,
            kernel_holds: Arc::default(),
        })
    }

    /// Opens the decoder of `config` on the device, which `input` gives
    /// the bytes of. Its frames that no filter graph takes stay in their
    /// images
    pub(crate) fn open_decoder(
        &self,
        config: &DecoderConfig,
        input: impl Read + Send + 'static,
    ) -> Result<(Decoder, Opened), DecodeError> {
        Decoder::open_on_shared_device(config, &self.decoder_device, input)
    }

    /// The device for the GPU kernel, with the kernel's hold on it. Fails
    /// while another kernel holds it
    pub(super) fn kernel_device(&self) -> Result<KernelDevice, GpuFailure> {
        if self.kernel_holds.swap(true, AcqRel) {
            return Err(GpuFailure(
                "another kernel holds the device shared with the decoder".to_owned(),
            ));
        }

        Ok(KernelDevice {
            device: self.device.clone(),
            queue: wgpu::Queue::clone(&self.queue),
            error: self.error.clone(),
            hold: Some(KernelHold(Arc::clone(&self.kernel_holds))),
        })
    }

    /// A copier of frames from their decoder's images into `planes`, a P010
    /// kernel's Y' and Cb Cr planes on the device. The planes are readied
    /// for the copies first
    pub(super) fn plane_copier(
        &self,
        planes: [&wgpu::Texture; 2],
    ) -> Result<PlaneCopier, GpuFailure> {
        self.prepare_planes(planes);
        // SAFETY: the hal device and textures are only read
        let hal_device = unsafe { self.device.as_hal::<Vulkan>() }.expect("a Vulkan device");
        let raw_plane = |texture: &wgpu::Texture| {
            // SAFETY: the texture is only read
            let hal_texture = unsafe { texture.as_hal::<Vulkan>() }.expect("a Vulkan texture");
            let size = texture.size();
            let extent = vk::Extent3D {
                width: size.width,
                height: size.height,
                depth: 1,
            };
            // SAFETY: the copier keeps the texture
            (unsafe { hal_texture.raw_handle() }, extent)
        };

        PlaneCopier::new(
            hal_device.raw_device().clone(),
            hal_device.raw_queue(),
            hal_device.queue_family_index(),
            planes.map(Clone::clone),
            planes.map(raw_plane),
        )
    }

    /// Readies `planes` for the copier. wgpu fills a texture with zeros at
    /// its first use unless wgpu wrote it. The copier writes without wgpu,
    /// so each plane is first written through wgpu. The planes are then
    /// left as each copy expects them. The submit puts all of it before the
    /// first copy
    fn prepare_planes(&self, planes: [&wgpu::Texture; 2]) {
        for plane in planes {
            let size = plane.size();
            let sample_len = (plane.format())
                .block_copy_size(None)
                .expect("an uncompressed format");
            let row_len = size.width * sample_len;
            let zeros = vec![0; (row_len * size.height) as usize];
            let layout = wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(row_len),
                rows_per_image: Some(size.height),
            };
            self.queue
                .write_texture(plane.as_image_copy(), &zeros, layout, size);
        }

        let mut encoder = self.device.create_command_encoder(&Default::default());
        encoder.transition_resources(iter::empty(), planes.into_iter().map(awaiting_copy));
        self.queue.submit([encoder.finish()]);
    }
}

impl Drop for SharedGpu {
    /// wgpu's queue waits for its last submission when its last handle is
    /// dropped. It panics when the submission never ends. The panic stays
    /// here, so a child still reports how it ended
    fn drop(&mut self) {
        // SAFETY: `queue` is dropped here alone, once, and not used after
        let _ = panic::catch_unwind(AssertUnwindSafe(|| unsafe {
            ManuallyDrop::drop(&mut self.queue);
        }));
    }
}

/// The state that each copy expects of `plane`
fn awaiting_copy(plane: &wgpu::Texture) -> wgpu::TextureTransition<&wgpu::Texture> {
    wgpu::TextureTransition {
        texture: plane,
        selector: None,
        state: wgpu::TextureUses::COPY_DST,
    }
}

/// The queue families that ffmpeg decodes on, apart from wgpu's family 0
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DecoderFamilies {
    decode: u32,
    compute: u32,
    transfer: u32,
}

impl DecoderFamilies {
    /// Each family once
    fn distinct(self) -> impl Iterator<Item = u32> {
        let DecoderFamilies {
            decode,
            compute,
            transfer,
        } = self;

        [decode, compute]
            .into_iter()
            .chain((transfer != compute).then_some(transfer))
    }
}

/// What a queue family's queues do
#[derive(Debug, Clone, Copy)]
struct FamilyCapabilities {
    flags: vk::QueueFlags,
    video_operations: vk::VideoCodecOperationFlagsKHR,
}

impl FamilyCapabilities {
    /// Whether the family decodes or encodes video
    fn is_video(self) -> bool {
        (self.flags).intersects(vk::QueueFlags::VIDEO_DECODE_KHR | vk::QueueFlags::VIDEO_ENCODE_KHR)
    }
}

/// Each queue family's capabilities, by family index
///
/// # Safety
///
/// `physical_device` must be of `instance` and have the video queue
/// extension
unsafe fn queue_family_capabilities(
    instance: &ash::Instance,
    physical_device: vk::PhysicalDevice,
) -> Vec<FamilyCapabilities> {
    // SAFETY: as the caller vouches
    let count =
        unsafe { instance.get_physical_device_queue_family_properties2_len(physical_device) };
    let mut video = vec![vk::QueueFamilyVideoPropertiesKHR::default(); count];
    let mut properties: Vec<vk::QueueFamilyProperties2> = (video.iter_mut())
        .map(|video| vk::QueueFamilyProperties2::default().push_next(video))
        .collect();
    // SAFETY: as the caller vouches. `properties` holds `count` entries
    unsafe {
        instance.get_physical_device_queue_family_properties2(physical_device, &mut properties);
    }
    let flags: Vec<vk::QueueFlags> = (properties.iter())
        .map(|family| family.queue_family_properties.queue_flags)
        .collect();

    (flags.into_iter())
        .zip(&video)
        .map(|(flags, video)| FamilyCapabilities {
            flags,
            video_operations: video.video_codec_operations,
        })
        .collect()
}

/// The families of `families`, capabilities by index, that ffmpeg decodes
/// on. Decoding takes the first whose video operations hold `operation`.
/// Compute takes the first that computes and draws nothing. Transfer takes
/// the first that copies and neither computes nor draws, else compute's.
/// Video families take neither. None of them is wgpu's family 0. `None`
/// when no family decodes or computes so
fn decoder_families(
    families: &[FamilyCapabilities],
    operation: vk::VideoCodecOperationFlagsKHR,
) -> Option<DecoderFamilies> {
    use vk::QueueFlags as Flags;

    let decode = first_family(families, |family| {
        family.video_operations.contains(operation)
    })?;
    let compute = first_family(families, |family| {
        !family.is_video()
            && family.flags.contains(Flags::COMPUTE)
            && !family.flags.contains(Flags::GRAPHICS)
    })?;
    let transfer = first_family(families, |family| {
        !family.is_video()
            && family.flags.contains(Flags::TRANSFER)
            && !family.flags.intersects(Flags::COMPUTE | Flags::GRAPHICS)
    })
    .unwrap_or(compute);

    Some(DecoderFamilies {
        decode,
        compute,
        transfer,
    })
}

/// The index of the first of `families` past wgpu's family 0 that `takes`
/// holds for
fn first_family(
    families: &[FamilyCapabilities],
    takes: impl Fn(FamilyCapabilities) -> bool,
) -> Option<u32> {
    (1u32..)
        .zip(families.iter().skip(1))
        .find(|&(_, &family)| takes(family))
        .map(|(index, _)| index)
}

/// ffmpeg's adoption of `device`, which wgpu made with `families`
fn adopt_device(
    device: &wgpu::Device,
    families: DecoderFamilies,
) -> Result<SharedVulkanDevice, GpuFailure> {
    use vk::QueueFlags as Flags;

    let DecoderFamilies {
        decode,
        compute,
        transfer,
    } = families;
    let family = |index, flags: Flags| QueueFamily {
        index,
        queues: 1,
        flags: flags.as_raw(),
    };
    let mut queue_families = vec![family(decode, Flags::VIDEO_DECODE_KHR)];
    if transfer == compute {
        queue_families.push(family(compute, Flags::COMPUTE | Flags::TRANSFER));
    } else {
        queue_families.push(family(compute, Flags::COMPUTE));
        queue_families.push(family(transfer, Flags::TRANSFER));
    }
    // ffmpeg shares its images with each family it lists. wgpu's family is
    // listed with no queue for ffmpeg
    queue_families.push(QueueFamily {
        index: 0,
        queues: 0,
        flags: 0,
    });

    // SAFETY: the hal device is only read
    let hal_device = unsafe { device.as_hal::<Vulkan>() }.expect("a Vulkan device");
    let instance = hal_device.shared_instance();
    let raw = |handle: u64| handle as usize as *mut c_void;
    let described = VulkanDevice {
        get_instance_proc_addr: instance.entry().static_fn().get_instance_proc_addr
            as *const c_void,
        instance: raw(instance.raw_instance().handle().as_raw()),
        physical_device: raw(hal_device.raw_physical_device().as_raw()),
        device: raw(hal_device.raw_device().handle().as_raw()),
        instance_extensions: instance.extensions(),
        device_extensions: hal_device.enabled_device_extensions(),
        queue_families: &queue_families,
    };

    // SAFETY: wgpu made the device with its extensions, with
    // synchronization2 on, and with a queue of each of ffmpeg's families.
    // Vulkan 1.3 has timeline semaphores, which wgpu turns on. wgpu submits
    // to family 0 alone. A handle of the device keeps it alive
    unsafe { SharedVulkanDevice::adopt(&described, Box::new(device.clone())) }
        .map_err(|e| GpuFailure::of("ffmpeg did not take the shared device", e))
}

/// Copies frames from their decoder's images into a P010 kernel's planes,
/// on wgpu's queue. Each copy waits on its frame's semaphore on the GPU.
/// One kernel at a time holds the device. Its thread alone submits to
/// wgpu's queue, so the copies take no lock
pub(crate) struct PlaneCopier {
    device: ash::Device,
    queue: vk::Queue,
    pool: vk::CommandPool,
    /// Taken in turn
    slots: Vec<CopySlot>,
    next: usize,
    /// Whether a copy took longer than `FRAME_TIMEOUT` on the GPU
    timed_out: bool,
    /// The kernel's Y' plane and its Cb Cr plane. Dropped by `Drop`
    planes: ManuallyDrop<[wgpu::Texture; 2]>,
    /// The planes' images and their sizes
    raw_planes: [(vk::Image, vk::Extent3D); 2],
}

/// A command buffer of the copier's, and the fence of its submissions
#[derive(Clone, Copy)]
struct CopySlot {
    buffer: vk::CommandBuffer,
    fence: vk::Fence,
    /// Whether the fence's submission may still be on the GPU
    submitted: bool,
}

impl PlaneCopier {
    /// The copier on `device`'s `queue`, of family `family`, into `planes`,
    /// whose images and sizes `raw_planes` holds
    fn new(
        device: ash::Device,
        queue: vk::Queue,
        family: u32,
        planes: [wgpu::Texture; 2],
        raw_planes: [(vk::Image, vk::Extent3D); 2],
    ) -> Result<PlaneCopier, GpuFailure> {
        let failed =
            |e: vk::Result| GpuFailure::of("the copier of decoded frames did not start", e);
        let pool_info = vk::CommandPoolCreateInfo::default()
            .queue_family_index(family)
            .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER);
        // SAFETY: `device` is live, and has a queue of `family`
        let pool = unsafe { device.create_command_pool(&pool_info, None) }.map_err(failed)?;
        // `Drop` frees what is made from here on
        let mut copier = PlaneCopier {
            device,
            queue,
            pool,
            slots: Vec::new(),
            next: 0,
            timed_out: false,
            planes: ManuallyDrop::new(planes),
            raw_planes,
        };

        let buffers_info = vk::CommandBufferAllocateInfo::default()
            .command_pool(pool)
            .command_buffer_count(COPIES_IN_FLIGHT as u32);
        // SAFETY: the pool is the copier's
        let buffers =
            unsafe { copier.device.allocate_command_buffers(&buffers_info) }.map_err(failed)?;
        for buffer in buffers {
            // SAFETY: `device` is live
            let fence = unsafe { (copier.device).create_fence(&Default::default(), None) }
                .map_err(failed)?;
            copier.slots.push(CopySlot {
                buffer,
                fence,
                submitted: false,
            });
        }

        Ok(copier)
    }

    /// Whether a copy took longer than `FRAME_TIMEOUT` on the GPU. A GPU
    /// that took so long counts as hung
    pub(crate) fn timed_out(&self) -> bool {
        self.timed_out
    }

    /// Copies `frame`'s picture into the planes. `frame` may be dropped
    /// once the copy is submitted. Its decoder waits for the copy before it
    /// writes the image again
    pub(crate) fn copy(&mut self, frame: &mut DecodedFrame) -> Result<(), GpuFailure> {
        let failed = |e: vk::Result| GpuFailure::of("a decoded frame was not copied", e);
        let index = self.next;
        self.next = (index + 1) % self.slots.len();
        let CopySlot {
            buffer,
            fence,
            submitted,
        } = self.slots[index];
        // the slot's last copy was `COPIES_IN_FLIGHT` copies ago
        if submitted {
            // SAFETY: the fence is the copier's
            match unsafe { (self.device).wait_for_fences(&[fence], true, COPY_TIMEOUT_NANOS) } {
                Ok(()) => {}
                Err(vk::Result::TIMEOUT) => {
                    self.timed_out = true;
                    let hung = "the GPU did not finish copying a decoded frame";
                    return Err(GpuFailure(hung.to_owned()));
                }
                Err(e) => return Err(failed(e)),
            }
            // SAFETY: the fence's submission ended
            unsafe { self.device.reset_fences(&[fence]) }.map_err(failed)?;
            self.slots[index].submitted = false;
        }

        let submit_copy = |image: &VulkanImage| {
            if vk::Format::from_raw(image.format) != P010_IMAGE {
                let format = image.format;
                return Err(GpuFailure(format!(
                    "a decoded image has the Vulkan format {format}"
                )));
            }

            // SAFETY: the buffer's last submission ended. The image is
            // locked, and lives while the frame does
            unsafe { self.record(buffer, image) }.map_err(failed)?;
            let semaphore = vk::Semaphore::from_raw(image.semaphore);
            let semaphore_at = |value| {
                vk::SemaphoreSubmitInfo::default()
                    .semaphore(semaphore)
                    .value(value)
                    .stage_mask(vk::PipelineStageFlags2::TRANSFER)
            };
            let (wait, signal) = (
                [semaphore_at(image.semaphore_value)],
                [semaphore_at(image.semaphore_value + 1)],
            );
            let buffers = [vk::CommandBufferSubmitInfo::default().command_buffer(buffer)];
            let submit = vk::SubmitInfo2::default()
                .wait_semaphore_infos(&wait)
                .signal_semaphore_infos(&signal)
                .command_buffer_infos(&buffers);
            // SAFETY: the kernel that holds the device alone submits to the
            // queue. The submission waits on the frame's value and signals the
            // next, as ffmpeg's frames ask. The fence is unsignalled
            unsafe { (self.device).queue_submit2(self.queue, &[submit], fence) }.map_err(failed)?;

            Ok(ImageRelease {
                layout: vk::ImageLayout::TRANSFER_SRC_OPTIMAL.as_raw(),
                access: vk::AccessFlags::TRANSFER_READ.as_raw(),
                semaphore_value: image.semaphore_value + 1,
            })
        };
        // SAFETY: the copy waits on the frame's value and signals the next.
        // The release is how the copy leaves the image. A copy that fails
        // submits nothing
        unsafe { frame.with_locked_image(submit_copy) }?;

        self.slots[index].submitted = true;
        Ok(())
    }

    /// Records into `encoder` the state that the next copy expects of the
    /// planes. The copies write without wgpu, so each of the kernel's
    /// submissions ends with it
    pub(crate) fn ready_planes(&self, encoder: &mut wgpu::CommandEncoder) {
        encoder.transition_resources(iter::empty(), self.planes.iter().map(awaiting_copy));
    }

    /// Records into `buffer` the copy of `image`'s picture into the planes
    ///
    /// # Safety
    ///
    /// `buffer` must be the copier's, with its last submission ended.
    /// `image` must be a locked frame's live image
    unsafe fn record(
        &self,
        buffer: vk::CommandBuffer,
        image: &VulkanImage,
    ) -> Result<(), vk::Result> {
        use vk::ImageAspectFlags as Aspect;
        use vk::ImageLayout as Layout;

        let source = vk::Image::from_raw(image.image);
        // the decode's writes reach the copy through the semaphore. The
        // barrier changes the image's layout once the wait is over
        let barrier = vk::ImageMemoryBarrier::default()
            .src_access_mask(vk::AccessFlags::empty())
            .dst_access_mask(vk::AccessFlags::TRANSFER_READ)
            .old_layout(Layout::from_raw(image.layout))
            .new_layout(Layout::TRANSFER_SRC_OPTIMAL)
            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .image(source)
            .subresource_range(vk::ImageSubresourceRange {
                aspect_mask: Aspect::PLANE_0 | Aspect::PLANE_1,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: 0,
                layer_count: 1,
            });
        let layers = |aspect_mask| vk::ImageSubresourceLayers {
            aspect_mask,
            mip_level: 0,
            base_array_layer: 0,
            layer_count: 1,
        };
        // the picture's chroma starts at half its luma offsets, which are
        // even
        let region = |aspect, subsampling: u32, extent| vk::ImageCopy {
            src_subresource: layers(aspect),
            src_offset: vk::Offset3D {
                x: (image.crop_left / subsampling) as i32,
                y: (image.crop_top / subsampling) as i32,
                z: 0,
            },
            dst_subresource: layers(Aspect::COLOR),
            dst_offset: vk::Offset3D::default(),
            extent,
        };
        let [(luma, luma_extent), (chroma, chroma_extent)] = self.raw_planes;
        let begin = vk::CommandBufferBeginInfo::default()
            .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);

        let device = &self.device;
        let (source_layout, plane_layout) =
            (Layout::TRANSFER_SRC_OPTIMAL, Layout::TRANSFER_DST_OPTIMAL);
        // SAFETY: as the caller vouches. The planes are in TRANSFER_DST
        // layout, where the kernel's last submission left them
        unsafe {
            device.reset_command_buffer(buffer, vk::CommandBufferResetFlags::empty())?;
            device.begin_command_buffer(buffer, &begin)?;
            device.cmd_pipeline_barrier(
                buffer,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[barrier],
            );
            let luma_region = region(Aspect::PLANE_0, 1, luma_extent);
            device.cmd_copy_image(
                buffer,
                source,
                source_layout,
                luma,
                plane_layout,
                &[luma_region],
            );
            let chroma_region = region(Aspect::PLANE_1, 2, chroma_extent);
            device.cmd_copy_image(
                buffer,
                source,
                source_layout,
                chroma,
                plane_layout,
                &[chroma_region],
            );
            device.end_command_buffer(buffer)
        }
    }
}

impl Drop for PlaneCopier {
    /// Waits for the copies on the GPU, then frees what the copier made. A
    /// lost device ends its copies. A GPU that does not end them in time
    /// keeps all of it, the planes too
    fn drop(&mut self) {
        let submitted: Vec<vk::Fence> = (self.slots.iter())
            .filter(|slot| slot.submitted)
            .map(|slot| slot.fence)
            .collect();
        // SAFETY: the fences are the copier's
        let waited =
            || unsafe { (self.device).wait_for_fences(&submitted, true, COPY_TIMEOUT_NANOS) };
        let ended =
            submitted.is_empty() || matches!(waited(), Ok(()) | Err(vk::Result::ERROR_DEVICE_LOST));
        if !ended {
            return;
        }

        // SAFETY: no copy is on the GPU. Destroying the pool frees its
        // command buffers. `planes` is dropped here once
        unsafe {
            for slot in &self.slots {
                self.device.destroy_fence(slot.fence, None);
            }
            self.device.destroy_command_pool(self.pool, None);
            ManuallyDrop::drop(&mut self.planes);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use vk::QueueFlags as Flags;
    use vk::VideoCodecOperationFlagsKHR as Operations;

    fn family(flags: Flags, video_operations: Operations) -> FamilyCapabilities {
        FamilyCapabilities {
            flags,
            video_operations,
        }
    }

    #[test]
    fn ffmpeg_decodes_on_families_past_wgpus() {
        let general = family(
            Flags::GRAPHICS | Flags::COMPUTE | Flags::TRANSFER,
            Operations::empty(),
        );
        let compute = family(Flags::COMPUTE | Flags::TRANSFER, Operations::empty());
        let transfer = family(Flags::TRANSFER, Operations::empty());
        let decode = family(
            Flags::VIDEO_DECODE_KHR | Flags::TRANSFER,
            Operations::DECODE_H264 | Operations::DECODE_H265 | Operations::DECODE_AV1,
        );
        let encode = family(Flags::VIDEO_ENCODE_KHR, Operations::ENCODE_H265);
        let families = |decode, compute, transfer| {
            Some(DecoderFamilies {
                decode,
                compute,
                transfer,
            })
        };
        let hevc = Operations::DECODE_H265;

        // an RTX 3090's families
        let nvidia = [general, transfer, compute, decode, encode];
        assert_eq!(decoder_families(&nvidia, hevc), families(3, 2, 1));
        // an AMD Radeon iGPU's, whose decode family copies nothing
        let amd_decode = family(Flags::VIDEO_DECODE_KHR, Operations::DECODE_H265);
        let amd = [general, compute, transfer, encode, amd_decode];
        assert_eq!(decoder_families(&amd, hevc), families(4, 1, 2));

        // compute copies too when no family only copies
        let picked = decoder_families(&[general, compute, decode], hevc).unwrap();
        assert_eq!(picked.distinct().collect::<Vec<_>>(), [2, 1]);

        assert_eq!(
            decoder_families(&[general, decode], hevc),
            None,
            "no compute family"
        );
        assert_eq!(
            decoder_families(&[general, compute], hevc),
            None,
            "no decode family"
        );
        let decodes_on_wgpus = family(general.flags, Operations::DECODE_H265);
        assert_eq!(decoder_families(&[decodes_on_wgpus, compute], hevc), None);
    }

    #[test]
    fn a_decode_takes_the_first_family_that_decodes_its_codec() {
        let general = family(
            Flags::GRAPHICS | Flags::COMPUTE | Flags::TRANSFER,
            Operations::empty(),
        );
        let compute = family(Flags::COMPUTE | Flags::TRANSFER, Operations::empty());
        let hevc_alone = family(Flags::VIDEO_DECODE_KHR, Operations::DECODE_H265);
        let both = family(
            Flags::VIDEO_DECODE_KHR,
            Operations::DECODE_H265 | Operations::DECODE_AV1,
        );
        let decode = |families: &[FamilyCapabilities], operation| {
            decoder_families(families, operation).map(|picked| picked.decode)
        };

        let families = [general, compute, hevc_alone, both];
        assert_eq!(decode(&families, Operations::DECODE_H265), Some(2));
        assert_eq!(decode(&families, Operations::DECODE_AV1), Some(3));
        assert_eq!(decode(&families[..3], Operations::DECODE_AV1), None);
    }
}
