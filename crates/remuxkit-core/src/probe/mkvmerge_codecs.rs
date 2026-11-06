use crate::mp4::{self, FourCc, esds_object_type};

/// Whether mkvmerge has a packetizer of its own for the audio of a sample
/// entry of `entry_type`. mkvmerge matches the type in any case against
/// its table of codecs (`codec.cpp:61`, `156-175`). mkvmerge packetizes
/// AAC, MP2, MP3, PCM, AC-3, ALAC, DTS, FLAC, Opus and Vorbis
/// (`r_qtmp4.cpp:2128-2159`). An `mp4a` entry goes by its object type
/// first, then as AAC
pub(super) fn mkvmerge_packetizes_audio(entry_type: FourCc) -> bool {
    let [a, b, c, d] = entry_type.0.map(|byte| byte.to_ascii_lowercase());
    let whole = [
        b"mp4a", b"raac", b"racp", b"lame", b"mpga", b"ac-3", b"sac3", b"eac3", b"ec-3", b"dnet",
        b"alac", b"flac", b"opus", b"vor1", b"vorb",
    ];
    let any_last = [b"aac", b"mp2", b"mp3", b"ac3"];

    whole.contains(&&[a, b, c, d])
        || any_last.contains(&&[a, b, c])
        || mkvmerge_pcm_type(entry_type)
        || matches!([a, b, c, d], [b'.', b'm', b'p', b'1' | b'2' | b'3'])
        || ([a, b, c] == *b"dts" && (d.is_ascii_whitespace() || b"bcehl".contains(&d)))
        || ([a, b, c] == *b"a52" && (d.is_ascii_whitespace() || d == b'b'))
}

/// Whether mkvmerge has a packetizer of its own for the video of `track`.
/// mkvmerge packetizes MPEG-1 and MPEG-2, MPEG-4 part 2, AVC, HEVC, AV1,
/// Sorenson Video 1, ProRes, VP8 and VP9. mkvmerge passes any other video
/// through as `V_QUICKTIME` (`r_qtmp4.cpp:2094-2123`).
///
/// mkvmerge takes the codec of an `esds` object type first, then the codec
/// of the entry's type (`r_qtmp4.cpp:3883-3889`). mkvmerge reads an `esds`
/// in an entry of `mp4v` or `xvid`, and of AVC, HEVC or AV1
/// (`r_qtmp4.cpp:3362-3399`). An object type mkvmerge does not know leaves
/// the entry's type to decide (`codec.cpp:341-359`)
pub(super) fn mkvmerge_packetizes_video(track: &mp4::Track) -> bool {
    let entry = &track.entry;
    let [a, b, c, d] = entry.fourcc.0.map(|byte| byte.to_ascii_lowercase());
    let reads_esds =
        mkvmerge_avc_hevc_or_av1_type(entry.fourcc) || matches!(&[a, b, c, d], b"mp4v" | b"xvid");
    let by_object_type = (reads_esds.then(|| esds_object_type(entry)))
        .flatten()
        .and_then(mkvmerge_packetizes_object_type);

    by_object_type.unwrap_or_else(|| mkvmerge_packetizes_video_type(entry.fourcc))
}

/// Whether mkvmerge's table of codecs gives a sample entry of `entry_type`
/// a video codec it packetizes. mkvmerge matches the type in any case
/// (`codec.cpp:61`, `136-155`). It matches `VP80`, `VP90` and `vp09`
/// exactly first (`codec.cpp:293-301`)
fn mkvmerge_packetizes_video_type(entry_type: FourCc) -> bool {
    let [a, b, c, d] = entry_type.0.map(|byte| byte.to_ascii_lowercase());
    let whole = [
        b"mpeg", b"mpg1", b"mpg2", b"mpgv", b"mp1v", b"mp2v", b"h262", b"3iv2", b"xvid", b"xvix",
        b"divx", b"dx50", b"fmp4", b"mp4v", b"apch", b"apcn", b"apcs", b"apco", b"ap4h", b"svqi",
        b"svq1",
    ];
    let any_last = [b"m1v", b"m2v"];
    let vpx = matches!([a, b, c], [b'v', b'p', b'8' | b'9']) && d.is_ascii_digit();

    mkvmerge_avc_hevc_or_av1_type(entry_type)
        || whole.contains(&&[a, b, c, d])
        || any_last.contains(&&[a, b, c])
        || vpx
        || &entry_type.0 == b"vp09"
}

/// Whether mkvmerge's table of codecs gives a sample entry of `entry_type`
/// AVC, HEVC or AV1 (`codec.cpp:136-141`)
fn mkvmerge_avc_hevc_or_av1_type(entry_type: FourCc) -> bool {
    let [a, b, c, d] = entry_type.0.map(|byte| byte.to_ascii_lowercase());
    let whole = [
        b"av01", b"h264", b"x264", b"hevc", b"hvc1", b"hev1", b"h265", b"x265", b"dvh1", b"dvhe",
    ];

    whole.contains(&&[a, b, c, d]) || [a, b, c] == *b"avc"
}

/// Whether mkvmerge packetizes the video of an `esds` object type: MPEG-4
/// part 2, MPEG-2 and MPEG-1 video. `false` for an audio or a VobSub
/// object type. `None` for one mkvmerge does not know (`codec.cpp:341-359`)
fn mkvmerge_packetizes_object_type(object_type: u8) -> Option<bool> {
    match object_type {
        0x20 | 0x60..=0x65 | 0x6A => Some(true),
        0x40 | 0x66..=0x69 | 0x6B | 0xA9 | 0xDD | 0xE0 => Some(false),
        _ => None,
    }
}

/// Whether mkvmerge reads `track` as PCM: sound of a sample entry of
/// `twos`, `sowt`, `raw `, `lpcm` or `in24`
pub(super) fn mkvmerge_reads_as_pcm(track: &mp4::Track) -> bool {
    &track.handler.0 == b"soun" && mkvmerge_pcm_type(track.entry.fourcc)
}

/// Whether mkvmerge takes a sample entry of `entry_type` for PCM. mkvmerge
/// matches the type in any case (`codec.cpp:61`, `168`)
pub(super) fn mkvmerge_pcm_type(entry_type: FourCc) -> bool {
    let [a, b, c, d] = entry_type.0.map(|byte| byte.to_ascii_lowercase());

    matches!(&[a, b, c, d], b"twos" | b"sowt" | b"lpcm" | b"in24") || [a, b, c] == *b"raw"
}
