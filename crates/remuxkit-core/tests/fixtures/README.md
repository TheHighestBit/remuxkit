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
- `identify.json` — what `matroska::identify` reads of the file's Info,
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
