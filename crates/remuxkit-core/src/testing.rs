use std::path::{Path, PathBuf};

use crate::probe::{
    self, Attachment, AudioTrack, ColorInfo, ContainerInfo, DoviInfo, DvProfile, Enhancement,
    HdrFormat, MediaInfo, RpuInfo, SpatialAudio, SubtitleKind, SubtitleTrack, Track, TrackCommon,
    VideoTrack,
};

pub fn common(index: u32) -> TrackCommon {
    TrackCommon {
        index,
        codec: "test".to_owned(),
        codec_id: None,
        language: None,
        language_ietf: None,
        title: None,
        default: false,
        forced: false,
        hearing_impaired: false,
        visual_impaired: false,
        commentary: false,
        original: false,
        text_descriptions: false,
        duration_secs: None,
        bit_rate: None,
        size_bytes: None,
        uid: None,
        number: None,
    }
}

pub fn video(index: u32) -> Track {
    Track::Video(Box::new(VideoTrack {
        common: common(index),
        width: 1920,
        height: 1080,
        pix_fmt: None,
        bit_depth: None,
        frame_rate: None,
        color: ColorInfo::default(),
        hdr: HdrFormat::Sdr,
        hdr10: None,
        dovi: None,
        bitstream: None,
        rpu: None,
        header: None,
    }))
}

/// A profile 7 HEVC video track with its RPU, the conversion's subject
pub fn dolby_vision_7(index: u32) -> Track {
    let mut track = video(index);
    if let Track::Video(v) = &mut track {
        v.common.codec_id = Some("V_MPEGH/ISO/HEVC".to_owned());
        v.hdr = HdrFormat::DolbyVision(DvProfile::P7);
        v.dovi = Some(DoviInfo {
            profile: 7,
            level: 6,
            rpu_present: true,
            el_present: true,
            bl_present: true,
            compat_id: 0,
        });
        v.rpu = Some(RpuInfo {
            profile: 7,
            enhancement: Some(Enhancement::Fel),
            dm_version: 2,
        });
    }
    track
}

pub fn audio(index: u32) -> Track {
    Track::Audio(AudioTrack {
        common: common(index),
        channels: None,
        channel_layout: None,
        sample_rate: None,
        profile: None,
        commercial: None,
        spatial: SpatialAudio::None,
    })
}

pub fn subtitle(index: u32) -> Track {
    Track::Subtitle(SubtitleTrack {
        common: common(index),
        kind: SubtitleKind::Text,
    })
}

pub fn attachment(id: u64) -> Attachment {
    Attachment {
        id,
        filename: None,
        mimetype: None,
        size: None,
        description: None,
        uid: None,
    }
}

pub fn info(tracks: Vec<Track>) -> MediaInfo {
    MediaInfo {
        container: ContainerInfo::default(),
        tracks,
        attachments: Vec::new(),
    }
}

/// One of the recorded tool outputs under `tests/fixtures`, see its README
pub fn fixture_doc(name: &str, doc: &str) -> Vec<u8> {
    let path = fixture_path(name, &format!("{doc}.json"));
    std::fs::read(&path).unwrap_or_else(|e| panic!("reading {path}: {e}"))
}

fn fixture_path(name: &str, file: &str) -> String {
    format!(
        "{}/tests/fixtures/{name}/{file}",
        env!("CARGO_MANIFEST_DIR")
    )
}

/// A recorded fixture assembled as `probe_with` would from the live tools
pub fn fixture(name: &str) -> MediaInfo {
    // the RPU summary is recorded for the Dolby Vision sources only
    let rpu = std::fs::read(fixture_path(name, "rpu.txt")).ok();
    probe::assemble(
        &fixture_doc(name, "metadata"),
        &[Some(&fixture_doc(name, "frames"))],
        Some(&fixture_doc(name, "mkvmerge")),
        Some(&fixture_doc(name, "mediainfo")),
        &[rpu.as_deref()],
    )
    .expect("fixture assembles")
}

/// A PNG signature and IHDR chunk: all a header read looks at
pub fn png_header(width: u32, height: u32) -> Vec<u8> {
    let mut bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    bytes.extend(13u32.to_be_bytes());
    bytes.extend(b"IHDR");
    bytes.extend(width.to_be_bytes());
    bytes.extend(height.to_be_bytes());
    bytes.extend([8, 6, 0, 0, 0]); // depth, colour type, compression, filter, interlace
    bytes
}

/// A JPEG start-of-image and frame header, padded past what a format
/// sniff reads
pub fn jpeg_header(width: u16, height: u16) -> Vec<u8> {
    let mut bytes = vec![0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x11, 0x08];
    bytes.extend(height.to_be_bytes());
    bytes.extend(width.to_be_bytes());
    bytes.resize(32, 0);
    bytes
}

pub fn png_file(dir: &Path, name: &str, width: u32, height: u32) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, png_header(width, height)).unwrap();
    path
}

pub fn jpeg_file(dir: &Path, name: &str, width: u16, height: u16) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, jpeg_header(width, height)).unwrap();
    path
}
