use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use bitvec_helpers::bitstream_io_writer::BitstreamIoWriter;

use super::test_streams::{HEVC_IDR, HEVC_PPS, HEVC_SPS, HEVC_TRAIL, HEVC_VPS, zlib};
use super::{ExtractError, SourceTrack, TrackExtraction, extract};
use crate::matroska::ebml::{vint_length, write_vint};
use crate::matroska::id;
use crate::testing::{
    Element, block, block_group, cluster, ffprobe, hevc_frame, hvcc, matroska, run_tool,
    simple_block,
};

/// One Matroska file made in process, and the tracks extracted from it
struct Case {
    name: &'static str,
    entries: Vec<Element>,
    clusters: Vec<Element>,
    /// Each track's number and its golden's file name. Tracks are numbered
    /// from 1 in the order of their entries, so mkvextract's id is the
    /// number less 1
    outputs: Vec<(u64, &'static str)>,
}

fn goldens() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src/matroska/extract/goldens")
}

/// `count` bytes, `seed` telling frames apart. Two zeros never follow
/// each other
fn frame(seed: u8, count: usize) -> Vec<u8> {
    (0..count)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
        .collect()
}

fn audio(rate: f64, channels: u64, bit_depth: Option<u64>) -> Element {
    let mut fields = vec![
        Element::Data(id::SAMPLING_FREQUENCY, rate.to_be_bytes().to_vec()),
        Element::uint(id::CHANNELS, channels),
    ];
    fields.extend(bit_depth.map(|bits| Element::uint(id::BIT_DEPTH, bits)));
    Element::Master(id::AUDIO, fields)
}

fn video(width: u64, height: u64) -> Element {
    Element::Master(
        id::VIDEO,
        vec![
            Element::uint(id::PIXEL_WIDTH, width),
            Element::uint(id::PIXEL_HEIGHT, height),
        ],
    )
}

/// A TrackEntry of track `number`, of `kind` 1 for video or 2 for audio
fn entry(number: u64, kind: u64, codec_id: &str, rest: Vec<Element>) -> Element {
    let mut fields = vec![
        Element::uint(id::TRACK_NUMBER, number),
        Element::uint(id::TRACK_UID, 100 + number),
        Element::uint(id::TRACK_TYPE, kind),
        Element::Data(id::CODEC_ID, codec_id.as_bytes().to_vec()),
    ];
    fields.extend(rest);
    Element::Master(id::TRACK_ENTRY, fields)
}

/// ContentEncodings of one compression of `algorithm` over `scope`
fn compressed(scope: u64, algorithm: u64, settings: &[u8]) -> Element {
    let mut compression = vec![Element::uint(id::CONTENT_COMP_ALGO, algorithm)];
    if !settings.is_empty() {
        compression.push(Element::Data(id::CONTENT_COMP_SETTINGS, settings.to_vec()));
    }
    let encoding = vec![
        Element::uint(id::CONTENT_ENCODING_SCOPE, scope),
        Element::Master(id::CONTENT_COMPRESSION, compression),
    ];
    Element::Master(
        id::CONTENT_ENCODINGS,
        vec![Element::Master(id::CONTENT_ENCODING, encoding)],
    )
}

/// The Matroska file of `case`, its ticks a millisecond
fn file(case: &Case) -> Vec<u8> {
    let info = Element::Master(
        id::INFO,
        vec![
            Element::uint(id::TIMESTAMP_SCALE, 1_000_000),
            Element::Data(id::MUXING_APP, b"test".to_vec()),
            Element::Data(id::WRITING_APP, b"test".to_vec()),
        ],
    );
    let mut segment = vec![info, Element::Master(id::TRACKS, case.entries.clone())];
    segment.extend(case.clusters.iter().cloned());
    matroska(segment)
}

/// A SimpleBlock keyframe of `track` holding `frames`, laced as `lacing`
fn laced(track: u64, timecode: i16, lacing: u8, frames: &[Vec<u8>]) -> Element {
    let mut data = vec![(frames.len() - 1) as u8];
    let last = frames.len() - 1;
    match lacing {
        0x02 => {
            for frame in &frames[..last] {
                data.extend(std::iter::repeat_n(255, frame.len() / 255));
                data.push((frame.len() % 255) as u8);
            }
        }
        0x06 => {
            let first = frames[0].len() as u64;
            write_vint(&mut data, first, vint_length(first));
            for pair in frames[..last].windows(2) {
                // a one-byte signed difference, biased by 63
                let difference = pair[1].len() as i64 - pair[0].len() as i64;
                write_vint(&mut data, (difference + 63) as u64, 1);
            }
        }
        _ => {}
    }
    data.extend(frames.concat());
    Element::Data(
        id::SIMPLE_BLOCK,
        block(track, timecode, 0x80 | lacing, &data),
    )
}

/// A SimpleBlock that is no keyframe
fn delta_block(track: u64, timecode: i16, frame: &[u8]) -> Element {
    Element::Data(id::SIMPLE_BLOCK, block(track, timecode, 0, frame))
}

/// Raw audio, PCM in both byte orders, header stripping, zlib and every
/// lacing, five tracks read at once
fn audio_case() -> Case {
    let entries = vec![
        entry(
            1,
            2,
            "A_AC3",
            vec![audio(48000.0, 6, None), compressed(1, 3, &[0x0B, 0x77])],
        ),
        entry(
            2,
            2,
            "A_DTS",
            vec![audio(48000.0, 6, None), compressed(1, 0, &[])],
        ),
        entry(3, 2, "A_PCM/INT/LIT", vec![audio(44100.0, 2, Some(16))]),
        entry(4, 2, "A_PCM/INT/BIG", vec![audio(48000.0, 1, Some(24))]),
        entry(5, 2, "A_TRUEHD", vec![audio(48000.0, 8, None)]),
    ];
    let ac3 = |seed| frame(seed, 40 + usize::from(seed));
    let first = cluster(
        0,
        vec![
            laced(1, 0, 0x02, &[ac3(1), ac3(2), frame(3, 300)]),
            simple_block(2, 0, &zlib(&frame(4, 500))),
            simple_block(3, 0, &frame(5, 400)),
            simple_block(4, 0, &frame(6, 300)),
            simple_block(5, 0, &frame(7, 77)),
            laced(1, 32, 0x06, &[ac3(8), ac3(10), ac3(9), ac3(11)]),
            simple_block(5, 1, &frame(12, 5)),
        ],
    );
    let second = cluster(
        1000,
        vec![
            laced(1, 0, 0x04, &[ac3(13), ac3(13), ac3(13)]),
            block_group(
                2,
                5,
                &zlib(&frame(14, 512)),
                vec![Element::uint(id::BLOCK_DURATION, 11)],
            ),
            simple_block(3, 10, &frame(15, 400)),
            simple_block(4, 10, &frame(16, 3)),
        ],
    );

    Case {
        name: "audio",
        entries,
        clusters: vec![first, second],
        outputs: vec![
            (1, "audio.ac3"),
            (2, "audio.dts"),
            (3, "audio-le.wav"),
            (4, "audio-be.wav"),
            (5, "audio.thd"),
        ],
    }
}

/// FLAC with zlib over its CodecPrivate and its frames
fn flac_case() -> Case {
    let mut stream_info = b"fLaC\x80\x00\x00\x22".to_vec();
    stream_info.extend(frame(20, 34));
    let codec_private = Element::Data(id::CODEC_PRIVATE, zlib(&stream_info));
    let entries = vec![entry(
        1,
        2,
        "A_FLAC",
        vec![
            codec_private,
            audio(44100.0, 2, Some(16)),
            compressed(3, 0, &[]),
        ],
    )];
    let blocks = (0..3)
        .map(|n| simple_block(1, n * 90, &zlib(&frame(21 + n as u8, 200))))
        .collect();

    Case {
        name: "flac",
        entries,
        clusters: vec![cluster(0, blocks)],
        outputs: vec![(1, "flac.flac")],
    }
}

/// AAC from an AudioSpecificConfig and from an older id
fn aac_case() -> Case {
    // LC, 48 kHz, stereo
    let lc = Element::Data(id::CODEC_PRIVATE, vec![0x11, 0x90]);
    let entries = vec![
        entry(1, 2, "A_AAC", vec![lc, audio(48000.0, 2, None)]),
        entry(2, 2, "A_AAC/MPEG2/LC/SBR", vec![audio(24000.0, 2, None)]),
    ];
    let blocks = (0..3)
        .flat_map(|n| {
            let seed = 30 + 2 * n as u8;
            [
                simple_block(1, n * 21, &frame(seed, 180 + n as usize)),
                simple_block(2, n * 21, &frame(seed + 1, 90)),
            ]
        })
        .collect();

    Case {
        name: "aac",
        entries,
        clusters: vec![cluster(0, blocks)],
        outputs: vec![(1, "aac-lc.aac"), (2, "aac-old-id.aac")],
    }
}

/// An MPEG-2 sequence header and extension, `seed` telling them apart
fn sequence_header(seed: u8) -> Vec<u8> {
    let mut header = vec![0, 0, 1, 0xB3];
    header.extend(frame(seed, 8));
    header.extend([0, 0, 1, 0xB5]);
    header.extend(frame(seed + 1, 6));
    header
}

/// A picture start code and its picture
fn picture(seed: u8) -> Vec<u8> {
    [vec![0, 0, 1, 0x00], frame(seed, 50)].concat()
}

fn mpeg2_case() -> Case {
    let entries = vec![entry(
        1,
        1,
        "V_MPEG2",
        vec![
            Element::Data(id::CODEC_PRIVATE, sequence_header(40)),
            video(720, 576),
        ],
    )];
    let group_of_pictures = vec![0, 0, 1, 0xB8, 1, 2, 3, 4];
    let own_header = [sequence_header(50), group_of_pictures.clone(), picture(52)].concat();
    let blocks = vec![
        simple_block(1, 0, &picture(41)),
        delta_block(1, 40, &picture(42)),
        simple_block(1, 80, &own_header),
        simple_block(1, 120, &[group_of_pictures, picture(53)].concat()),
        block_group(
            1,
            160,
            &picture(54),
            vec![Element::Data(id::CODEC_STATE, sequence_header(60))],
        ),
        block_group(
            1,
            200,
            &picture(55),
            vec![Element::Data(id::REFERENCE_BLOCK, vec![0xD8])],
        ),
    ];

    Case {
        name: "mpeg2",
        entries,
        clusters: vec![cluster(0, blocks)],
        outputs: vec![(1, "mpeg2.mpg")],
    }
}

fn ivf_case() -> Case {
    let entries = vec![
        entry(
            1,
            1,
            "V_VP9",
            vec![
                video(640, 360),
                Element::uint(id::DEFAULT_DURATION, 41_708_333),
            ],
        ),
        entry(2, 1, "V_AV1", vec![video(320, 240)]),
    ];
    // a temporal delimiter first, then a sequence header OBU first
    let delimited = [vec![0x12, 0x00, 0x0A, 0x02], frame(70, 30)].concat();
    let undelimited = [vec![0x0A, 0x02], frame(71, 30)].concat();
    let blocks = vec![
        simple_block(1, 0, &frame(72, 60)),
        simple_block(2, 0, &delimited),
        delta_block(1, 42, &frame(73, 20)),
        delta_block(2, 40, &undelimited),
        delta_block(1, 83, &frame(74, 20)),
        delta_block(1, 125, &frame(75, 20)),
    ];

    Case {
        name: "ivf",
        entries,
        clusters: vec![cluster(0, blocks)],
        outputs: vec![(1, "vp9.ivf"), (2, "av1.ivf")],
    }
}

/// An RBSP of what `write` writes, its stop bit and alignment after
fn rbsp(write: impl FnOnce(&mut BitstreamIoWriter) -> std::io::Result<()>) -> Vec<u8> {
    let mut w = BitstreamIoWriter::with_capacity(32);
    write(&mut w).unwrap();
    w.write_bit(true).unwrap();
    w.byte_align().unwrap();
    w.into_inner()
}

/// A Baseline SPS of 64 by 64 pixels, its frame_num in four bits
fn avc_sps() -> Vec<u8> {
    let rest = rbsp(|w| {
        w.write::<8, u8>(66)?;
        w.write::<8, u8>(0xC0)?;
        w.write::<8, u8>(30)?;
        // the id, log2_max_frame_num_minus4, pic_order_cnt_type 2, one
        // reference frame, no gaps, the width and height in macroblocks
        for value in [0, 0, 2, 1] {
            w.write_ue(value)?;
        }

        w.write_bit(false)?;
        w.write_ue(3)?;
        w.write_ue(3)?;
        // frame_mbs_only_flag, direct_8x8_inference_flag, no cropping, no VUI
        for bit in [true, true, false, false] {
            w.write_bit(bit)?;
        }

        Ok(())
    });
    [vec![0x67], rest].concat()
}

fn avc_pps() -> Vec<u8> {
    let rest = rbsp(|w| {
        // its id and its SPS's
        w.write_ue(0)?;
        w.write_ue(0)?;
        // CAVLC, no bottom field order, one slice group, one reference
        // each way, no weighting
        w.write_bit(false)?;
        w.write_bit(false)?;
        for value in [0, 0, 0] {
            w.write_ue(value)?;
        }

        w.write::<3, u8>(0)?;
        for value in [0, 0, 0] {
            w.write_se(value)?;
        }

        w.write::<3, u8>(0b010)
    });
    [vec![0x68], rest].concat()
}

/// An IDR slice whose idr_pic_id is `idr`
fn idr_slice(idr: u64) -> Vec<u8> {
    let rest = rbsp(|w| {
        // first_mb_in_slice, slice type I, the PPS
        for value in [0, 7, 0] {
            w.write_ue(value)?;
        }

        w.write::<4, u8>(0)?;
        w.write_ue(idr)?;
        w.write::<32, u32>(0xDEAD_BEEF)
    });
    [vec![0x65], rest].concat()
}

fn p_slice(frame_num: u8) -> Vec<u8> {
    let rest = rbsp(|w| {
        // first_mb_in_slice, slice type P, the PPS
        for value in [0, 5, 0] {
            w.write_ue(value)?;
        }

        w.write::<4, u8>(frame_num)?;
        w.write::<32, u32>(0xCAFE_BABE)
    });
    [vec![0x41], rest].concat()
}

fn avc_case() -> Case {
    let (sps, pps) = (avc_sps(), avc_pps());
    let mut avcc = vec![1, 66, 0xC0, 30, 0xFF, 0xE1];
    avcc.extend((sps.len() as u16).to_be_bytes());
    avcc.extend(&sps);
    avcc.push(1);
    avcc.extend((pps.len() as u16).to_be_bytes());
    avcc.extend(&pps);
    let entries = vec![entry(
        1,
        1,
        "V_MPEG4/ISO/AVC",
        vec![Element::Data(id::CODEC_PRIVATE, avcc), video(64, 64)],
    )];

    let aud: &[u8] = &[0x09, 0xF0];
    let sei: &[u8] = &[[0x06, 0x05, 0x10].as_slice(), &frame(80, 16), &[0x80]].concat();
    let units = |nals: &[&[u8]]| hevc_frame(nals);
    let (idr0, idr1, p1) = (idr_slice(0), idr_slice(1), p_slice(1));
    // an IDR slice, then a unit whose length runs past the frame
    let mut cut = units(&[&idr1]);
    cut.extend([0, 0, 3, 0xE8, 0x41]);
    let frames = [
        units(&[&idr0]),
        // the same idr_pic_id: a delimiter goes in front
        units(&[&idr0]),
        units(&[&p1]),
        units(&[&idr0]),
        // a delimiter of its own
        units(&[aud, &idr0]),
        // an SEI before the slice
        units(&[sei, &idr0]),
        units(&[&sps, &pps, &idr1]),
        units(&[&idr1]),
        // an empty unit first
        units(&[&[], &idr1]),
        cut,
    ];
    let blocks = (frames.iter().enumerate())
        .map(|(n, frame)| simple_block(1, 40 * n as i16, frame))
        .collect();

    Case {
        name: "avc",
        entries,
        clusters: vec![cluster(0, blocks)],
        outputs: vec![(1, "avc.h264")],
    }
}

/// A prefix SEI of user data, `seed` telling it apart
fn prefix_sei(seed: u8) -> Vec<u8> {
    [vec![0x4E, 0x01, 0x05, 0x11], frame(seed, 17), vec![0x80]].concat()
}

fn hevc_case() -> Case {
    let record_sei = prefix_sei(90);
    let codec_private = hvcc(&[HEVC_VPS, HEVC_SPS, HEVC_PPS, &record_sei]);
    let entries = vec![entry(
        1,
        1,
        "V_MPEGH/ISO/HEVC",
        vec![
            Element::Data(id::CODEC_PRIVATE, codec_private),
            video(64, 64),
        ],
    )];

    let aud: &[u8] = &[0x46, 0x01, 0x50];
    let suffix_sei: &[u8] = &[0x50, 0x01, 0x05, 0x02, 0xAA, 0xBB, 0x80];
    let filler: &[u8] = &[0x4C, 0x01, 0xFF, 0xFF, 0x80];
    let end_of_bitstream: &[u8] = &[0x4A, 0x01];
    let in_band_sei = prefix_sei(91);
    let cra = [&[0x2A, 0x01][..], &HEVC_IDR[2..]].concat();
    let units = |nals: &[&[u8]]| hevc_frame(nals);
    let blocks = vec![
        // before the first keyframe
        delta_block(1, 0, &units(&[aud, HEVC_TRAIL])),
        simple_block(1, 40, &units(&[aud, HEVC_IDR])),
        delta_block(1, 80, &units(&[aud, HEVC_TRAIL, suffix_sei])),
        simple_block(
            1,
            120,
            &units(&[aud, HEVC_VPS, HEVC_SPS, HEVC_PPS, &in_band_sei, HEVC_IDR]),
        ),
        delta_block(1, 160, &units(&[aud, HEVC_TRAIL, filler])),
        simple_block(1, 200, &units(&[HEVC_IDR])),
        delta_block(1, 240, &units(&[HEVC_TRAIL, end_of_bitstream])),
        block_group(1, 280, &units(&[aud, &cra]), Vec::new()),
        block_group(
            1,
            320,
            &units(&[aud, HEVC_TRAIL]),
            vec![Element::Data(id::REFERENCE_BLOCK, vec![0xD8])],
        ),
    ];

    Case {
        name: "hevc",
        entries,
        clusters: vec![cluster(0, blocks)],
        outputs: vec![(1, "hevc.hevc")],
    }
}

fn cases() -> Vec<Case> {
    vec![
        audio_case(),
        flac_case(),
        aac_case(),
        mpeg2_case(),
        ivf_case(),
        avc_case(),
        hevc_case(),
    ]
}

/// Writes `case`'s file into `dir`, and extracts each of its outputs
/// there. Returns the input's path
fn extracted(case: &Case, dir: &Path) -> Result<PathBuf, ExtractError> {
    let input = dir.join(format!("{}.mkv", case.name));
    std::fs::write(&input, file(case)).unwrap();
    let extractions: Vec<TrackExtraction> = (case.outputs.iter())
        .map(|&(number, name)| TrackExtraction {
            track: SourceTrack::from_entry(&case.entries[number as usize - 1].data()).unwrap(),
            path: dir.join(name),
        })
        .collect();
    extract(&input, &extractions, &mut |_| {}, &AtomicBool::new(false))?;

    Ok(input)
}

#[test]
fn each_framing_matches_mkvextract() {
    let dir = tempfile::tempdir().unwrap();
    for case in cases() {
        extracted(&case, dir.path()).unwrap();
        for (_, name) in &case.outputs {
            let golden = std::fs::read(goldens().join(name)).unwrap();
            let ours = std::fs::read(dir.path().join(name)).unwrap();
            assert!(
                ours == golden,
                "{name} differs from mkvextract's: {} bytes against {}",
                ours.len(),
                golden.len()
            );
        }
    }
}

/// An AAC config whose program config element names the channels gives
/// ADTS headers of channelConfiguration 0. mkvextract writes the count of
/// channels there, which the frames of a hexagonal layout do not decode by
#[test]
fn aac_with_a_program_config_element_extracts_as_ffmpeg_writes_adts() {
    let ffmpeg = crate::testing::ffmpeg();
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("hexagonal.mkv");
    let adts = dir.path().join("ffmpeg.aac");
    let ours = dir.path().join("ours.aac");
    let path = |path: &Path| path.to_str().unwrap().to_owned();
    let tone = "sine=frequency=440:sample_rate=48000:duration=1";
    run_tool(
        &ffmpeg,
        &[
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            tone,
            "-af",
            "aformat=channel_layouts=hexagonal",
            "-c:a",
            "aac",
            &path(&input),
        ],
    );
    run_tool(
        &ffmpeg,
        &[
            "-v",
            "error",
            "-i",
            &path(&input),
            "-c",
            "copy",
            "-f",
            "adts",
            &path(&adts),
        ],
    );

    let start = crate::matroska::read_track_start(&input, 1, 0).unwrap();
    let extraction = TrackExtraction {
        track: SourceTrack::from_entry(&start.entry).unwrap(),
        path: ours.clone(),
    };
    extract(&input, &[extraction], &mut |_| {}, &AtomicBool::new(false)).unwrap();
    assert!(std::fs::read(ours).unwrap() == std::fs::read(adts).unwrap());
}

/// Float PCM, which mkvextract refuses, extracts as a WAV of format tag 3
#[test]
fn float_pcm_extracts_as_a_wav_that_ffprobe_reads() {
    let samples: Vec<u8> = (0..480)
        .flat_map(|n| (n as f32 / 480.0).to_le_bytes())
        .collect();
    let case = Case {
        name: "float",
        entries: vec![entry(
            1,
            2,
            "A_PCM/FLOAT/IEEE",
            vec![audio(48000.0, 2, Some(32))],
        )],
        clusters: vec![cluster(0, vec![simple_block(1, 0, &samples)])],
        outputs: vec![(1, "float.wav")],
    };
    let dir = tempfile::tempdir().unwrap();
    extracted(&case, dir.path()).unwrap();

    let wav = dir.path().join("float.wav");
    assert_eq!(std::fs::read(&wav).unwrap()[104..], samples);
    let entries = "stream=codec_name,sample_rate,channels";
    let path = wav.to_str().unwrap();
    let args = [
        "-v",
        "error",
        "-show_entries",
        entries,
        "-of",
        "csv=p=0",
        path,
    ];
    let (probed, _) = run_tool(&ffprobe(), &args);
    assert_eq!(probed.trim(), "pcm_f32le,48000,2");
}

/// Writes the goldens with the dev `tools/` mkvextract
#[test]
#[ignore = "records the goldens with mkvextract"]
fn record_the_goldens_with_mkvextract() {
    let mkvextract = crate::testing::dev_tool("mkvextract").expect("tools/ holds mkvextract");
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(goldens()).unwrap();
    for case in cases() {
        let input = dir.path().join(format!("{}.mkv", case.name));
        std::fs::write(&input, file(&case)).unwrap();
        let mut args = vec![input.to_str().unwrap().to_owned(), "tracks".to_owned()];
        for (number, name) in &case.outputs {
            let path = goldens().join(name);
            args.push(format!("{}:{}", number - 1, path.to_str().unwrap()));
        }

        let output = std::process::Command::new(&mkvextract)
            .args(&args)
            .output()
            .unwrap();
        // 1 is a success with warnings
        assert!(
            matches!(output.status.code(), Some(0 | 1)),
            "{}: {}",
            case.name,
            String::from_utf8_lossy(&output.stdout)
        );
    }
}
