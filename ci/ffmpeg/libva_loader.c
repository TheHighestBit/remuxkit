/* Loads the system's libva for the Linux bundle's libva and libva-drm
 * stubs. The Implib.so stubs call these two functions in place of dlopen
 * and dlsym, on the first call of each libva function.
 *
 * A libva that is missing, or older than 2.24, resolves to fallbacks.
 * ffmpeg is compiled against libva 2.24. A fallback makes a VA-API call
 * return an error. Implib.so's own resolver would abort the process.
 * The fallbacks copy what libva does when a driver lacks a function.
 * vaMapBuffer2 maps with vaMapBuffer. vaSyncBuffer reports itself
 * unimplemented, and ffmpeg then encodes without it.
 *
 * A trampoline jumps to each fallback with the caller's arguments in
 * registers. On x86-64 a function that ignores its arguments is called
 * correctly that way if it returns the caller's return type. So one
 * fallback covers every function of one return type */
#include <dlfcn.h>
#include <stddef.h>
#include <stdint.h>
#include <string.h>

#include <va/va.h>

/* The handle for a library that did not load. It is the program itself.
 * dlclose accepts it, and it exports no libva function */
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

static const char *unavailable_text(void)
{
    return "libva is not available";
}

static void *no_callback(void)
{
    return NULL;
}

static int zero_count(void)
{
    return 0;
}

static VAStatus map_buffer2(VADisplay dpy, VABufferID buf_id, void **pbuf, uint32_t flags)
{
    (void)flags;
    return vaMapBuffer(dpy, buf_id, pbuf);
}

/* Every libva function the bundle's libraries call, with its fallback.
 * build.sh stops when a library calls one that is missing here. */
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
    { "vaEntrypointStr",              (void *)unavailable_text },
    { "vaErrorStr",                   (void *)unavailable_text },
    { "vaProfileStr",                 (void *)unavailable_text },
    { "vaQueryVendorString",          (void *)unavailable_text },
    { "vaSetErrorCallback",           (void *)no_callback },
    { "vaSetInfoCallback",            (void *)no_callback },
    { "vaMaxNumEntrypoints",          (void *)zero_count },
    { "vaMaxNumImageFormats",         (void *)zero_count },
    { "vaMaxNumProfiles",             (void *)zero_count },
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
    /* Implib.so aborts on NULL. build.sh keeps the list complete */
    return NULL;
}
