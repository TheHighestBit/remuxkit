/* ffmpeg's main as remuxkit_ffmpeg_main. cmdutils.h does "#undef main" on
 * Windows, so it comes first; its include guard keeps ffmpeg.c's include of
 * it from undoing the rename. */
#include "fftools/cmdutils.h"
#define main remuxkit_ffmpeg_main
#include "fftools/ffmpeg.c"
