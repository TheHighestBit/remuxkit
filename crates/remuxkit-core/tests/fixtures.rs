//! Replays recorded tool outputs from real files through `probe::assemble`,
//! covering the full parse -> convert -> merge pipeline against the exact
//! JSON shapes the tools produce in the wild. See `tests/fixtures/README.md`.

use remuxkit_core::probe::{
    self, DvProfile, ExtendedSurround, HdrFormat, Level6, MediaInfo, RpuInfo, SpatialAudio,
    SubtitleKind, Track, VideoTrack,
};
use remuxkit_core::testing::{fixture, fixture_doc};

fn video(info: &MediaInfo) -> &VideoTrack {
    let Track::Video(v) = &info.tracks[0] else {
        panic!("track 0 is not video")
    };
    v
}

#[test]
fn green_mile_dv_and_atmos() {
    let info = fixture("green-mile");
    assert_eq!(
        info.container.title.as_deref(),
        Some("The Green Mile (1999)")
    );
    assert_eq!(info.tracks.len(), 24);

    let v = video(&info);
    assert_eq!((v.width, v.height), (3840, 2076));
    assert_eq!(v.bit_depth, Some(10), "derived from pix_fmt");
    assert_eq!(
        v.hdr,
        HdrFormat::DolbyVision(DvProfile::P8 { compat_id: 1 })
    );

    let h = v.hdr10.expect("hdr10 metadata");
    assert_eq!((h.max_cll, h.max_fall), (Some(1114), Some(109)));
    assert_eq!(h.max_luminance, Some(4000.0));

    let bs = v.bitstream.as_ref().expect("frame analysis");
    assert!(bs.dv_rpu && !bs.hdr10plus);
    assert!(v.mismatches(&info.container).is_empty());
    assert_eq!(
        v.rpu,
        Some(RpuInfo {
            profile: 8,
            enhancement: None,
            dm_version: 1,
            active_area: Some([0, 0, 0, 0]),
            level6: Some(Level6 {
                max_display_mastering_luminance: 4000,
                min_display_mastering_luminance: 50,
                max_content_light_level: 0,
                max_frame_average_light_level: 0,
            }),
            mapped: false,
            el_units: false,
            rpus_in_access_unit: 1,
        })
    );

    // the header carries every colour element this file declares
    let header = v.header.as_ref().expect("the entry describes the track");
    assert_eq!(header.default_duration, Some(41_708_333));
    assert_eq!(
        (
            header.color_primaries,
            header.color_transfer_characteristics
        ),
        (Some(9), Some(16))
    );
    assert_eq!(header.max_content_light, Some(1114));
    assert_eq!(header.max_luminance, Some(4000.0));
    // the file stores 32-bit floats
    let white = header
        .white_color_coordinates
        .map(|(x, y)| (x as f32, y as f32));
    assert_eq!(white, Some((0.3127, 0.329)));

    let Track::Audio(a) = &info.tracks[1] else {
        panic!("track 1 is not audio")
    };
    assert_eq!(a.common.codec, "truehd");
    assert_eq!(
        a.spatial,
        SpatialAudio::Atmos {
            objects: Some(11),
            bed: Some("LFE".to_owned())
        }
    );
    assert_eq!(a.bit_depth, Some(24));
    assert_eq!(a.common.language_ietf.as_deref(), Some("en"));

    let Track::Audio(ac3) = &info.tracks[2] else {
        panic!("track 2 is not audio")
    };
    assert_eq!(ac3.bit_depth, None, "a lossy codec has none");
    assert_eq!(ac3.extended_surround, Some(ExtendedSurround::SurroundEx));
    assert_eq!(
        (ac3.dialnorm, a.dialnorm),
        (Some(-31), None),
        "TrueHD has none"
    );

    let Track::Audio(commentary) = &info.tracks[3] else {
        panic!("track 3 is not audio")
    };
    assert_eq!(
        (commentary.extended_surround, commentary.dialnorm),
        (None, Some(-31)),
        "a 2.0 Dolby Surround track"
    );
}

#[test]
fn pianist_sei_only_hdr10_is_backfilled() {
    let info = fixture("pianist");
    assert_eq!(info.tracks.len(), 38);

    let v = video(&info);
    assert_eq!(
        v.hdr,
        HdrFormat::DolbyVision(DvProfile::P8 { compat_id: 1 })
    );
    // stream-level side data carries only the DOVI record on this remux;
    // these numbers exist only as bitstream SEI and arrive via backfill
    let h = v.hdr10.expect("backfilled from SEI");
    assert_eq!((h.max_cll, h.max_fall), (Some(797), Some(114)));
    assert_eq!(h.max_luminance, Some(1000.0));
    assert!(v.mismatches(&info.container).is_empty());
    assert_eq!(
        v.rpu.map(|r| r.dm_version),
        Some(2),
        "CM v4.0, read from the RPU"
    );

    let ietf: Vec<&str> = info
        .tracks
        .iter()
        .filter_map(|t| t.common()?.language_ietf.as_deref())
        .collect();
    assert!(ietf.contains(&"pt-BR") && ietf.contains(&"pt-PT"));

    // the file and its video start at 0, and two subtitle tracks after it
    assert_eq!(info.container.start_secs, Some(0.0));
    assert_eq!(v.common.start_secs, Some(0.0));
    let late: Vec<f64> = (info.tracks.iter())
        .filter_map(|t| t.common()?.start_secs.filter(|start| *start > 0.0))
        .collect();
    assert_eq!(late, [1.084, 1.46]);
}

#[test]
fn expanse_hdr10plus_is_detected_from_frames() {
    let info = fixture("expanse-s02e01");
    assert_eq!(
        info.container.title.as_deref(),
        Some("The Expanse S02E01 Safe")
    );

    let v = video(&info);
    assert_eq!(v.hdr, HdrFormat::Hdr10Plus, "upgraded via frame SEI");
    let bs = v.bitstream.as_ref().expect("frame analysis");
    assert!(bs.hdr10plus && !bs.dv_rpu);

    let Track::Audio(a) = &info.tracks[1] else {
        panic!("track 1 is not audio")
    };
    assert_eq!(a.profile.as_deref(), Some("DTS-HD MA"));
    assert_eq!(a.bit_depth, Some(16));
    assert_eq!(a.spatial, SpatialAudio::None);
}

#[test]
fn fireflies_sdr_avc_remux() {
    let info = fixture("fireflies");
    assert_eq!(info.tracks.len(), 14);

    let v = video(&info);
    assert_eq!(v.hdr, HdrFormat::Sdr);
    assert_eq!(v.bit_depth, Some(8));
    assert!(v.hdr10.is_none());
    assert!(v.mismatches(&info.container).is_empty());

    // an SDR remux declares its frame rate and no colour
    let header = v.header.as_ref().expect("the entry describes the track");
    assert_eq!(header.default_duration, Some(41_708_333));
    assert_eq!(header.color_primaries, None);

    let Track::Audio(a) = &info.tracks[1] else {
        panic!("track 1 is not audio")
    };
    assert_eq!(a.common.codec, "flac");
    assert_eq!(a.spatial, SpatialAudio::None);

    let Track::Subtitle(s) = &info.tracks[6] else {
        panic!("track 6 is not subtitle")
    };
    assert_eq!(s.kind, SubtitleKind::Bitmap);
    assert!(s.common.forced);
}

#[test]
fn lantern_attachments_sit_beside_the_tracks() {
    let info = fixture("lantern");
    assert_eq!(
        info.tracks.len(),
        2,
        "the cover and the font are not tracks"
    );
    assert!(matches!(&info.tracks[0], Track::Video(_)));
    assert!(matches!(&info.tracks[1], Track::Audio(_)));
    // enrichment still lands right with the attachment streams filtered out
    assert_eq!(
        info.tracks[1].common().unwrap().language_ietf.as_deref(),
        Some("en")
    );

    let [cover, font] = &info.attachments[..] else {
        panic!("expected two attachments, got {:?}", info.attachments)
    };
    assert_eq!(cover.id, 1);
    assert_eq!(cover.filename.as_deref(), Some("cover.jpg"));
    assert_eq!(cover.mimetype.as_deref(), Some("image/jpeg"));
    assert_eq!(cover.size, Some(86_513));
    assert_eq!(cover.uid, Some(16_220_997_372_097_956_196));
    assert_eq!(
        cover.description, None,
        "an empty description is no description"
    );
    assert_eq!(font.id, 2);
    assert_eq!(font.filename.as_deref(), Some("lantern.ttf"));
    assert_eq!(font.mimetype.as_deref(), Some("font/ttf"));
}

#[test]
fn assembles_from_metadata_alone() {
    let info = probe::assemble(&fixture_doc("green-mile", "metadata"), &[], None, &[], &[])
        .expect("metadata alone suffices");

    let v = video(&info);
    assert!(v.bitstream.is_none());
    assert!(
        v.mismatches(&info.container).is_empty(),
        "no frame data, no verdicts"
    );
    assert!(v.header.is_none(), "no identification, no header");
    assert!(v.common.language_ietf.is_none(), "no Matroska enrichment");

    let Track::Audio(a) = &info.tracks[1] else {
        panic!("track 1 is not audio")
    };
    let atmos = SpatialAudio::Atmos {
        objects: None,
        bed: None,
    };
    assert_eq!(a.spatial, atmos, "the profile alone names Atmos");
}
