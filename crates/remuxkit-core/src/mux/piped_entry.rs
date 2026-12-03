use std::time::Duration;

use muxkit::ebml::{children, read_uint};
use muxkit::{Packet, TrackEntry, id};

/// The start code of an MPEG-1 or MPEG-2 sequence header (ISO/IEC 13818-2,
/// table 6-1)
const SEQUENCE_HEADER: [u8; 4] = [0, 0, 1, 0xB3];

/// The start code of an MPEG-2 extension (ISO/IEC 13818-2, table 6-1)
const EXTENSION: [u8; 4] = [0, 0, 1, 0xB5];

/// The extension_start_code_identifier of a sequence extension (ISO/IEC
/// 13818-2, table 6-2)
const SEQUENCE_EXTENSION_ID: u8 = 1;

/// The frame rates of frame_rate_code 1 to 8, each as frames over seconds
/// (ISO/IEC 13818-2, table 6-4)
const FRAME_RATES: [(u64, u64); 8] = [
    (24_000, 1001),
    (24, 1),
    (25, 1),
    (30_000, 1001),
    (30, 1),
    (50, 1),
    (60_000, 1001),
    (60, 1),
];

/// The CodecIDs of the pictures whose CodecPrivate holds a sequence header
/// of ISO/IEC 11172-2 or ISO/IEC 13818-2
const MPEG_VIDEO_CODEC_IDS: [&str; 2] = ["V_MPEG1", "V_MPEG2"];

/// The CodecIDs of MPEG audio. The Matroska codec mapping names no
/// CodecPrivate for them
const MPEG_AUDIO_CODEC_IDS: [&str; 3] = ["A_MPEG/L1", "A_MPEG/L2", "A_MPEG/L3"];

/// The DisplayUnit that says the display size is not known (RFC 9559,
/// 5.1.4.1.28.14)
const UNKNOWN_DISPLAY_UNIT: u64 = 4;

/// The nanoseconds of a second
const NANOS_PER_SECOND: u64 = 1_000_000_000;

fn codec_id(entry: &TrackEntry) -> String {
    let data = entry.child(id::CODEC_ID).unwrap_or_default();

    String::from_utf8_lossy(data)
        .trim_end_matches('\0')
        .to_owned()
}

/// The frame rate that the first sequence header in `bytes` names, as frames
/// over seconds. A sequence extension after the header scales the rate by
/// frame_rate_extension_n + 1 over frame_rate_extension_d + 1 (ISO/IEC
/// 13818-2, 6.3.5). `None` where `bytes` hold no header, or a header with a
/// reserved frame_rate_code
fn sequence_frame_rate(bytes: &[u8]) -> Option<(u64, u64)> {
    let at = bytes.windows(4).position(|code| code == SEQUENCE_HEADER)?;
    let header = &bytes[at + 4..];
    // twelve bits of width, twelve of height, four of the aspect ratio
    let code = usize::from(header.get(3)? & 0x0F);
    let (frames, seconds) = *FRAME_RATES.get(code.checked_sub(1)?)?;

    let mut rest = header;
    while let Some(at) = rest.windows(4).position(|code| code == EXTENSION) {
        let extension = &rest[at + 4..];
        if extension.first().map(|byte| byte >> 4) == Some(SEQUENCE_EXTENSION_ID) {
            // low_delay, two bits of frame_rate_extension_n and five of
            // frame_rate_extension_d
            let Some(byte) = extension.get(5) else {
                break;
            };
            let n = u64::from((byte >> 5) & 0x03);
            let d = u64::from(byte & 0x1F);
            return Some((frames * (n + 1), seconds * (d + 1)));
        }
        rest = extension;
    }

    Some((frames, seconds))
}

/// Sets the DefaultDuration of `entry`, a picture of MPEG-1 or MPEG-2, to a
/// frame of the rate its CodecPrivate's sequence header names. The frame is
/// cut to the nanosecond, as mkvmerge writes it. ffmpeg writes a frame of
/// the rate it guesses. It writes 40 ms for any bare stream. It wrote 29.9
/// to 32.3 ms for films at 29.97 frames a second with 3:2 pulldown flags.
/// An entry without such a header keeps the DefaultDuration it has
pub(super) fn restate_the_mpeg_video_default_duration(entry: &mut TrackEntry) {
    if !MPEG_VIDEO_CODEC_IDS.contains(&codec_id(entry).as_str()) {
        return;
    }

    if let Some((frames, seconds)) = entry.codec_private().and_then(sequence_frame_rate) {
        let nanos = NANOS_PER_SECOND * seconds / frames;
        entry.set_default_duration(Some(Duration::from_nanos(nanos)));
    }
}

/// Removes the CodecPrivate of `entry`, an entry of MPEG audio. ffmpeg
/// writes the bytes that an AVI file's format block has after its
/// WAVEFORMATEX. mkvmerge writes none
pub(super) fn leave_out_the_codec_private_of_mpeg_audio(entry: &mut TrackEntry) {
    if MPEG_AUDIO_CODEC_IDS.contains(&codec_id(entry).as_str()) {
        entry.set_codec_private(None);
    }
}

/// Removes a DisplayUnit that says the display size is not known from
/// `entry`, where the entry states no display size. ffmpeg writes one for a
/// picture whose pixels' shape the file does not state. mkvmerge writes no
/// display size for it. A reader then takes the display size to be the
/// picture's (RFC 9559, 5.1.4.1.28.10)
pub(super) fn leave_out_an_unknown_display_unit(
    entry: &mut TrackEntry,
) -> Result<(), muxkit::Error> {
    let Some(video) = entry.child(id::VIDEO) else {
        return Ok(());
    };

    let fields = children(video)?;
    let value = |id: id::Id| {
        let field = fields.iter().find(|field| field.header.id == id);
        field.and_then(|field| read_uint(field.data).ok())
    };
    let sized = value(id::DISPLAY_WIDTH).is_some() || value(id::DISPLAY_HEIGHT).is_some();
    if value(id::DISPLAY_UNIT) != Some(UNKNOWN_DISPLAY_UNIT) || sized {
        return Ok(());
    }

    let mut master = Vec::with_capacity(video.len());
    for field in fields
        .iter()
        .filter(|field| field.header.id != id::DISPLAY_UNIT)
    {
        master.extend_from_slice(field.bytes);
    }
    entry.set_child(id::VIDEO, Some(&master));

    Ok(())
}

/// `packet`, of a track whose DefaultDuration the output states in place of
/// ffmpeg's, as the output takes it. A block of ffmpeg's that states no
/// duration lasted ffmpeg's DefaultDuration. Such a packet lasts the
/// output's. A duration that a block states is written where it is not
/// what the output's DefaultDuration says
pub(super) fn last_by_the_restated_default(packet: &mut Packet<'_>) {
    if !packet.keep_duration {
        packet.duration = None;
    }

    packet.keep_duration = false;
}
