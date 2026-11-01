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

Each fixture holds the four documents `probe_with` gathers, produced with
the same invocations (tool versions: ffprobe 8.1, MediaInfoLib 26.05):

- `metadata.json` — `ffprobe -v error -print_format json -show_streams -show_format -show_error`
- `frames.json` — `ffprobe -v error -print_format json -select_streams v:0 -read_intervals %+#1 -show_frames -show_error`
- `identify.json` — what `matroska::identify` reads of the file's Info,
  Tracks and Attachments. `green-mile` and `pianist` are its output on
  the films. The others were written from the `mkvmerge -J` documents the
  fixtures held before (mkvmerge v100.0), so their floats are mkvmerge's
  six decimals
- `mediainfo.json` — `mediainfo --Output=JSON`
- `rpu.bin` — the first RPU NAL of the first video track, header included
  and no start code: what `dovi_tool extract-rpu --limit 1` wrote with
  `7C 01` put back in front (dovi_tool 2.3.4); the Dolby Vision sources
  only, the others have no RPU to record
