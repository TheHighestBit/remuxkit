#include <stdio.h>
#include <stdlib.h>

#ifdef _WIN32
#include <windows.h>
#include <io.h>
#else
#include <signal.h>
#endif

#include "run_tool.h"

/* ffmpeg's and ffprobe's main, renamed by the wrapper files */
int remuxkit_ffmpeg_main(int argc, char **argv);
int remuxkit_ffprobe_main(int argc, char **argv);

#ifdef _WIN32
/* Threads that ffmpeg, x265 and SVT-AV1 create with size 0 take the
 * executable's stack reserve. A Rust binary reserves 1 MiB. ffmpeg.exe
 * reserves 2 MiB. The directive applies to every binary that links this file. */
#pragma comment(linker, "/STACK:2097152")
/* MsgWaitForMultipleObjects is in user32 */
#pragma comment(lib, "user32")

static int handle_usable(DWORD which)
{
    HANDLE h = GetStdHandle(which);
    return h != NULL && h != INVALID_HANDLE_VALUE;
}

static void reopen_on_console(FILE *stream, int fd, DWORD which)
{
    FILE *f;

    if (freopen_s(&f, "CONOUT$", "w", stream) != 0)
        return;
    if (_fileno(stream) != fd)
        _dup2(_fileno(stream), fd);
    SetStdHandle(which, (HANDLE)_get_osfhandle(fd));
}

/* A windows-subsystem binary started from a console has no standard
 * handles, so the tool would print nothing. Pipes from a parent are kept. */
static void attach_parent_console(void)
{
    if (handle_usable(STD_OUTPUT_HANDLE) || handle_usable(STD_ERROR_HANDLE))
        return;
    if (!AttachConsole(ATTACH_PARENT_PROCESS))
        return;
    reopen_on_console(stdout, 1, STD_OUTPUT_HANDLE);
    reopen_on_console(stderr, 2, STD_ERROR_HANDLE);
}
#endif

void remuxkit_prepare_process(void)
{
#ifdef _WIN32
    /* A crash ends the process within milliseconds. With Windows Error
     * Reporting's dialog it holds the process for about 3 s. */
    SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX);
    /* abort() on a failed assertion exits with code 3, without a report. */
    _set_abort_behavior(0, _CALL_REPORTFAULT);
    /* A windows-subsystem process counts as input-idle only once it has
     * waited for messages. Until then Windows shows the busy cursor. */
    MsgWaitForMultipleObjects(0, NULL, FALSE, 0, QS_ALLINPUT);
    attach_parent_console();
#else
    /* Rust's runtime ignores SIGPIPE. A standalone ffprobe dies of it. */
    signal(SIGPIPE, SIG_DFL);
#endif
}

void remuxkit_run_tool(int tool, int argc, char **argv)
{
    int ret;

    remuxkit_prepare_process();
    switch (tool) {
    case REMUXKIT_TOOL_FFMPEG:
        ret = remuxkit_ffmpeg_main(argc, argv);
        break;
    case REMUXKIT_TOOL_FFPROBE:
        ret = remuxkit_ffprobe_main(argc, argv);
        break;
    default:
        fprintf(stderr, "remuxkit_run_tool: no tool %d\n", tool);
        ret = 2;
        break;
    }

    /* ffprobe writes with printf and never flushes. */
    fflush(NULL);
    exit(ret);
}
