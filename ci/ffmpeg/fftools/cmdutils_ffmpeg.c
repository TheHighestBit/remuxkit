/* ffmpeg's cmdutils.c, taking argv as given. Otherwise it rebuilds argv from
 * GetCommandLineW() on Windows, where the selector would reach the tool.
 * config.h has an include guard, so cmdutils.c's include keeps the override. */
#include "config.h"
#undef HAVE_COMMANDLINETOARGVW
#define HAVE_COMMANDLINETOARGVW 0
#include "fftools/cmdutils.c"
