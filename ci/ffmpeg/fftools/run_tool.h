#ifndef REMUXKIT_RUN_TOOL_H
#define REMUXKIT_RUN_TOOL_H

/* remuxkit-ffmpeg's LinkedTool must keep these values. */
enum remuxkit_tool {
    REMUXKIT_TOOL_FFMPEG  = 1,
    REMUXKIT_TOOL_FFPROBE = 2,
};

/* Runs one tool and ends the process with the tool's exit code.
 * argv[0] comes first, then the tool's own arguments. On Windows the
 * arguments are UTF-8. */
#if defined(_MSC_VER)
__declspec(noreturn)
#elif defined(__GNUC__)
__attribute__((noreturn))
#endif
void remuxkit_run_tool(int tool, int argc, char **argv);

/* Prepares the process as remuxkit_run_tool does before a tool runs.
 * remuxkit calls it in a child that runs its own code, not a tool. */
void remuxkit_prepare_process(void);

#endif
