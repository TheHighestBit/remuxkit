/* ffprobe's main as remuxkit_ffprobe_main. ffprobe_rename.h renames every
 * global of ffprobe.c, cmdutils.c and opt_common.c, so none clashes with
 * ffmpeg's. cmdutils.h is included first for its "#undef main" on Windows. */
#include "ffprobe_rename.h"
#include "fftools/cmdutils.h"
#define main remuxkit_ffprobe_main
#include "fftools/ffprobe.c"
