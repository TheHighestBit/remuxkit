//! WAV files of each form of PCM, and of AC-3, written by hand (Microsoft's
//! RIFF WAVE format, its WAVEFORMATEXTENSIBLE, and EBU Tech 3306 for
//! RF64). mkvmerge writes PCM in blocks of 40 ms counted from the track's
//! start, the last block holding what is left, with a DefaultDuration of
//! 40 ms (`src/output/p_pcm.cpp`). It names integer samples `A_PCM/INT/LIT`
//! and IEEE floats `A_PCM/FLOAT/IEEE`, and states the bits of a sample as
//! the BitDepth [measured]

use std::path::Path;
use std::time::Duration;

use muxkit::ebml::{children, read_uint};
use muxkit::{TrackEntry, id};

use super::piped_sound_tests::{
    ac3_frame_bytes, assert_counted, assert_frames, encoded_tone, frames_of, frames_of_stream,
    sound_alone_job, written,
};
use super::tests::run;

/// The format tag of integer PCM, of IEEE floats, of a header that names
/// its format by a GUID, and of AC-3
const PCM: u16 = 1;
const IEEE_FLOAT: u16 = 3;
const EXTENSIBLE: u16 = 0xFFFE;
const AC3: u16 = 0x2000;

/// The last 12 bytes of a WAVEFORMATEXTENSIBLE's SubFormat GUID. Its first
/// 4 are the format tag
const GUID_TAIL: [u8; 12] = [
    0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71,
];

/// The form of a WAV file's header
#[derive(Clone, Copy, Debug)]
enum Form {
    /// A WAVEFORMATEX of this format tag
    Plain(u16),
    /// A WAVEFORMATEXTENSIBLE whose GUID names this format tag, with this
    /// channel mask
    Extensible(u16, u32),
    /// An RF64 file, whose `ds64` chunk states the lengths, with a
    /// WAVEFORMATEX of integer PCM
    Rf64,
}

/// A chunk of RIFF: its ID, its length and its bytes, padded to an even
/// length
fn chunk(id: &[u8], body: &[u8]) -> Vec<u8> {
    let pad = vec![0; body.len() % 2];

    [id, &(body.len() as u32).to_le_bytes(), body, &pad].concat()
}

/// A WAV file of `form` at `rate`, of `channels` channels of `bits` bits,
/// that holds `data`
fn wav(path: &Path, form: Form, rate: u32, channels: u16, bits: u16, data: &[u8]) {
    let block_align = channels * bits.div_ceil(8);
    let tag = match form {
        Form::Plain(tag) => tag,
        Form::Extensible(..) => EXTENSIBLE,
        Form::Rf64 => PCM,
    };
    let mut format = Vec::new();
    format.extend(tag.to_le_bytes());
    format.extend(channels.to_le_bytes());
    format.extend(rate.to_le_bytes());
    format.extend((rate * u32::from(block_align)).to_le_bytes());
    format.extend(block_align.to_le_bytes());
    format.extend(bits.to_le_bytes());
    if let Form::Extensible(guid_tag, mask) = form {
        format.extend(22u16.to_le_bytes());
        format.extend(bits.to_le_bytes());
        format.extend(mask.to_le_bytes());
        format.extend(u32::from(guid_tag).to_le_bytes());
        format.extend(GUID_TAIL);
    }

    let file = match form {
        Form::Rf64 => {
            let mut ds64 = Vec::new();
            ds64.extend((data.len() as u64 + 72).to_le_bytes());
            ds64.extend((data.len() as u64).to_le_bytes());
            ds64.extend((data.len() as u64 / u64::from(block_align)).to_le_bytes());
            ds64.extend(0u32.to_le_bytes());
            let data = [&b"data"[..], &u32::MAX.to_le_bytes(), data].concat();
            let body = [
                &b"WAVE"[..],
                &chunk(b"ds64", &ds64),
                &chunk(b"fmt ", &format),
                &data,
            ];
            [&b"RF64"[..], &u32::MAX.to_le_bytes(), &body.concat()].concat()
        }
        _ => {
            let body = [
                &b"WAVE"[..],
                &chunk(b"fmt ", &format),
                &chunk(b"data", data),
            ];
            chunk(b"RIFF", &body.concat())
        }
    };
    std::fs::write(path, file).unwrap();
}

/// The value of the child `child` of the Audio master of `entry`
fn of_audio(entry: &TrackEntry, child: id::Id) -> Option<u64> {
    let audio = children(entry.child(id::AUDIO)?).unwrap();
    let field = audio.iter().find(|field| field.header.id == child)?;

    read_uint(field.data).ok()
}

/// Each form of PCM goes out in mkvmerge's blocks of 40 ms: `rate` / 25
/// samples of every channel, and the last block what is left. The blocks
/// end to end are the file's samples. The output names each form as
/// mkvmerge does, with the bits of its samples as the BitDepth. A mono
/// track states no Channels, which is the element's default (RFC 9559,
/// 5.1.4.1.29.3)
#[test]
fn each_form_of_a_wav_files_pcm_goes_out_in_blocks_of_40_ms() {
    let dir = tempfile::tempdir().unwrap();
    let int = &b"A_PCM/INT/LIT"[..];
    let float = &b"A_PCM/FLOAT/IEEE"[..];
    let cases = [
        ("u8", Form::Plain(PCM), 22_050, 1, 8, int),
        ("s32", Form::Extensible(PCM, 0x3), 48_000, 2, 32, int),
        ("f32", Form::Plain(IEEE_FLOAT), 44_100, 2, 32, float),
        ("f64", Form::Plain(IEEE_FLOAT), 16_000, 1, 64, float),
        ("s16-5.1", Form::Extensible(PCM, 0x3F), 48_000, 6, 16, int),
        (
            "f32-5.1",
            Form::Extensible(IEEE_FLOAT, 0x3F),
            48_000,
            6,
            32,
            float,
        ),
        ("s24-96k", Form::Extensible(PCM, 0x3), 96_000, 2, 24, int),
        ("rf64", Form::Rf64, 48_000, 2, 16, int),
    ];

    for (name, form, rate, channels, bits, codec_id) in cases {
        let block = rate as usize / 25;
        let sample_bytes = usize::from(channels * bits / 8);
        // 10 whole blocks and a last one of 300 samples
        let samples = 10 * block + 300;
        let data: Vec<u8> = (0..samples * sample_bytes).map(|n| n as u8).collect();
        let path = dir.path().join(format!("{name}.wav"));
        wav(&path, form, rate, channels, bits, &data);
        let job = sound_alone_job(path, None);

        assert_eq!(run(&job).unwrap(), Vec::<String>::new(), "{name}");

        let (entry, scale, packets) = written(&job);
        let mut lengths = vec![block * sample_bytes; 10];
        lengths.push(300 * sample_bytes);
        let given: Vec<usize> = packets.iter().map(|packet| packet.bytes.len()).collect();
        assert_eq!(given, lengths, "{name}");
        let bytes: Vec<u8> = packets
            .iter()
            .flat_map(|packet| packet.bytes.clone())
            .collect();
        assert!(
            bytes == data,
            "{name}: the blocks are not the file's samples"
        );
        assert_counted(&packets, block as u64, rate.into(), scale, Duration::ZERO);
        assert_eq!(entry.child(id::CODEC_ID), Some(codec_id), "{name}");
        assert_eq!(of_audio(&entry, id::BIT_DEPTH), Some(bits.into()), "{name}");
        let stated_channels = (channels > 1).then_some(u64::from(channels));
        assert_eq!(of_audio(&entry, id::CHANNELS), stated_channels, "{name}");
        let lasts = entry.default_duration();
        assert_eq!(lasts, Some(Duration::from_millis(40)), "{name}");
    }
}

/// A WAV file cut inside its last sample: six channels of 24 bits at 48
/// kHz, 18 bytes a sample, whose data chunk states 3,941 samples, and whose
/// file ends 7 bytes short of them. ffmpeg's stream holds the file's bytes
/// to its end. mkvmerge's last block holds what is left after the whole
/// blocks of 1,920 samples, the 11 bytes of the cut sample too, and lasts
/// its whole samples [measured, mkvmerge v100]. Here that is 100 samples
/// and 11 bytes at 80 ms, lasting 2083333 ns. Where the whole blocks take
/// every whole sample, the last block is the 11 bytes alone, at 80 ms
#[test]
fn the_last_block_of_a_wav_file_cut_inside_a_sample_keeps_the_part_of_the_sample() {
    let dir = tempfile::tempdir().unwrap();
    for (name, samples, left, lasts) in [("part", 3941, 1811, 2_083_333), ("alone", 3841, 11, 0)] {
        let data: Vec<u8> = (0..samples * 18).map(|n| (n % 251) as u8).collect();
        let path = dir.path().join(format!("{name}.wav"));
        wav(&path, Form::Plain(PCM), 48_000, 6, 24, &data);
        let file = std::fs::read(&path).unwrap();
        std::fs::write(&path, &file[..file.len() - 7]).unwrap();
        let job = sound_alone_job(path, None);

        assert_eq!(run(&job).unwrap(), Vec::<String>::new(), "{name}");

        let (_, scale, packets) = written(&job);
        let given: Vec<usize> = packets.iter().map(|packet| packet.bytes.len()).collect();
        assert_eq!(given, [1920 * 18, 1920 * 18, left], "{name}");
        let last = &packets[2];
        assert!(last.bytes == data[2 * 1920 * 18..data.len() - 7], "{name}");
        let off = last.time.as_nanos().abs_diff(80_000_000);
        assert!(off <= u128::from(scale / 2), "{name}: {:?}", last.time);
        let off = last.duration.unwrap_or_default().as_nanos().abs_diff(lasts);
        assert!(off <= u128::from(scale), "{name}: {:?}", last.duration);
    }
}

/// A WAV file of AC-3, format tag 0x2000, goes out frame by frame, as a
/// bare AC-3 file does: each block one frame of 1536 samples (ATSC A/52),
/// at its count of frames from 0. mkvmerge states one frame as the
/// DefaultDuration, 32 ms at 48 kHz [measured]
#[test]
fn a_wav_file_of_ac3_goes_out_frame_by_frame() {
    let dir = tempfile::tempdir().unwrap();
    let ac3 = encoded_tone(dir.path(), "tone.ac3", 48_000, &["-c:a", "ac3"], "ac3");
    let stream = std::fs::read(ac3).unwrap();
    let frames = frames_of_stream(&stream, ac3_frame_bytes);
    assert_eq!(frames.concat(), stream, "the stream is its frames");
    let path = dir.path().join("ac3.wav");
    // ffmpeg's muxer writes a block alignment of 3840 bytes, the most a
    // frame takes, and 16 bits [measured]
    let mut format = Vec::new();
    format.extend(AC3.to_le_bytes());
    format.extend(2u16.to_le_bytes());
    format.extend(48_000u32.to_le_bytes());
    format.extend(24_000u32.to_le_bytes());
    format.extend(3840u16.to_le_bytes());
    format.extend(16u16.to_le_bytes());
    let body = [
        &b"WAVE"[..],
        &chunk(b"fmt ", &format),
        &chunk(b"data", &stream),
    ];
    std::fs::write(&path, chunk(b"RIFF", &body.concat())).unwrap();
    let job = sound_alone_job(path, frames_of(1536, 48_000));

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    let (entry, scale, packets) = written(&job);
    assert_frames(&packets, &frames, "ac3.wav");
    assert_counted(&packets, 1536, 48_000, scale, Duration::ZERO);
    assert_eq!(entry.child(id::CODEC_ID), Some(&b"A_AC3"[..]));
    assert_eq!(entry.default_duration(), Some(Duration::from_millis(32)));
}
