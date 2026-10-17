/* ffprobe's main as remuxkit_ffprobe_main, with every global of ffprobe.c,
 * cmdutils.c and opt_common.c renamed so it does not meet ffmpeg's. */
#include "ffprobe_rename.h"
#include "fftools/cmdutils.h"
#define main remuxkit_ffprobe_main
#include "fftools/ffprobe.c"
