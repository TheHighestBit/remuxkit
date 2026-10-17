/* The main of remuxkit-ffmpeg-tool, the tests' helper. It takes remuxkit's
 * selector, --run-ffmpeg or --run-ffprobe, as its first argument. */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#ifdef _WIN32
#include <windows.h>
#endif

#include "run_tool.h"

static int run_selected_tool(int argc, char **argv)
{
    int tool = 0;

    if (argc > 1 && !strcmp(argv[1], "--run-ffmpeg"))
        tool = REMUXKIT_TOOL_FFMPEG;
    else if (argc > 1 && !strcmp(argv[1], "--run-ffprobe"))
        tool = REMUXKIT_TOOL_FFPROBE;
    if (!tool) {
        fprintf(stderr, "usage: %s --run-ffmpeg|--run-ffprobe [arguments]\n", argv[0]);
        return 2;
    }

    /* The tool gets argv[0], then the arguments after the selector */
    argv[1] = argv[0];
    remuxkit_run_tool(tool, argc - 1, argv + 1);
}

#ifdef _WIN32
/* A plain main gets its arguments in the ANSI code page. fftools take UTF-8. */
int wmain(int argc, wchar_t **wargv)
{
    char **argv = calloc(argc + 1, sizeof(*argv));

    if (!argv)
        return 1;
    for (int i = 0; i < argc; i++) {
        int n = WideCharToMultiByte(CP_UTF8, 0, wargv[i], -1, NULL, 0, NULL, NULL);
        argv[i] = n > 0 ? malloc(n) : NULL;
        if (!argv[i] || !WideCharToMultiByte(CP_UTF8, 0, wargv[i], -1, argv[i], n, NULL, NULL))
            return 1;
    }
    return run_selected_tool(argc, argv);
}
#else
int main(int argc, char **argv)
{
    return run_selected_tool(argc, argv);
}
#endif
