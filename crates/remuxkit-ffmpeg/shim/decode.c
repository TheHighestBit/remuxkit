/* Decodes an HEVC or AV1 track through ffmpeg's libraries for remuxkit's
 * measurement. Its frames are those of ffmpeg's command line.
 * fftools/ffmpeg_dec.c and fftools/ffmpeg_filter.c are the reference for
 * each behaviour. A callback gives the demuxer its bytes. The decoder runs
 * on the hardware API the caller names, or on the caller's own Vulkan
 * device. A filter graph applies the container's crop and the caller's
 * filters. On the caller's device, a frame that no graph takes stays on
 * the GPU. decode.rs declares these
 * functions, structs and values by hand, and must keep them in step. */
#include <stdint.h>
#include <stdio.h>
#include <string.h>

#include <libavcodec/avcodec.h>
#include <libavfilter/avfilter.h>
#include <libavfilter/buffersink.h>
#include <libavfilter/buffersrc.h>
#include <libavformat/avformat.h>
#include <libavutil/hwcontext.h>
#include <libavutil/intreadwrite.h>
#include <libavutil/pixdesc.h>

#ifdef _WIN32
#include <windows.h>
static SRWLOCK log_lock = SRWLOCK_INIT;
#define LOG_LOCK() AcquireSRWLockExclusive(&log_lock)
#define LOG_UNLOCK() ReleaseSRWLockExclusive(&log_lock)
#else
#include <pthread.h>
static pthread_mutex_t log_lock = PTHREAD_MUTEX_INITIALIZER;
#define LOG_LOCK() pthread_mutex_lock(&log_lock)
#define LOG_UNLOCK() pthread_mutex_unlock(&log_lock)
#endif

/* rk_decoder_receive's results besides an AVERROR */
enum rk_received { RK_FRAME = 0, RK_END = 1 };

enum rk_container { RK_MATROSKA = 1, RK_HEVC = 2, RK_IVF = 3 };

enum rk_codec { RK_CODEC_HEVC = 1, RK_CODEC_AV1 = 2 };

enum rk_hardware {
    RK_SOFTWARE = 0,
    RK_VULKAN = 1,
    RK_D3D11VA = 2,
    RK_VAAPI = 3,
    RK_VIDEOTOOLBOX = 4,
};

enum rk_layout { RK_PLANAR = 1, RK_P010 = 2, RK_VULKAN_IMAGE = 3 };

/* What take_decoded did with a frame */
enum taken { FRAME_IN_GRAPH, FRAME_TO_GIVE };

/* The bytes the demuxer reads at a time */
#define READ_BUFFER_SIZE (1 << 16)

/* The frames fftools' queue holds. fftools adds them to a hardware
 * decoder's pool */
#define FFTOOLS_QUEUED_FRAMES 2

/* Fills `buf` with up to `size` bytes. Returns how many, 0 at the end of
 * the bytes, or a negative number when they cannot be read */
typedef int (*rk_read_fn)(void *opaque, uint8_t *buf, int size);

/* Takes one whole line of ffmpeg's log, without its line end */
typedef void (*rk_log_fn)(int level, const char *line);

typedef struct RkDecoderConfig {
    int container;
    /* The track's codec, an rk_codec */
    int codec;
    rk_read_fn read;
    void *read_opaque;
    int hardware;
    /* ffmpeg's name of the device, such as the GPU's number in its Vulkan
     * listing. NULL lets the API pick */
    const char *device;
    /* A Vulkan device from rk_vulkan_device_adopt, or NULL. The decoder
     * decodes on it in place of `hardware` and `device` */
    AVBufferRef *shared_device;
    /* The filters after the container's crop, as one filter string. NULL
     * for none */
    const char *filters;
    /* How many frames the caller holds at once. A hardware decoder's pool
     * grows by them */
    int frames_held;
} RkDecoderConfig;

typedef struct RkOpened {
    /* The hardware device's AVERROR when it did not open, and the CPU
     * decodes. 0 when it opened */
    int device_error;
} RkOpened;

typedef struct RkFrame {
    int width;
    int height;
    int layout;
    /* RK_PLANAR: Y', Cb and Cr. RK_P010: Y', and Cb and Cr in turn.
     * RK_VULKAN_IMAGE: none, as the picture is in the frame's image */
    const uint8_t *planes[3];
    int strides[3];
    /* Freed by rk_frame_release */
    AVFrame *frame;
} RkFrame;

typedef struct RkStats {
    uint64_t frames;
    /* Packets the decoder refused, and frames it failed to give */
    uint64_t decode_errors;
    /* Frames the decoder gave with concealed errors */
    uint64_t corrupt_frames;
    /* libavcodec left the hardware decoder for its software one */
    int software_fallback;
} RkStats;

/* The pixels a container crops off each side */
typedef struct Crop {
    uint32_t top;
    uint32_t bottom;
    uint32_t left;
    uint32_t right;
} Crop;

typedef struct RkDecoder {
    rk_read_fn read;
    void *read_opaque;
    AVFormatContext *demuxer;
    AVIOContext *io;
    AVCodecContext *codec;
    AVBufferRef *device;
    /* `device` is the caller's */
    int shares_device;
    enum AVHWDeviceType device_type;
    enum AVPixelFormat hardware_format;
    int stream_index;
    AVPacket *packet;
    AVFrame *decoded;
    AVFrame *filtered;
    /* All zero when the container crops nothing */
    Crop crop;
    /* NULL for none */
    char *filters;
    AVFilterGraph *graph;
    AVFilterContext *source;
    AVFilterContext *sink;
    /* The first frame's size and format. Later frames must keep them */
    int first_width;
    int first_height;
    int first_format;
    /* `packet` holds a packet the decoder did not take yet */
    int packet_pending;
    int packets_ended;
    int decoder_ended;
    int graph_ended;
    /* The AVERROR the decoder failed with. 0 while it has not failed */
    int error;
    RkStats stats;
} RkDecoder;

static rk_log_fn log_sink;
static int log_print_prefix = 1;
static char log_line[4096];
static size_t log_line_len;

/* Hands the sink ffmpeg's log one whole line at a time, each line with its
 * level tag. ffmpeg logs from its own threads too */
static void log_callback(void *context, int level, const char *format, va_list args)
{
    char part[1024];

    /* The bits above the low byte carry a colour */
    if (level >= 0)
        level &= 0xff;
    if (level > av_log_get_level())
        return;

    LOG_LOCK();
    av_log_format_line2(context, level, format, args, part, sizeof(part), &log_print_prefix);
    for (const char *c = part; *c; c++) {
        if (*c == '\n' || *c == '\r') {
            if (log_line_len > 0 && log_sink) {
                log_line[log_line_len] = '\0';
                log_sink(level, log_line);
            }
            log_line_len = 0;
        } else if (log_line_len + 1 < sizeof(log_line)) {
            log_line[log_line_len++] = *c;
        }
    }

    LOG_UNLOCK();
}

/* Sends ffmpeg's log to `sink` from now on, for the whole process. Lines
 * above `level`, an AV_LOG_ level, are dropped */
void rk_set_log(rk_log_fn sink, int level)
{
    LOG_LOCK();
    log_sink = sink;
    LOG_UNLOCK();
    av_log_set_level(level);
    av_log_set_flags(AV_LOG_PRINT_LEVEL);
    av_log_set_callback(log_callback);
}

/* Returns 0 when each library is the version its headers name, else the
 * number of libraries that differ */
int rk_check_versions(void)
{
    return (avutil_version() != LIBAVUTIL_VERSION_INT) +
           (avcodec_version() != LIBAVCODEC_VERSION_INT) +
           (avformat_version() != LIBAVFORMAT_VERSION_INT) +
           (avfilter_version() != LIBAVFILTER_VERSION_INT);
}

/* Writes the text of the AVERROR `error` into `buf` */
void rk_error_text(int error, char *buf, size_t size)
{
    if (av_strerror(error, buf, size) < 0)
        snprintf(buf, size, "error %d", error);
}

static int read_packet(void *opaque, uint8_t *buf, int size)
{
    RkDecoder *decoder = opaque;
    int n = decoder->read(decoder->read_opaque, buf, size);

    if (n == 0)
        return AVERROR_EOF;
    return n < 0 ? AVERROR(EIO) : n;
}

/* The pixel format of the frames `codec` decodes on a device of `type`, as
 * fftools' hw_device_setup_for_decode finds it. AV_PIX_FMT_NONE when the
 * decoder has none */
static enum AVPixelFormat hardware_pixel_format(const AVCodec *codec, enum AVHWDeviceType type)
{
    const AVCodecHWConfig *config;

    for (int i = 0; (config = avcodec_get_hw_config(codec, i)); i++) {
        if ((config->methods & AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX) &&
            config->device_type == type)
            return config->pix_fmt;
    }

    return AV_PIX_FMT_NONE;
}

/* fftools' get_format: the device's hardware format, else the first
 * software format. libavcodec asks again without a hardware format whose
 * setup failed. It runs on libavcodec's own threads, so it writes nothing */
static enum AVPixelFormat get_format(AVCodecContext *codec, const enum AVPixelFormat *formats)
{
    const RkDecoder *decoder = codec->opaque;
    const enum AVPixelFormat *format;

    for (format = formats; *format != AV_PIX_FMT_NONE; format++) {
        const AVPixFmtDescriptor *desc = av_pix_fmt_desc_get(*format);

        if (!(desc->flags & AV_PIX_FMT_FLAG_HWACCEL) || *format == decoder->hardware_format)
            break;
    }

    return *format;
}

static enum AVHWDeviceType hardware_device_type(int hardware)
{
    switch (hardware) {
    case RK_VULKAN: return AV_HWDEVICE_TYPE_VULKAN;
    case RK_D3D11VA: return AV_HWDEVICE_TYPE_D3D11VA;
    case RK_VAAPI: return AV_HWDEVICE_TYPE_VAAPI;
    case RK_VIDEOTOOLBOX: return AV_HWDEVICE_TYPE_VIDEOTOOLBOX;
    default: return AV_HWDEVICE_TYPE_NONE;
    }
}

void rk_decoder_close(RkDecoder *decoder)
{
    if (!decoder)
        return;

    avfilter_graph_free(&decoder->graph);
    avcodec_free_context(&decoder->codec);
    av_buffer_unref(&decoder->device);
    avformat_close_input(&decoder->demuxer);
    if (decoder->io) {
        av_freep(&decoder->io->buffer);
        avio_context_free(&decoder->io);
    }

    av_packet_free(&decoder->packet);
    av_frame_free(&decoder->decoded);
    av_frame_free(&decoder->filtered);
    av_freep(&decoder->filters);
    av_free(decoder);
}

/* ffmpeg's demuxer of `container`, an rk_container. An IVF file holds an
 * AV1 track. NULL for another value, which leaves ffmpeg to probe the
 * input */
static const char *demuxer_name(int container)
{
    switch (container) {
    case RK_MATROSKA: return "matroska";
    case RK_HEVC: return "hevc";
    case RK_IVF: return "ivf";
    default: return NULL;
    }
}

/* The decoder of a track of `codec`, an rk_codec. AV1's decoder is named,
 * as remuxkit's command lines name it. ffmpeg's own AV1 decoder runs
 * `on_device`, since it decodes through a hardware API alone. dav1d
 * decodes AV1 without a device */
static const AVCodec *find_decoder(int codec, int on_device)
{
    if (codec == RK_CODEC_AV1)
        return avcodec_find_decoder_by_name(on_device ? "av1" : "libdav1d");

    return avcodec_find_decoder(AV_CODEC_ID_HEVC);
}

/* Opens the demuxer on `config`'s bytes and the decoder of its first video
 * stream. `opened` reports a hardware device that did not open. The CPU
 * then decodes. The decoder keeps no pointer into `config` but its read
 * callback's opaque pointer */
int rk_decoder_open(RkDecoder **out, const RkDecoderConfig *config, RkOpened *opened)
{
    RkDecoder *decoder;
    const AVCodec *video_decoder;
    const AVInputFormat *input_format;
    AVDictionary *options = NULL;
    unsigned char *buffer;
    AVStream *stream;
    const AVPacketSideData *crop;
    int ret;

    *out = NULL;
    memset(opened, 0, sizeof(*opened));
    decoder = av_mallocz(sizeof(*decoder));
    if (!decoder)
        return AVERROR(ENOMEM);
    decoder->read = config->read;
    decoder->read_opaque = config->read_opaque;
    decoder->stream_index = -1;
    decoder->hardware_format = AV_PIX_FMT_NONE;
    decoder->first_format = AV_PIX_FMT_NONE;
    decoder->packet = av_packet_alloc();
    decoder->decoded = av_frame_alloc();
    decoder->filtered = av_frame_alloc();
    if (config->filters && *config->filters)
        decoder->filters = av_strdup(config->filters);
    if (!decoder->packet || !decoder->decoded || !decoder->filtered ||
        (config->filters && *config->filters && !decoder->filters)) {
        ret = AVERROR(ENOMEM);
        goto fail;
    }

    buffer = av_malloc(READ_BUFFER_SIZE);
    decoder->io = buffer ? avio_alloc_context(buffer, READ_BUFFER_SIZE, 0, decoder, read_packet,
                                              NULL, NULL)
                         : NULL;
    if (!decoder->io) {
        av_free(buffer);
        ret = AVERROR(ENOMEM);
        goto fail;
    }
    decoder->demuxer = avformat_alloc_context();
    if (!decoder->demuxer) {
        ret = AVERROR(ENOMEM);
        goto fail;
    }

    decoder->demuxer->pb = decoder->io;
    decoder->demuxer->flags |= AVFMT_FLAG_CUSTOM_IO;
    input_format = av_find_input_format(demuxer_name(config->container));
    if ((ret = avformat_open_input(&decoder->demuxer, NULL, input_format, NULL)) < 0)
        goto fail;

    for (unsigned i = 0; i < decoder->demuxer->nb_streams; i++) {
        if (decoder->demuxer->streams[i]->codecpar->codec_type == AVMEDIA_TYPE_VIDEO) {
            decoder->stream_index = (int)i;
            break;
        }
    }
    if (decoder->stream_index < 0) {
        ret = AVERROR_STREAM_NOT_FOUND;
        goto fail;
    }

    stream = decoder->demuxer->streams[decoder->stream_index];
    /* Matroska's PixelCrop, as fftools takes it with -apply_cropping all */
    crop = av_packet_side_data_get(stream->codecpar->coded_side_data,
                                   stream->codecpar->nb_coded_side_data,
                                   AV_PKT_DATA_FRAME_CROPPING);
    if (crop && crop->size >= 16) {
        decoder->crop.top = AV_RL32(crop->data);
        decoder->crop.bottom = AV_RL32(crop->data + 4);
        decoder->crop.left = AV_RL32(crop->data + 8);
        decoder->crop.right = AV_RL32(crop->data + 12);
    }

    decoder->device_type = hardware_device_type(config->hardware);
    if (config->shared_device) {
        decoder->device = av_buffer_ref(config->shared_device);
        if (!decoder->device) {
            ret = AVERROR(ENOMEM);
            goto fail;
        }
        decoder->device_type = ((AVHWDeviceContext *)decoder->device->data)->type;
        decoder->shares_device = 1;
    } else if (decoder->device_type != AV_HWDEVICE_TYPE_NONE) {
        ret = av_hwdevice_ctx_create(&decoder->device, decoder->device_type, config->device,
                                     NULL, 0);
        if (ret < 0) {
            opened->device_error = ret;
            decoder->device_type = AV_HWDEVICE_TYPE_NONE;
        }
    }

    video_decoder = find_decoder(config->codec, decoder->device != NULL);
    if (!video_decoder) {
        ret = AVERROR_DECODER_NOT_FOUND;
        goto fail;
    }
    decoder->codec = avcodec_alloc_context3(video_decoder);
    if (!decoder->codec) {
        ret = AVERROR(ENOMEM);
        goto fail;
    }
    if ((ret = avcodec_parameters_to_context(decoder->codec, stream->codecpar)) < 0)
        goto fail;
    decoder->codec->pkt_timebase = stream->time_base;
    decoder->codec->opaque = decoder;
    decoder->codec->get_format = get_format;
    /* fftools crops each frame itself, after the download */
    decoder->codec->apply_cropping = 0;
    av_dict_set(&options, "threads", "auto", 0);

    if (decoder->device) {
        decoder->codec->hw_device_ctx = av_buffer_ref(decoder->device);
        decoder->hardware_format = hardware_pixel_format(video_decoder, decoder->device_type);
        /* fftools adds its queue's frames after avcodec_open2. Frame
         * threads copy the context at open and miss that. The caller's
         * held frames come on top */
        av_dict_set_int(&options, "extra_hw_frames",
                        FFTOOLS_QUEUED_FRAMES + config->frames_held, 0);
    }

    ret = avcodec_open2(decoder->codec, video_decoder, &options);
    av_dict_free(&options);
    if (ret < 0)
        goto fail;

    *out = decoder;
    return 0;

fail:
    av_dict_free(&options);
    rk_decoder_close(decoder);
    return ret;
}

/* Whether the container crops the picture */
static int crops(const Crop *crop)
{
    return crop->top || crop->bottom || crop->left || crop->right;
}

/* Whether the container's crop or the caller's filters need a graph */
static int needs_graph(const RkDecoder *decoder)
{
    return crops(&decoder->crop) || decoder->filters;
}

/* Builds the filter graph from the first frame `first`. The container's
 * crop comes first, in fftools' own filter string. The caller's filters
 * follow. The last filter converts to yuv420p10le */
static int build_graph(RkDecoder *decoder, const AVFrame *first)
{
    AVBufferSrcParameters *parameters;
    AVFilterContext *last, *format_filter;
    AVFilterInOut *outputs = NULL, *inputs = NULL;
    AVRational time_base = decoder->demuxer->streams[decoder->stream_index]->time_base;
    const Crop *crop = &decoder->crop;
    char crop_args[128];
    int ret;

    decoder->graph = avfilter_graph_alloc();
    if (!decoder->graph)
        return AVERROR(ENOMEM);
    decoder->source = avfilter_graph_alloc_filter(decoder->graph,
                                                  avfilter_get_by_name("buffer"), "in");
    parameters = av_buffersrc_parameters_alloc();
    if (!decoder->source || !parameters) {
        av_free(parameters);
        return AVERROR(ENOMEM);
    }

    parameters->format = first->format;
    parameters->time_base = time_base;
    parameters->width = first->width;
    parameters->height = first->height;
    parameters->sample_aspect_ratio = first->sample_aspect_ratio;
    parameters->color_space = first->colorspace;
    parameters->color_range = first->color_range;
    ret = av_buffersrc_parameters_set(decoder->source, parameters);
    av_free(parameters);
    if (ret < 0 || (ret = avfilter_init_dict(decoder->source, NULL)) < 0)
        return ret;
    last = decoder->source;

    if (crops(crop)) {
        AVFilterContext *crop_filter;

        snprintf(crop_args, sizeof(crop_args), "w=iw-%u-%u:h=ih-%u-%u:x=%u:y=%u", crop->left,
                 crop->right, crop->top, crop->bottom, crop->left, crop->top);
        if ((ret = avfilter_graph_create_filter(&crop_filter, avfilter_get_by_name("crop"),
                                                "crop", crop_args, NULL, decoder->graph)) < 0 ||
            (ret = avfilter_link(last, 0, crop_filter, 0)) < 0)
            return ret;
        last = crop_filter;
    }

    if ((ret = avfilter_graph_create_filter(&decoder->sink, avfilter_get_by_name("buffersink"),
                                            "out", NULL, NULL, decoder->graph)) < 0 ||
        (ret = avfilter_graph_create_filter(&format_filter, avfilter_get_by_name("format"),
                                            "format", "pix_fmts=yuv420p10le", NULL,
                                            decoder->graph)) < 0 ||
        (ret = avfilter_link(format_filter, 0, decoder->sink, 0)) < 0)
        return ret;

    if (decoder->filters) {
        outputs = avfilter_inout_alloc();
        inputs = avfilter_inout_alloc();
        if (!outputs || !inputs) {
            avfilter_inout_free(&outputs);
            avfilter_inout_free(&inputs);
            return AVERROR(ENOMEM);
        }

        outputs->name = av_strdup("in");
        outputs->filter_ctx = last;
        inputs->name = av_strdup("out");
        inputs->filter_ctx = format_filter;
        ret = avfilter_graph_parse_ptr(decoder->graph, decoder->filters, &inputs, &outputs, NULL);
        avfilter_inout_free(&inputs);
        avfilter_inout_free(&outputs);
        if (ret < 0)
            return ret;
    } else if ((ret = avfilter_link(last, 0, format_filter, 0)) < 0) {
        return ret;
    }

    return avfilter_graph_config(decoder->graph, NULL);
}

/* Whether `frame` asks to be turned or flipped, which fftools would do and
 * the measurement does not */
static int is_turned(const AVFrame *frame)
{
    const AVFrameSideData *side = av_frame_get_side_data(frame, AV_FRAME_DATA_DISPLAYMATRIX);
    const int32_t *matrix;

    if (!side)
        return 0;

    matrix = (const int32_t *)side->data;
    return matrix[0] != 1 << 16 || matrix[1] != 0 || matrix[3] != 0 || matrix[4] != 1 << 16;
}

/* Whether `mapped`, a P010 map of `source`, holds its whole picture. The
 * caller reads `width` and `height` samples through the planes */
static int map_holds_picture(const AVFrame *mapped, const AVFrame *source)
{
    const AVHWFramesContext *frames = (const AVHWFramesContext *)source->hw_frames_ctx->data;
    int chroma_width = (mapped->width + 1) / 2;

    return mapped->data[0] && mapped->data[1] && mapped->width <= frames->width &&
           mapped->height <= frames->height && mapped->linesize[0] >= 2 * mapped->width &&
           mapped->linesize[1] >= 4 * chroma_width;
}

/* Replaces the hardware frame `frame` with its picture in memory. A
 * VideoToolbox frame that no graph takes is mapped to P010, which copies
 * nothing. A frame that does not map to P010 whole is downloaded, as fftools'
 * hwaccel_retrieve_data downloads it with no -hwaccel_output_format. The map
 * is read-only, and a graph's filter could write into it */
static int retrieve_hardware_frame(RkDecoder *decoder, AVFrame *frame)
{
    AVFrame *retrieved = av_frame_alloc();
    int mapped = 0;
    int ret = 0;

    if (!retrieved)
        return AVERROR(ENOMEM);
    if (decoder->device_type == AV_HWDEVICE_TYPE_VIDEOTOOLBOX && !needs_graph(decoder)) {
        /* The map copies the frame's properties itself */
        retrieved->format = AV_PIX_FMT_P010LE;
        mapped = av_hwframe_map(retrieved, frame, AV_HWFRAME_MAP_READ) >= 0 &&
                 map_holds_picture(retrieved, frame);
    }
    if (!mapped) {
        av_frame_unref(retrieved);
        ret = av_hwframe_transfer_data(retrieved, frame, 0);
        if (ret >= 0)
            ret = av_frame_copy_props(retrieved, frame);
    }
    if (ret < 0) {
        av_frame_free(&retrieved);
        return ret;
    }

    av_frame_unref(frame);
    av_frame_move_ref(frame, retrieved);
    av_frame_free(&retrieved);
    return 0;
}

/* Whether the hardware frame `frame` is given as it is, for its caller to
 * copy on the GPU. It must be a Vulkan frame of P010 samples on the
 * caller's device, which no graph takes. Its picture must start on a
 * chroma sample */
static int gives_image(const RkDecoder *decoder, const AVFrame *frame)
{
    const AVHWFramesContext *frames = (const AVHWFramesContext *)frame->hw_frames_ctx->data;

    return decoder->shares_device && frame->format == AV_PIX_FMT_VULKAN &&
           !needs_graph(decoder) && frames->sw_format == AV_PIX_FMT_P010LE &&
           frame->crop_left % 2 == 0 && frame->crop_top % 2 == 0;
}

/* Brings the frame in `decoded` into memory and takes the codec's crop off
 * it, as fftools does. A frame for which gives_image holds stays on the
 * GPU. Returns FRAME_TO_GIVE when `decoded` then holds a frame to give,
 * FRAME_IN_GRAPH when the frame went to the graph, or an AVERROR */
static int take_decoded(RkDecoder *decoder)
{
    AVFrame *frame = decoder->decoded;
    int ret;

    if (frame->decode_error_flags || (frame->flags & AV_FRAME_FLAG_CORRUPT)) {
        av_log(decoder->codec, AV_LOG_WARNING, "corrupt decoded frame\n");
        decoder->stats.corrupt_frames++;
    }
    /* libavcodec left the hardware decoder for its software one */
    if (decoder->device && frame->format != decoder->hardware_format)
        decoder->stats.software_fallback = 1;

    if (frame->format == decoder->hardware_format && frame->hw_frames_ctx &&
        !gives_image(decoder, frame) && (ret = retrieve_hardware_frame(decoder, frame)) < 0)
        return ret;
    if ((ret = av_frame_apply_cropping(frame, AV_FRAME_CROP_UNALIGNED)) < 0)
        return ret;
    if (is_turned(frame)) {
        av_log(decoder->codec, AV_LOG_ERROR, "a frame asks to be turned\n");
        return AVERROR_PATCHWELCOME;
    }

    if (decoder->first_format == AV_PIX_FMT_NONE) {
        /* Frames in these formats are given as they are, unless the graph
         * changes them. A Vulkan frame here is one that gives_image let
         * through */
        int given_as_is = frame->format == AV_PIX_FMT_YUV420P10LE ||
                          frame->format == AV_PIX_FMT_P010LE ||
                          frame->format == AV_PIX_FMT_VULKAN;

        decoder->first_width = frame->width;
        decoder->first_height = frame->height;
        decoder->first_format = frame->format;
        if (needs_graph(decoder) || !given_as_is) {
            if ((ret = build_graph(decoder, frame)) < 0) {
                avfilter_graph_free(&decoder->graph);
                return ret;
            }
        }
    } else if (frame->width != decoder->first_width || frame->height != decoder->first_height ||
               frame->format != decoder->first_format) {
        av_log(decoder->codec, AV_LOG_ERROR, "a frame changes the picture's size or format\n");
        return AVERROR_INPUT_CHANGED;
    }

    decoder->stats.frames++;
    if (!decoder->graph)
        return FRAME_TO_GIVE;

    ret = av_buffersrc_add_frame_flags(decoder->source, frame, AV_BUFFERSRC_FLAG_PUSH);
    av_frame_unref(frame);
    return ret < 0 ? ret : FRAME_IN_GRAPH;
}

/* Sends the decoder the track's next packet, or the end of its packets. A
 * packet the decoder cannot take yet stays pending. A refused packet counts
 * as a decode error. Returns 0, or the AVERROR of a failed read */
static int send_next_packet(RkDecoder *decoder)
{
    int ret;

    if (!decoder->packet_pending) {
        ret = av_read_frame(decoder->demuxer, decoder->packet);
        if (ret == AVERROR_EOF) {
            decoder->packets_ended = 1;
            avcodec_send_packet(decoder->codec, NULL);
            return 0;
        }
        if (ret < 0)
            return ret;
        /* fftools sends the decoder no empty packet */
        if (decoder->packet->stream_index != decoder->stream_index ||
            decoder->packet->size == 0) {
            av_packet_unref(decoder->packet);
            return 0;
        }

        decoder->packet_pending = 1;
    }

    ret = avcodec_send_packet(decoder->codec, decoder->packet);
    /* The decoder takes the packet once its frames are received */
    if (ret == AVERROR(EAGAIN))
        return 0;
    if (ret < 0) {
        av_log(decoder->codec, AV_LOG_ERROR, "Error submitting packet to decoder: %s\n",
               av_err2str(ret));
        decoder->stats.decode_errors++;
    }

    av_packet_unref(decoder->packet);
    decoder->packet_pending = 0;
    return 0;
}

/* Moves `frame` into `out` */
static int give_frame(AVFrame *frame, RkFrame *out)
{
    out->frame = av_frame_alloc();
    if (!out->frame)
        return AVERROR(ENOMEM);

    av_frame_move_ref(out->frame, frame);
    out->width = out->frame->width;
    out->height = out->frame->height;
    if (out->frame->format == AV_PIX_FMT_VULKAN) {
        /* On a hardware frame, the crop shrank the size by the right and
         * bottom crop only. The left and top crop come off here */
        out->width -= (int)out->frame->crop_left;
        out->height -= (int)out->frame->crop_top;
        out->layout = RK_VULKAN_IMAGE;
        return RK_FRAME;
    }

    out->layout = out->frame->format == AV_PIX_FMT_P010LE ? RK_P010 : RK_PLANAR;
    for (int plane = 0; plane < 3; plane++) {
        out->planes[plane] = out->frame->data[plane];
        out->strides[plane] = out->frame->linesize[plane];
    }

    return RK_FRAME;
}

/* rk_decoder_receive, before its error is kept */
static int receive_frame(RkDecoder *decoder, RkFrame *out)
{
    uint64_t errors;
    int ret;

    for (;;) {
        if (decoder->graph) {
            ret = av_buffersink_get_frame(decoder->sink, decoder->filtered);
            if (ret >= 0)
                return give_frame(decoder->filtered, out);
            if (ret == AVERROR_EOF)
                decoder->graph_ended = 1;
            else if (ret != AVERROR(EAGAIN))
                return ret;
        }
        if (decoder->graph_ended || (decoder->decoder_ended && !decoder->graph))
            break;
        /* A graph whose input ended gives frames until its end */
        if (decoder->decoder_ended)
            return AVERROR_BUG;

        ret = avcodec_receive_frame(decoder->codec, decoder->decoded);
        if (ret >= 0) {
            ret = take_decoded(decoder);
            if (ret < 0)
                return ret;
            if (ret == FRAME_TO_GIVE)
                return give_frame(decoder->decoded, out);
        } else if (ret == AVERROR_EOF) {
            decoder->decoder_ended = 1;
            if (decoder->graph &&
                (ret = av_buffersrc_add_frame_flags(decoder->source, NULL, 0)) < 0)
                return ret;
        } else if (ret != AVERROR(EAGAIN)) {
            av_log(decoder->codec, AV_LOG_ERROR, "Decoding error: %s\n", av_err2str(ret));
            decoder->stats.decode_errors++;
        } else if (decoder->packets_ended) {
            /* A flushed decoder gives frames until its end, never EAGAIN */
            return AVERROR_BUG;
        } else if ((ret = send_next_packet(decoder)) < 0) {
            return ret;
        }
    }

    errors = decoder->stats.decode_errors;
    if (errors > 0 && 3 * errors > 2 * (decoder->stats.frames + errors))
        return AVERROR_INVALIDDATA;
    return RK_END;
}

/* Gives the next frame in display order in `out`: RK_FRAME, RK_END at the
 * end of the track, or an AVERROR. Decoding errors go on, as fftools goes
 * on, and count in the stats. A track whose errors outnumber two in three
 * of its frames fails at its end, as fftools fails with exit code 69. Once
 * a call failed, each later call fails with its error */
int rk_decoder_receive(RkDecoder *decoder, RkFrame *out)
{
    int ret;

    memset(out, 0, sizeof(*out));
    if (decoder->error < 0)
        return decoder->error;

    ret = receive_frame(decoder, out);
    if (ret < 0)
        decoder->error = ret;
    return ret;
}

/* Frees `frame`'s picture. Any thread may free it */
void rk_frame_release(RkFrame *frame)
{
    av_frame_free(&frame->frame);
}

void rk_decoder_stats(const RkDecoder *decoder, RkStats *stats)
{
    *stats = decoder->stats;
}
