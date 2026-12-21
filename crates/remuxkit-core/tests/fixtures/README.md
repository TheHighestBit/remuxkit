# Probe fixtures

Raw tool outputs captured from real files, replayed through
`probe::assemble` by `testing::fixture` (the `test-util` feature), which
`tests/fixtures.rs`, the plan and args snapshots and the CLI crate's
snapshot tests share.

| fixture          | source                                  | exercises                                                        |
| ---------------- | --------------------------------------- | ---------------------------------------------------------------- |
| `green-mile`     | UHD BD x265 encode                      | DV P8.1, stream-level HDR10 metadata, TrueHD Atmos, PGS subs     |
| `pianist`        | UHD BD HYBRID remux                     | SEI-only HDR10 (backfill path), DV P8.1, pt-BR/pt-PT IETF tags   |
| `expanse-s02e01` | 2160p WEB-DL                            | HDR10+ detection from frame SEI, DTS-HD MA, SRT subs             |
| `fireflies`      | 1080p BD AVC remux                      | SDR baseline, FLAC audio, forced PGS subs                        |
| `lantern`        | crafted, not captured                   | attachments: a cover + a font beside two real tracks             |
| `transformers`   | UHD BD remux, a 12 s cut                | DV P7 FEL with its RPU, the transform's source; TrueHD Atmos     |

Each fixture holds what `probe_with` gathers, produced with the same
invocations (ffprobe 8.1):

- `metadata.json` — `ffprobe -v error -print_format json -show_streams -show_format -show_error`
- `frames.json` — `ffprobe -v error -print_format json -select_streams v:0 -read_intervals %+#1 -show_frames -show_error`
- `identify.json` — what `muxkit::identify` reads of the file's Info,
  Tracks and Attachments. `green-mile` and `pianist` are its output on
  the films. The others were written from the `mkvmerge -J` documents the
  fixtures held before (mkvmerge v100.0), so their floats are mkvmerge's
  six decimals
- `rpu.bin` — the first RPU NAL of the first video track, header included
  and no start code: what `dovi_tool extract-rpu --limit 1` wrote with
  `7C 01` put back in front (dovi_tool 2.3.4); the Dolby Vision sources
  only, the others have no RPU to record
- `audio-N.bin` — the first frames of the `N`th audio track, end to end
  with no container, cut to what `probe::audio_facts` reads: one AC-3
  frame, the first TrueHD unit with a major sync, two DTS frames. Only
  AC-3, E-AC-3, TrueHD and DTS tracks have them. `expanse-s02e01` and
  `transformers` have none

## Audio facts

`audio-facts/` holds the first frames of more real audio tracks, as
`audio-N.bin` does. The expected values of these and of the probe
fixtures' `audio-N.bin` are what MediaInfo 26.05 gave for the whole
track.

| fixture               | frames                    | expected                                 |
| --------------------- | ------------------------- | ---------------------------------------- |
| `ac3-stereo.bin`      | one AC-3 2.0 frame        | Dolby Surround, dialnorm -27             |
| `eac3-5.1.bin`        | one E-AC-3 5.1 frame      | dialnorm -29                             |
| `eac3-joc.bin`        | one E-AC-3 JOC frame      | Atmos, 15 objects, bed LFE, dialnorm -22 |
| `dts-es.bin`          | one DTS core frame        | DTS-ES (ES Matrix)                       |

The probe fixtures' audio:

| file                     | frames                    | expected                        |
| ------------------------ | ------------------------- | ------------------------------- |
| `green-mile/audio-0.bin` | the first major sync unit | Atmos, 11 objects, bed LFE      |
| `green-mile/audio-1.bin` | one AC-3 5.1 frame        | Dolby Surround EX, dialnorm -31 |
| `green-mile/audio-2.bin` | one AC-3 2.0 frame        | Dolby Surround, dialnorm -31    |
| `pianist/audio-0.bin`    | two DTS-HD MA frames      | no ES, no DTS:X                 |

## Piped sound

`piped-sound/` holds files of sound alone for the tests of ffmpeg's pipe
(`src/mux/piped_sound_tests.rs`, `tests/remux_e2e.rs`): a tone in each
codec the linked ffmpeg has no encoder for. Each was made with the full
ffmpeg n8.1.2 of `tools/reference-ffmpeg`:

| file        | command                                                                                                                                  |
| ----------- | ---------------------------------------------------------------------------------------------------------------------------------------- |
| `tone.dts`  | `ffmpeg -f lavfi -i sine=frequency=440:sample_rate=48000:duration=0.5 -ac 2 -c:a dca -strict -2 -b:a 384k -f dts tone.dts`               |
| `tone.thd`  | `ffmpeg -f lavfi -i sine=frequency=440:sample_rate=48000:duration=0.5 -ac 2 -c:a truehd -strict -2 -f truehd tone.thd`                   |
| `tone.mlp`  | `ffmpeg -f lavfi -i sine=frequency=440:sample_rate=48000:duration=0.5 -ac 2 -c:a mlp -strict -2 -f mlp tone.mlp`                         |
| `tone.mp3`  | `ffmpeg -f lavfi -i sine=frequency=440:sample_rate=44100:duration=1 -ac 1 -c:a libmp3lame -b:a 64k -write_xing 0 -id3v2_version 0 -f mp3 tone.mp3` |
| `tone.mp2`  | `ffmpeg -f lavfi -i sine=frequency=440:sample_rate=44100:duration=1 -ac 1 -c:a mp2 -b:a 64k -f mp2 tone.mp2`                              |
| `tone.tta`  | `ffmpeg -f lavfi -i sine=frequency=440:sample_rate=24000:duration=3 -ac 1 -c:a tta -f tta tone.tta`                                       |
| `tone.caf`  | `ffmpeg -f lavfi -i sine=frequency=440:sample_rate=44100:duration=1 -ac 1 -c:a alac -f caf tone.caf`                                      |
| `tone.wv`   | `ffmpeg -f lavfi -i sine=frequency=440:sample_rate=44100:duration=1 -ac 1 -c:a wavpack -frame_size 4000 -f wv tone.wv`                    |
| `tone-22050.mp3` | `ffmpeg -f lavfi -i sine=frequency=440:sample_rate=22050:duration=1 -ac 1 -c:a libmp3lame -b:a 32k -write_xing 0 -id3v2_version 0 -f mp3 tone-22050.mp3`: MPEG-2 Layer III, 576 samples a frame |
| `tone-22050.wv`  | `ffmpeg -f lavfi -i sine=frequency=440:sample_rate=22050:duration=1.4 -ac 1 -c:a wavpack -frame_size 15384 -f wv tone-22050.wv`: blocks of 15,384 samples, whose start and length round to another tick of the output when the nanoseconds are cut down |
| `tone-44100.dts` | `ffmpeg -f lavfi -i sine=frequency=440:sample_rate=44100:duration=1.5 -ac 1 -c:a dca -strict -2 -b:a 192k -f dts tone-44100.dts`: 130 frames of 512 samples at 44.1 kHz, which last no whole number of ticks of 90 kHz |

## Piped pictures

`piped-pictures/` holds small synthetic files of the kinds that ffmpeg's
pipe carries into the muxer and that the bundle cannot write. The mux tests
read them. Each was made with a full build of ffmpeg n8.1.2 (`ffmpeg
-hide_banner -v error -y -bitexact` ahead of each command below).

| fixture              | what it is                                                                                 | command |
| -------------------- | ------------------------------------------------------------------------------------------ | ------- |
| `program-stream.vob` | a second of MPEG-2 with B frames, AC-3 and MP2, the sound 210 ms ahead of the picture      | `-f lavfi -i testsrc2=size=64x48:rate=25 -f lavfi -i sine=frequency=440:sample_rate=48000 -f lavfi -i sine=frequency=440:sample_rate=48000 -map 0 -map 1 -map 2 -t 1 -c:v mpeg2video -bf 2 -g 12 -vf setpts=PTS+0.2/TB -c:a:0 ac3 -b:a:0 64k -c:a:1 mp2 -b:a:1 64k -ac 1 -f vob program-stream.vob` |
| `mpeg1-mp2.mpg`      | a second of MPEG-1 with B frames, and MP2, in a program stream of MPEG-2's form            | `-f lavfi -i testsrc2=size=64x48:rate=25 -f lavfi -i sine=frequency=440:sample_rate=48000 -t 1 -c:v mpeg1video -bf 2 -g 12 -c:a mp2 -b:a 64k -ac 1 -f vob mpeg1-mp2.mpg` |
| `pulldown.m2v`       | 13 frames of bare MPEG-2 film with B frames, flagged for 3:2 pulldown at 30000/1001        | `-f lavfi -i testsrc2=size=64x48:rate=24000/1001 -frames:v 13 -c:v mpeg2video -bf 2 -g 12 -f mpeg2video film.m2v`, then by hand: frame_rate_code 4 in the sequence header, progressive_sequence 0 in the sequence extension, and in each picture coding extension progressive_frame 1, chroma_420_type 1, and top_field_first and repeat_first_field by the picture's place in the order shown: (1,1) (0,0) (0,1) (1,0) |
| `h264-aac.flv`       | a second of H.264 with B frames, and AAC                                                   | `-f lavfi -i testsrc2=size=64x48:rate=25 -f lavfi -i sine=frequency=440:sample_rate=44100 -t 1 -c:v libx264 -preset ultrafast -bf 2 -g 12 -c:a aac -b:a 32k -ac 1 -f flv h264-aac.flv` |
| `sorenson-mp3.flv`   | a second of Sorenson H.263 and MP3                                                         | `-f lavfi -i testsrc2=size=64x48:rate=25 -f lavfi -i sine=frequency=440:sample_rate=44100 -t 1 -c:v flv -g 12 -c:a libmp3lame -b:a 32k -ac 1 -f flv sorenson-mp3.flv` |
| `h264-mp3.avi`       | a second of H.264 without B frames, and MP3                                                | `-f lavfi -i testsrc2=size=64x48:rate=25 -f lavfi -i sine=frequency=440:sample_rate=44100 -t 1 -c:v libx264 -preset ultrafast -bf 0 -g 12 -c:a libmp3lame -b:a 32k -ac 1 -f avi h264-mp3.avi` |
| `h264-joined.avi`    | three seconds of H.264 without B frames joined to a second with them. ffprobe prints `has_b_frames` 0. Its first B slice is in its 78th packet, as `-bsf:v trace_headers` reads it | `-f lavfi -i testsrc2=size=64x48:rate=25 -t 3 -c:v libx264 -preset fast -bf 0 -g 12 -f avi a.avi`, then `-f lavfi -i testsrc2=size=64x48:rate=25 -t 1 -c:v libx264 -preset fast -bf 2 -g 12 -f avi b.avi`, then `-f concat -i list.txt -c copy -f avi h264-joined.avi`, where `list.txt` holds the lines `file 'a.avi'` and `file 'b.avi'` |
| `open-gop.m2v`       | 25 frames of bare MPEG-2 at 25 Hz with B frames, in groups of 12 whose second and third are open | `-f lavfi -i testsrc2=size=64x48:rate=25 -frames:v 25 -c:v mpeg2video -bf 2 -g 12 -f mpeg2video open-gop.m2v` |
| `mpeg1.m1v`          | 25 frames of bare MPEG-1 at 25 Hz with B frames                                             | `-f lavfi -i testsrc2=size=64x48:rate=25 -frames:v 25 -c:v mpeg1video -bf 2 -g 12 -f mpeg1video mpeg1.m1v` |

## Dolby Vision clips

`dolby-vision/` holds two clips, and what dovi_tool 2.3.4 and hdr10plus_tool
1.7.2 write of them. The tests of `src/dovi/reference_tests.rs` hold
remuxkit's files to the tools' byte for byte. `src/dovi/display_order.rs` and
`tests/remux_e2e.rs` read the clips too. Each clip has 96 frames at
24000/1001 of a generated picture of 256 by 144. The metadata in it comes
from a real clip, a frame's for each frame, and has two scene cuts.

| clip                | what it is                                                                        |
| ------------------- | --------------------------------------------------------------------------------- |
| `p7-fel.mkv`        | profile 7 with a FEL of 128 by 72, CM v2.9, closed GOPs of 24                      |
| `p81-hdr10plus.mkv` | profile 8.1 with HDR10+ profile B, CM v4.0 with L2 trims and L9, open GOPs of 24   |

The files beside a clip start with its name. This writes them again, with
both tools in `tools/`:

```
cargo test -p remuxkit-core --lib record_the_goldens_with_dovi_tool -- --ignored
```

To run the same tests on a film, with the tools in `tools/`, set
`REMUXKIT_DV_CLIP` to a Matroska file of profile 7, or
`REMUXKIT_DV_HDR10PLUS_CLIP` to one with Dolby Vision in a single layer and
HDR10+.

The clips were made as follows, with the linked ffmpeg 9.1 and mkvmerge
v100. `fel.bin` holds the RPUs of 96 frames of a profile 7 FEL clip.
`mel.p81.bin` holds those of 96 frames of a profile 7 MEL clip, at 8.1, and
`hdr10plus.json` the HDR10+ metadata of the same frames.

```
X265="keyint=24:min-keyint=24:bframes=3:b-adapt=0:scenecut=0:crf=51:colorprim=bt2020:transfer=smpte2084:colormatrix=bt2020nc:range=limited:master-display=G(13250,34500)B(7500,3000)R(34000,16000)WP(15635,16450)L(10000000,50):max-cll=1000,400:hdr10-opt=1"
encode() { ffmpeg -f lavfi -i testsrc2=size=$2:rate=24000/1001 -frames:v 96 -pix_fmt yuv420p10le -c:v libx265 -preset ultrafast -x265-params "$X265:open-gop=$3" -f hevc $1; }

encode bl.hevc 256x144 0
encode el.hevc 128x72 0
dovi_tool inject-rpu -i el.hevc --rpu-in fel.bin -o el-rpu.hevc
dovi_tool mux --bl bl.hevc --el el-rpu.hevc -o p7.hevc
mkvmerge -o p7-fel.mkv --default-duration 0:24000/1001p p7.hevc

encode open.hevc 256x144 1
hdr10plus_tool inject -i open.hevc -j hdr10plus.json -o plus.hevc
dovi_tool inject-rpu -i plus.hevc --rpu-in mel.p81.bin -o p81.hevc
mkvmerge -o p81-hdr10plus.mkv --default-duration 0:24000/1001p p81.hevc
```

## Bare H.264

`bare-h264/` holds bare H.264 streams, which the linked ffmpeg has no
encoder for, for the tests of remuxkit's framer
(`src/mux/h264_stream_tests.rs`, `tests/remux_e2e.rs`). Each holds 64 by
48 pixels of two seconds, and was made with libx264 in the full ffmpeg
n8.1.2 of `tools/reference-ffmpeg` (`ffmpeg -hide_banner -v error -y`
ahead of each command below). The values the tests hold of each stream's
output are those of mkvmerge v100.

| fixture                      | what it is                                                                 | command |
| ---------------------------- | -------------------------------------------------------------------------- | ------- |
| `b-pyramid.h264`             | B pictures with a pyramid, closed GOPs of 24, at 24000/1001, of the High profile | `-f lavfi -i testsrc2=size=64x48:rate=24000/1001:duration=2 -c:v libx264 -bitexact -x264-params keyint=24:min-keyint=24:scenecut=0:bframes=3:b-pyramid=normal -profile:v high -f h264 b-pyramid.h264` |
| `open-gop.h264`              | open GOPs of 12, whose keyframes after the first are I pictures that follow a recovery point | `-f lavfi -i testsrc2=size=64x48:rate=24000/1001:duration=2 -c:v libx264 -bitexact -x264-params keyint=12:min-keyint=12:scenecut=0:bframes=3:open-gop=1 -f h264 open-gop.h264` |
| `no-b-pictures.h264`         | no B pictures, which libx264 writes with a picture order count of type 2, at 25, of the Main profile | `-f lavfi -i testsrc2=size=64x48:rate=25:duration=2 -c:v libx264 -bitexact -x264-params keyint=25:min-keyint=25:scenecut=0:bframes=0 -profile:v main -f h264 no-b-pictures.h264` |
| `mbaff.h264`                 | interlaced: frames of macroblock pairs (MBAFF), frame_mbs_only_flag 0, at 25 | `-f lavfi -i testsrc2=size=64x48:rate=25:duration=2 -c:v libx264 -bitexact -x264-params keyint=25:min-keyint=25:scenecut=0:bframes=2:interlaced=1:tff=1 -f h264 mbaff.h264` |
| `delimiters-and-slices.h264` | access unit delimiters, and four slices of three macroblocks a picture, at 25 | `-f lavfi -i testsrc2=size=64x48:rate=25:duration=2 -c:v libx264 -bitexact -x264-params keyint=25:min-keyint=25:scenecut=0:bframes=2:aud=1:slice-max-mbs=3 -f h264 delimiters-and-slices.h264` |

## Piped Ogg

`piped-ogg/` holds Vorbis in Ogg, which the linked ffmpeg has no encoder
for, for the tests of ffmpeg's pipe (`src/mux/vorbis_times_tests.rs`,
`src/mux/piped_ogg_tests.rs`, `tests/remux_e2e.rs`). It was made with the
full ffmpeg n8.1.2 of `tools/reference-ffmpeg`:

| fixture      | what it is | command |
| ------------ | ---------- | ------- |
| `clicks.ogg` | a second of 10 ms clicks each 250 ms, mono at 44.1 kHz, on pages of 100 ms: blocks of 256 and 2048 samples, a short one first and at each click | `ffmpeg -f lavfi -i "aevalsrc='if(lt(mod(t,0.25),0.01),sin(2*PI*900*t),0)':d=1:s=44100" -c:a libvorbis -page_duration 100000 -fflags +bitexact -flags:a +bitexact -map_metadata -1 clicks.ogg` |

## MP4 codecs

`mp4-codecs/` holds small synthetic QuickTime and 3GP files of codecs that
the linked ffmpeg has no encoder of. The entry tests read them
(`src/mp4/entry_codecs_tests.rs`), and so do the mux tests
(`src/mux/mp4_codecs_tests.rs`). Each was made with the full ffmpeg
n8.1.2 of `tools/reference-ffmpeg` (`ffmpeg -hide_banner -v error -y
-bitexact` ahead of each command below):

| fixture        | what it is | command |
| -------------- | ---------- | ------- |
| `prores.mov`   | three frames of ProRes 422 Proxy (`apco`) at 64 by 48 | `-f lavfi -i testsrc2=size=64x48:rate=24 -frames:v 3 -c:v prores_ks -profile:v 0 -f mov prores.mov` |
| `dnxhr.mov`    | three frames of DNxHR LB (`AVdh`) at 256 by 120, the encoder's smallest size | `-f lavfi -i testsrc2=size=256x120:rate=24 -frames:v 3 -c:v dnxhd -profile:v dnxhr_lb -pix_fmt yuv422p -f mov dnxhr.mov` |
| `h263-amr.3gp` | a quarter of a second of H.263 (`s263`) at 128 by 96 with a keyframe each three frames, and AMR-NB (`samr`) at 8 kHz, whose edit list starts it 50 samples in | `-f lavfi -i testsrc2=size=128x96:rate=24 -f lavfi -i sine=frequency=440:sample_rate=8000 -t 0.25 -c:v h263 -g 3 -c:a libopencore_amrnb -b:a 12.2k -ac 1 -f 3gp h263-amr.3gp` |
