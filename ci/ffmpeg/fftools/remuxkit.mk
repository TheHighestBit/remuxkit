# remuxkit's glue, compiled with the configured tree's own flags.
# In an ffmpeg build tree: make -f Makefile -f remuxkit/remuxkit.mk <target>

REMUXKIT_FFMPEG_GLUE  = remuxkit/ffmpeg_tool.o remuxkit/cmdutils_ffmpeg.o
REMUXKIT_FFPROBE_GLUE = remuxkit/ffprobe_tool.o remuxkit/cmdutils_ffprobe.o \
                        remuxkit/opt_common_ffprobe.o
REMUXKIT_GLUE = $(REMUXKIT_FFMPEG_GLUE) $(REMUXKIT_FFPROBE_GLUE) \
                remuxkit/run_tool.o remuxkit/tool_main.o

remuxkit-glue: $(REMUXKIT_GLUE)

$(REMUXKIT_FFMPEG_GLUE): CFLAGS += $(CFLAGS-ffmpeg)
$(REMUXKIT_FFPROBE_GLUE): CFLAGS += $(CFLAGS-ffprobe)

# A renamed main has no prototype, and ffmpeg builds with
# -Werror=missing-prototypes. MSVC has no such warning.
ifeq ($(findstring Microsoft,$(CC_IDENT)),)
$(REMUXKIT_GLUE): CFLAGS += -Wno-missing-prototypes
endif

-include $(REMUXKIT_GLUE:.o=.d)

# Prints a make variable's value, such as OBJS-ffmpeg
remuxkit-print-%:
	@echo $($*)

.PHONY: remuxkit-glue
