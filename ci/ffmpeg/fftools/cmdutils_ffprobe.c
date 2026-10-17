/* ffprobe's copy of cmdutils.c, renamed, taking argv as given. */
#include "ffprobe_rename.h"
#include "config.h"
#undef HAVE_COMMANDLINETOARGVW
#define HAVE_COMMANDLINETOARGVW 0
#include "fftools/cmdutils.c"
