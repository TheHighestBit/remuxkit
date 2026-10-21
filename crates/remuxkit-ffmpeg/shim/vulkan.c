/* Lets ffmpeg's Vulkan decoder decode on a device its caller made, and
 * hands the caller each decoded frame's image. The caller copies the image
 * on the GPU. vulkan.rs declares these functions and structs by hand, and
 * must keep them in step. */
#include <stdint.h>
#include <string.h>

#include <libavutil/hwcontext.h>
#include <libavutil/hwcontext_vulkan.h>
#include <libavutil/mem.h>

/* A queue family of the caller's device that ffmpeg may submit to */
typedef struct RkQueueFamily {
    uint32_t index;
    uint32_t queues;
    /* VkQueueFlags of the work ffmpeg gives the family */
    uint32_t flags;
} RkQueueFamily;

/* A device the caller made */
typedef struct RkVulkanDevice {
    /* The caller's loader's PFN_vkGetInstanceProcAddr */
    void *get_instance_proc_addr;
    VkInstance instance;
    VkPhysicalDevice physical_device;
    VkDevice device;
    /* The extensions the instance and the device were made with. The
     * names must live as long as the process. The lists are copied */
    const char *const *instance_extensions;
    int instance_extension_count;
    const char *const *device_extensions;
    int device_extension_count;
    const RkQueueFamily *queue_families;
    int queue_family_count;
    /* What keeps the device alive. ffmpeg's context hands it to
     * `release_owner` once the context's last reference goes */
    void *owner;
    void (*release_owner)(void *owner);
} RkVulkanDevice;

/* An adopted device's owner, and how it is released */
typedef struct DeviceOwner {
    void *owner;
    void (*release)(void *owner);
} DeviceOwner;

/* A locked frame's image, as the caller copies it */
typedef struct RkVulkanImage {
    /* VkImage */
    uint64_t image;
    /* VkFormat */
    int32_t format;
    /* VkImageLayout */
    int32_t layout;
    /* VkAccessFlags */
    uint32_t access;
    /* The frame's timeline VkSemaphore. A use of the image waits on its
     * value */
    uint64_t semaphore;
    uint64_t semaphore_value;
    /* Where the picture starts in the image */
    uint32_t crop_left;
    uint32_t crop_top;
} RkVulkanImage;

/* A copy of the list of `count` names at `names`, or NULL */
static const char *const *copy_names(const char *const *names, int count)
{
    /* An empty list still gets a pointer that is not NULL */
    const char **copy = av_malloc_array(count > 0 ? count : 1, sizeof(*copy));

    if (copy && count > 0)
        memcpy(copy, names, count * sizeof(*copy));
    return copy;
}

/* Frees what rk_vulkan_device_adopt made, and releases the device's
 * owner, once the last reference to the device context goes. ffmpeg has
 * let go of the device by then */
static void release_adopted(AVHWDeviceContext *context)
{
    AVVulkanDeviceContext *vulkan = context->hwctx;
    DeviceOwner *owner = context->user_opaque;

    av_freep(&vulkan->enabled_inst_extensions);
    av_freep(&vulkan->enabled_dev_extensions);
    owner->release(owner->owner);
    av_freep(&context->user_opaque);
}

/* Makes `device` a Vulkan device of ffmpeg's in `adopted`. ffmpeg does not
 * destroy the device. Its decoders read the extension lists for as long
 * as they live, so ffmpeg's context keeps copies of them. The context
 * takes the device's owner, also when the adoption fails. Returns 0 or an
 * AVERROR */
int rk_vulkan_device_adopt(const RkVulkanDevice *device, AVBufferRef **adopted)
{
    AVBufferRef *ref = av_hwdevice_ctx_alloc(AV_HWDEVICE_TYPE_VULKAN);
    DeviceOwner *owner = av_malloc(sizeof(*owner));
    AVHWDeviceContext *context;
    AVVulkanDeviceContext *vulkan;
    int ret;

    *adopted = NULL;
    if (!ref || !owner) {
        av_buffer_unref(&ref);
        av_free(owner);
        device->release_owner(device->owner);
        return AVERROR(ENOMEM);
    }

    context = (AVHWDeviceContext *)ref->data;
    vulkan = context->hwctx;
    owner->owner = device->owner;
    owner->release = device->release_owner;
    context->user_opaque = owner;
    /* From here on, the context's last reference releases the owner */
    context->free = release_adopted;
    if (device->queue_family_count > (int)(sizeof(vulkan->qf) / sizeof(vulkan->qf[0]))) {
        av_buffer_unref(&ref);
        return AVERROR(EINVAL);
    }

    vulkan->get_proc_addr = (PFN_vkGetInstanceProcAddr)device->get_instance_proc_addr;
    vulkan->inst = device->instance;
    vulkan->phys_dev = device->physical_device;
    vulkan->act_dev = device->device;
    /* ffmpeg reads the device's features from the driver, not from here */
    vulkan->device_features.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2;
    vulkan->enabled_inst_extensions =
        copy_names(device->instance_extensions, device->instance_extension_count);
    vulkan->nb_enabled_inst_extensions = device->instance_extension_count;
    vulkan->enabled_dev_extensions =
        copy_names(device->device_extensions, device->device_extension_count);
    vulkan->nb_enabled_dev_extensions = device->device_extension_count;
    if (!vulkan->enabled_inst_extensions || !vulkan->enabled_dev_extensions) {
        av_buffer_unref(&ref);
        return AVERROR(ENOMEM);
    }

    for (int i = 0; i < device->queue_family_count; i++) {
        vulkan->qf[i].idx = (int)device->queue_families[i].index;
        vulkan->qf[i].num = (int)device->queue_families[i].queues;
        vulkan->qf[i].flags = (VkQueueFlagBits)device->queue_families[i].flags;
    }
    vulkan->nb_qf = device->queue_family_count;

    if ((ret = av_hwdevice_ctx_init(ref)) < 0) {
        av_buffer_unref(&ref);
        return ret;
    }

    *adopted = ref;
    return 0;
}

void rk_vulkan_device_release(AVBufferRef **adopted)
{
    av_buffer_unref(adopted);
}

/* Locks the Vulkan frame `frame` against ffmpeg's own use, and writes its
 * image into `image` */
void rk_vulkan_frame_lock(AVFrame *frame, RkVulkanImage *image)
{
    AVHWFramesContext *frames = (AVHWFramesContext *)frame->hw_frames_ctx->data;
    AVVulkanFramesContext *vk_frames = frames->hwctx;
    AVVkFrame *vk_frame = (AVVkFrame *)frame->data[0];

    vk_frames->lock_frame(frames, vk_frame);
    image->image = (uint64_t)(uintptr_t)vk_frame->img[0];
    image->format = vk_frames->format[0];
    image->layout = vk_frame->layout[0];
    image->access = vk_frame->access[0];
    image->semaphore = (uint64_t)(uintptr_t)vk_frame->sem[0];
    image->semaphore_value = vk_frame->sem_value[0];
    image->crop_left = (uint32_t)frame->crop_left;
    image->crop_top = (uint32_t)frame->crop_top;
}

/* Unlocks the frame that rk_vulkan_frame_lock locked. The caller's use
 * left its image in `layout` with `access`, and signals `semaphore_value`
 * once it ends */
void rk_vulkan_frame_unlock(AVFrame *frame, int32_t layout, uint32_t access,
                            uint64_t semaphore_value)
{
    AVHWFramesContext *frames = (AVHWFramesContext *)frame->hw_frames_ctx->data;
    AVVulkanFramesContext *vk_frames = frames->hwctx;
    AVVkFrame *vk_frame = (AVVkFrame *)frame->data[0];

    vk_frame->layout[0] = (VkImageLayout)layout;
    vk_frame->access[0] = (VkAccessFlagBits)access;
    vk_frame->sem_value[0] = semaphore_value;
    vk_frames->unlock_frame(frames, vk_frame);
}
