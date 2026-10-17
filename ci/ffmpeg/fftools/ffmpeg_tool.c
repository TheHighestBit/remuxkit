/* ffmpeg's main as remuxkit_ffmpeg_main. cmdutils.h does "#undef main" on
 * Windows, so it is included first. Its include guard stops ffmpeg.c's own
 * include of it from undoing the rename. */
#include "fftools/cmdutils.h"
#define main remuxkit_ffmpeg_main
#include "fftools/ffmpeg.c"
