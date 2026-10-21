use std::any::Any;
use std::ffi::{CStr, c_char, c_int, c_void};
use std::io::Read;
use std::ptr::{self, NonNull};

use crate::decode::{
    DecodeError, DecodedFrame, Decoder, DecoderConfig, FfmpegError, FrameLayout, Opened,
};

/// A queue family of a `VulkanDevice` that ffmpeg may submit to
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueueFamily {
    pub index: u32,
    /// How many of the family's queues ffmpeg may submit to, from the first
    pub queues: u32,
    /// The `VkQueueFlags` of the work ffmpeg gives the family
    pub flags: u32,
}

/// A Vulkan device its caller made, as ffmpeg takes it. Each handle is the
/// raw value of its Vulkan type
#[derive(Debug, Clone, Copy)]
pub struct VulkanDevice<'a> {
    /// The loader's `vkGetInstanceProcAddr`
    pub get_instance_proc_addr: *const c_void,
    /// `VkInstance`
    pub instance: *mut c_void,
    /// `VkPhysicalDevice`
    pub physical_device: *mut c_void,
    /// `VkDevice`
    pub device: *mut c_void,
    /// The extensions the instance was made with
    pub instance_extensions: &'a [&'static CStr],
    /// The extensions the device was made with
    pub device_extensions: &'a [&'static CStr],
    pub queue_families: &'a [QueueFamily],
}

/// What keeps an adopted device alive
pub type DeviceOwner = Box<dyn Any + Send + Sync>;

/// A Vulkan device of its caller's that ffmpeg adopted. Decoders open on it
/// with `Decoder::open_on_shared_device`. ffmpeg's context keeps the
/// device's owner until its last reference goes, so a decoder and its
/// frames may outlive this value
#[derive(Debug)]
pub struct SharedVulkanDevice {
    /// ffmpeg's `AVBufferRef` of the device context
    raw: NonNull<c_void>,
}

// SAFETY: ffmpeg's device context is reference counted with atomics, and
// nothing reads it through a shared `SharedVulkanDevice`
unsafe impl Send for SharedVulkanDevice {}
// SAFETY: ffmpeg's device context is reference counted with atomics.
// Nothing reads it through a shared `SharedVulkanDevice`
unsafe impl Sync for SharedVulkanDevice {}

impl SharedVulkanDevice {
    /// ffmpeg's adoption of `device`. ffmpeg does not destroy the device.
    /// `owner` keeps the device alive. ffmpeg's context drops it once the
    /// context's last reference goes, on the thread that lets go last. A
    /// failed adoption drops it too.
    ///
    /// # Safety
    ///
    /// `device`'s handles must be live and belong together. `owner` must
    /// keep them alive. The device must have been made with its extensions,
    /// and with `synchronization2` and timeline semaphores enabled. ffmpeg
    /// checks neither. ffmpeg submits to the first `queues` queues of each of
    /// `device.queue_families`. The caller must not submit to them
    pub unsafe fn adopt(
        device: &VulkanDevice<'_>,
        owner: DeviceOwner,
    ) -> Result<SharedVulkanDevice, FfmpegError> {
        let names = |names: &[&CStr]| names.iter().map(|name| name.as_ptr()).collect::<Vec<_>>();
        let count = |len: usize| c_int::try_from(len).expect("a list's length fits a C int");
        let (instance_extensions, device_extensions) = (
            names(device.instance_extensions),
            names(device.device_extensions),
        );
        let raw_device = RkVulkanDevice {
            get_instance_proc_addr: device.get_instance_proc_addr,
            instance: device.instance,
            physical_device: device.physical_device,
            device: device.device,
            instance_extensions: instance_extensions.as_ptr(),
            instance_extension_count: count(instance_extensions.len()),
            device_extensions: device_extensions.as_ptr(),
            device_extension_count: count(device_extensions.len()),
            queue_families: device.queue_families.as_ptr(),
            queue_family_count: count(device.queue_families.len()),
            owner: Box::into_raw(Box::new(owner)).cast(),
            release_owner,
        };

        let mut raw = ptr::null_mut();
        // SAFETY: the shim copies the lists. The names are `'static`. The
        // shim takes the owner, and releases it once. The caller vouches for
        // the handles
        let ret = unsafe { rk_vulkan_device_adopt(&raw_device, &mut raw) };
        match ret {
            0 => Ok(SharedVulkanDevice {
                raw: NonNull::new(raw).expect("an adopted device"),
            }),
            error => Err(FfmpegError(error)),
        }
    }
}

/// Drops an adopted device's owner. ffmpeg's context calls it once
extern "C" fn release_owner(owner: *mut c_void) {
    // SAFETY: `owner` came from `Box::into_raw` in `adopt`
    drop(unsafe { Box::from_raw(owner.cast::<DeviceOwner>()) });
}

impl Drop for SharedVulkanDevice {
    fn drop(&mut self) {
        let mut raw = self.raw.as_ptr();
        // SAFETY: `raw` is a reference from rk_vulkan_device_adopt, released
        // here once
        unsafe { rk_vulkan_device_release(&mut raw) };
    }
}

impl Decoder {
    /// `Decoder::open`, on `device` in place of `config.hardware`. A frame
    /// that no filter graph takes stays in its Vulkan image
    pub fn open_on_shared_device(
        config: &DecoderConfig,
        device: &SharedVulkanDevice,
        input: impl Read + Send + 'static,
    ) -> Result<(Decoder, Opened), DecodeError> {
        Decoder::open_on(config, Some(device.raw), input)
    }
}

/// A frame's Vulkan image while the frame is locked. Each handle is the raw
/// value of its Vulkan type. vulkan.c's `RkVulkanImage`
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VulkanImage {
    /// `VkImage`
    pub image: u64,
    /// `VkFormat`
    pub format: i32,
    /// `VkImageLayout`
    pub layout: i32,
    /// `VkAccessFlags`
    pub access: u32,
    /// The frame's timeline `VkSemaphore`. A use of the image waits on it
    /// for `semaphore_value`
    pub semaphore: u64,
    pub semaphore_value: u64,
    /// The column of the image that the picture starts at. It is even
    pub crop_left: u32,
    /// The row of the image that the picture starts at. It is even
    pub crop_top: u32,
}

/// How a submission left a locked frame's Vulkan image
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageRelease {
    /// `VkImageLayout`
    pub layout: i32,
    /// `VkAccessFlags`
    pub access: u32,
    /// The value the submission signals on the frame's semaphore once it
    /// ends. It is above `VulkanImage::semaphore_value`
    pub semaphore_value: u64,
}

impl DecodedFrame {
    /// Locks the frame's Vulkan image against ffmpeg's own use, and hands
    /// it to `submit`. `submit` returns how its submission left the image.
    /// The frame is unlocked after `submit` returns or panics. Panics when
    /// the frame is not in a Vulkan image.
    ///
    /// # Safety
    ///
    /// `submit` must wait on the frame's semaphore for its value, and signal
    /// a higher value. The `ImageRelease` it returns must give the image's
    /// layout and access after the submission, and the value it signals. A
    /// `submit` that fails must have submitted nothing
    pub unsafe fn with_locked_image<E>(
        &mut self,
        submit: impl FnOnce(&VulkanImage) -> Result<ImageRelease, E>,
    ) -> Result<(), E> {
        assert_eq!(
            self.layout(),
            FrameLayout::VulkanImage,
            "the frame is in a Vulkan image"
        );
        let frame = self.av_frame();
        let mut image = VulkanImage::default();
        // SAFETY: `frame` is a Vulkan frame that lives while `self` does
        unsafe { rk_vulkan_frame_lock(frame, &mut image) };
        let mut locked = LockedFrame {
            frame,
            release: ImageRelease {
                layout: image.layout,
                access: image.access,
                semaphore_value: image.semaphore_value,
            },
        };

        let release = submit(&image)?;
        locked.release = release;
        Ok(())
    }
}

/// A Vulkan frame that `rk_vulkan_frame_lock` locked. Dropping it unlocks
/// the frame with `release`
struct LockedFrame {
    frame: *mut c_void,
    release: ImageRelease,
}

impl Drop for LockedFrame {
    fn drop(&mut self) {
        let ImageRelease {
            layout,
            access,
            semaphore_value,
        } = self.release;
        // SAFETY: the frame is locked, and lives while the `DecodedFrame`
        // that locked it does. It is unlocked here once
        unsafe { rk_vulkan_frame_unlock(self.frame, layout, access, semaphore_value) };
    }
}

/// vulkan.c's `RkVulkanDevice`
#[repr(C)]
struct RkVulkanDevice {
    get_instance_proc_addr: *const c_void,
    instance: *mut c_void,
    physical_device: *mut c_void,
    device: *mut c_void,
    instance_extensions: *const *const c_char,
    instance_extension_count: c_int,
    device_extensions: *const *const c_char,
    device_extension_count: c_int,
    queue_families: *const QueueFamily,
    queue_family_count: c_int,
    owner: *mut c_void,
    release_owner: extern "C" fn(*mut c_void),
}

unsafe extern "C" {
    fn rk_vulkan_device_adopt(device: *const RkVulkanDevice, adopted: *mut *mut c_void) -> c_int;
    fn rk_vulkan_device_release(adopted: *mut *mut c_void);
    fn rk_vulkan_frame_lock(frame: *mut c_void, image: *mut VulkanImage);
    fn rk_vulkan_frame_unlock(frame: *mut c_void, layout: i32, access: u32, semaphore_value: u64);
}
