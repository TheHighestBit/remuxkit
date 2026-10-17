/* Loads the system's libva for the Linux bundle's libva and libva-drm
 * stubs. The Implib.so stubs call these two functions in place of dlopen
 * and dlsym, on the first call of each libva function.
 *
 * A libva that is missing, or older than the 2.24 that ffmpeg is compiled
 * against, resolves to fallbacks, so a VA-API call returns an error where
 * Implib.so's own resolver would abort the process. The fallbacks are what
 * libva itself does when a driver lacks a function: vaMapBuffer2 maps with
 * vaMapBuffer, and vaSyncBuffer reports itself unimplemented, after which
 * ffmpeg encodes without it.
 *
 * Each fallback is reached through a trampoline that jumps to it with the
 * caller's arguments in registers. On x86-64 a function that ignores its
 * arguments and returns a value of the caller's return type is called
 * correctly that way, so one fallback serves each return type. */
#include <dlfcn.h>
#include <stddef.h>
#include <stdint.h>
#include <string.h>

#include <va/va.h>

/* A library that did not load: the program itself, which dlclose accepts
 * and which exports no libva function */
static void *missing_library;

void *remuxkit_libva_dlopen(const char *name)
{
    void *handle = dlopen(name, RTLD_LAZY | RTLD_GLOBAL);

    if (handle)
        return handle;
    if (!missing_library)
        missing_library = dlopen(NULL, RTLD_LAZY);
    return missing_library;
}

static VAStatus unimplemented(void)
{
    return VA_STATUS_ERROR_UNIMPLEMENTED;
}

static VADisplay no_display(void)
{
    return NULL;
}

static const char *no_text(void)
{
    return "libva is not available";
}

static void *no_callback(void)
{
    return NULL;
}

static int none(void)
{
    return 0;
}

static VAStatus map_buffer2(VADisplay dpy, VABufferID buf_id, void **pbuf, uint32_t flags)
{
    (void)flags;
    return vaMapBuffer(dpy, buf_id, pbuf);
}

/* Every libva function the bundle's libraries call, by the fallback that
 * stands in for it. build.sh stops when a library calls one not named here. */
static const struct {
    const char *name;
    void *fallback;
} fallbacks[] = {
    { "vaAcquireBufferHandle",        (void *)unimplemented },
    { "vaBeginPicture",               (void *)unimplemented },
    { "vaCreateBuffer",               (void *)unimplemented },
    { "vaCreateConfig",               (void *)unimplemented },
    { "vaCreateContext",              (void *)unimplemented },
    { "vaCreateImage",                (void *)unimplemented },
    { "vaCreateSurfaces",             (void *)unimplemented },
    { "vaDeriveImage",                (void *)unimplemented },
    { "vaDestroyBuffer",              (void *)unimplemented },
    { "vaDestroyConfig",              (void *)unimplemented },
    { "vaDestroyContext",             (void *)unimplemented },
    { "vaDestroyImage",               (void *)unimplemented },
    { "vaDestroySurfaces",            (void *)unimplemented },
    { "vaEndPicture",                 (void *)unimplemented },
    { "vaExportSurfaceHandle",        (void *)unimplemented },
    { "vaGetConfigAttributes",        (void *)unimplemented },
    { "vaGetDisplayAttributes",       (void *)unimplemented },
    { "vaGetImage",                   (void *)unimplemented },
    { "vaInitialize",                 (void *)unimplemented },
    { "vaMapBuffer",                  (void *)unimplemented },
    { "vaPutImage",                   (void *)unimplemented },
    { "vaQueryConfigEntrypoints",     (void *)unimplemented },
    { "vaQueryConfigProfiles",        (void *)unimplemented },
    { "vaQueryImageFormats",          (void *)unimplemented },
    { "vaQuerySurfaceAttributes",     (void *)unimplemented },
    { "vaQueryVideoProcFilterCaps",   (void *)unimplemented },
    { "vaQueryVideoProcPipelineCaps", (void *)unimplemented },
    { "vaReleaseBufferHandle",        (void *)unimplemented },
    { "vaRenderPicture",              (void *)unimplemented },
    { "vaSetDriverName",              (void *)unimplemented },
    { "vaSyncBuffer",                 (void *)unimplemented },
    { "vaSyncSurface",                (void *)unimplemented },
    { "vaTerminate",                  (void *)unimplemented },
    { "vaUnmapBuffer",                (void *)unimplemented },
    { "vaGetDisplayDRM",              (void *)no_display },
    { "vaEntrypointStr",              (void *)no_text },
    { "vaErrorStr",                   (void *)no_text },
    { "vaProfileStr",                 (void *)no_text },
    { "vaQueryVendorString",          (void *)no_text },
    { "vaSetErrorCallback",           (void *)no_callback },
    { "vaSetInfoCallback",            (void *)no_callback },
    { "vaMaxNumEntrypoints",          (void *)none },
    { "vaMaxNumImageFormats",         (void *)none },
    { "vaMaxNumProfiles",             (void *)none },
    { "vaMapBuffer2",                 (void *)map_buffer2 },
};

void *remuxkit_libva_dlsym(void *handle, const char *name)
{
    if (handle != missing_library) {
        void *address = dlsym(handle, name);
        if (address)
            return address;
    }
    for (size_t i = 0; i < sizeof(fallbacks) / sizeof(fallbacks[0]); i++) {
        if (!strcmp(fallbacks[i].name, name))
            return fallbacks[i].fallback;
    }
    /* Implib.so aborts on NULL; build.sh keeps the list complete */
    return NULL;
}
