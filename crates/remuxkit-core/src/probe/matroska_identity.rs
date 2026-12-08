use muxkit::identity::{AttachedFile, ContentEncoding, Identity, TrackEntry};

use super::SourceChapters;
use super::types::*;
use crate::backends::ffprobe;

/// Gives each track what its Matroska entry in `identity` says. Gives the
/// file the attachments mkvmerge lists, and its chapters. A track whose entry's CodecID
/// disagrees with ffprobe's codec gets nothing, since the entry may be
/// another track's. A track without a TrackNumber gets the reason
/// (`TrackCommon::unnumbered`)
pub(crate) fn attach_matroska_identity(info: &mut MediaInfo, identity: &Identity) {
    info.chapters = SourceChapters::of_matroska(identity.chapters.as_ref());
    let listed = listed_attachments(&identity.attachments);
    info.attachments = (listed.into_iter())
        .map(|file| Attachment {
            id: file.place,
            filename: file.name.clone(),
            mimetype: (file.media_type.as_deref())
                .map(|media_type| font_media_type(media_type).to_owned()),
            size: file.size,
            description: file.description.clone().filter(|d| !d.is_empty()),
            uid: file.uid,
        })
        .collect();

    for track in &mut info.tracks {
        let Some(common) = track.common_mut() else {
            continue;
        };
        let entry = match entry_of_stream(identity, common.index) {
            Ok(entry) => entry,
            Err(unnumbered) => {
                common.unnumbered = Some(unnumbered);
                continue;
            }
        };
        // ffprobe gives no stream of an entry without a CodecID
        let Some(codec_id) = entry.codec_id.as_deref() else {
            common.unnumbered = Some(Unnumbered::NoEntry);
            continue;
        };
        if !ffprobe::names_matroska_codec(codec_id, &common.codec) {
            let codec_id = codec_id.to_owned();
            common.unnumbered = Some(Unnumbered::CodecDisagrees { codec_id });
            continue;
        }

        common.codec_id = Some(codec_id.to_owned());
        common.language_ietf = entry.language_bcp47.clone();
        common.uid = entry.uid;
        common.number = entry.number;
        common.unnumbered = entry.number.is_none().then_some(Unnumbered::NoNumber);
        common.content_encoding_algorithms = compression_algorithms(entry);
        common.content_encodings = (entry.content_encodings.iter())
            .map(|encoding| TrackEncoding {
                kind: encoding.kind,
                algorithm: encoding.compression.as_ref().map_or(0, |c| c.algorithm),
            })
            .collect();
        common.block_additions = entry.max_block_addition_id.is_some_and(|max| max != 0);
        // ffprobe shows the FlagTextDescriptions of a subtitle track alone
        if let Some(set) = entry.flags.text_descriptions {
            common.text_descriptions = set;
        }
        if let Track::Video(video) = track {
            video.header = Some(track_header(entry));
        }
    }
}

/// The attachments of `files` that mkvmerge lists. It leaves out a file
/// without data or a media type. It leaves out a file whose UID an earlier
/// listed file has too
fn listed_attachments(files: &[AttachedFile]) -> Vec<&AttachedFile> {
    let mut listed: Vec<&AttachedFile> = Vec::new();
    for file in files {
        let has_data = file.size.is_some_and(|size| size > 0);
        let typed = file.media_type.as_deref().is_some_and(|t| !t.is_empty());
        let uid = file.uid.filter(|uid| *uid != 0);
        let repeated = uid.is_some() && listed.iter().any(|earlier| earlier.uid == uid);
        if has_data && typed && !repeated {
            listed.push(file);
        }
    }

    listed
}

/// `media_type` with a legacy font media type in its current name, as
/// mkvmerge names it
pub(crate) fn font_media_type(media_type: &str) -> &str {
    match media_type {
        "application/vnd.ms-opentype" | "application/x-font-otf" => "font/otf",
        "application/x-font-ttf" | "application/x-truetype-font" => "font/ttf",
        other => other,
    }
}

/// The entry of the track ffprobe gives stream `index`. ffprobe numbers the
/// entries it does not pass over, from 0. An entry whose TrackNumber an
/// earlier entry has is refused, since a number selects one track
fn entry_of_stream(identity: &Identity, index: u32) -> Result<&TrackEntry, Unnumbered> {
    let gives_stream = |entry: &&TrackEntry| {
        ffprobe::gives_matroska_stream(entry.track_type, entry.codec_id.as_deref())
    };
    let mut streams = identity.tracks.iter().filter(gives_stream);
    let entry = streams.nth(index as usize).ok_or(Unnumbered::NoEntry)?;
    let first_of_its_number = (identity.tracks.iter()).find(|e| e.number == entry.number);

    match (first_of_its_number, entry.number) {
        (Some(first), Some(number)) if !std::ptr::eq(first, entry) => {
            Err(Unnumbered::NumberRepeated { number })
        }
        _ => Ok(entry),
    }
}

/// The ContentCompAlgo of each compression of `entry`, in their order,
/// joined by commas. `None` without one
fn compression_algorithms(entry: &TrackEntry) -> Option<String> {
    let mut encodings: Vec<&ContentEncoding> = entry.content_encodings.iter().collect();
    encodings.sort_by_key(|encoding| encoding.order);
    let algorithms: Vec<String> = (encodings.iter())
        .filter_map(|encoding| encoding.compression.as_ref())
        .map(|compression| compression.algorithm.to_string())
        .collect();

    (!algorithms.is_empty()).then(|| algorithms.join(","))
}

/// What `entry` declares of its frames and its colour. A siting or a
/// coordinate the entry leaves out of a pair it holds is 0
fn track_header(entry: &TrackEntry) -> TrackHeader {
    let video = entry.video.as_ref();
    let colour = video.and_then(|video| video.colour.as_ref());
    let mastering = colour.and_then(|colour| colour.mastering);
    let pair = |x: Option<f64>, y: Option<f64>| {
        (x.is_some() || y.is_some()).then(|| (x.unwrap_or(0.0), y.unwrap_or(0.0)))
    };
    let primaries = mastering.and_then(|m| {
        let red = pair(m.primary_r_x, m.primary_r_y);
        let green = pair(m.primary_g_x, m.primary_g_y);
        let blue = pair(m.primary_b_x, m.primary_b_y);
        (red.is_some() || green.is_some() || blue.is_some())
            .then(|| [red, green, blue].map(Option::unwrap_or_default))
    });
    let siting = colour.and_then(|c| {
        let (horizontal, vertical) = (c.chroma_siting_horz, c.chroma_siting_vert);
        (horizontal.is_some() || vertical.is_some())
            .then(|| (horizontal.unwrap_or(0), vertical.unwrap_or(0)))
    });

    TrackHeader {
        default_duration: entry.default_duration.filter(|duration| *duration > 0),
        color_primaries: colour.and_then(|c| c.primaries),
        color_transfer_characteristics: colour.and_then(|c| c.transfer_characteristics),
        color_matrix_coefficients: colour.and_then(|c| c.matrix_coefficients),
        color_range: colour.and_then(|c| c.range),
        chroma_siting: siting,
        max_content_light: colour.and_then(|c| c.max_cll),
        max_frame_light: colour.and_then(|c| c.max_fall),
        min_luminance: mastering.and_then(|m| m.luminance_min),
        max_luminance: mastering.and_then(|m| m.luminance_max),
        chromaticity_coordinates: primaries,
        white_color_coordinates: mastering.and_then(|m| pair(m.white_point_x, m.white_point_y)),
    }
}

#[cfg(test)]
mod tests {
    use muxkit::id;
    use muxkit::identity::{AttachedFile, Colour, ContentCompression, MasteringMetadata, Video};

    use super::*;
    use crate::testing::{
        self, Element, cluster, matroska, probed, run_tool, simple_block, track_entry,
    };

    /// A stream of `codec_type` that ffprobe names `codec` and numbers
    /// `index`
    fn coded(codec_type: &str, codec: &str, index: u32) -> Track {
        Track::from(RawStream {
            index,
            codec_type: codec_type.to_owned(),
            codec_name: Some(codec.to_owned()),
            width: Some(64),
            height: Some(64),
            ..RawStream::default()
        })
    }

    /// The entry of a track of `track_type` and `codec_id`, numbered
    /// `number`
    fn entry(number: u64, track_type: u64, codec_id: &str) -> TrackEntry {
        TrackEntry {
            number: Some(number),
            uid: Some(100 + number),
            track_type: Some(track_type),
            codec_id: Some(codec_id.to_owned()),
            ..TrackEntry::default()
        }
    }

    fn info_of(tracks: Vec<Track>) -> MediaInfo {
        MediaInfo {
            chapters: SourceChapters::None,
            container: ContainerInfo::default(),
            tracks,
            attachments: Vec::new(),
        }
    }

    #[test]
    fn each_stream_takes_what_its_matroska_entry_says() {
        let mut info = info_of(vec![
            coded("video", "hevc", 0),
            coded("audio", "eac3", 1),
            coded("subtitle", "subrip", 2),
        ]);
        let mastering = MasteringMetadata {
            primary_r_x: Some(0.68),
            white_point_y: Some(0.329),
            luminance_min: Some(0.005),
            ..MasteringMetadata::default()
        };
        let colour = Colour {
            primaries: Some(9),
            chroma_siting_vert: Some(2),
            max_cll: Some(1000),
            mastering: Some(mastering),
            ..Colour::default()
        };
        let video = TrackEntry {
            language_bcp47: Some("en-US".to_owned()),
            default_duration: Some(41_708_333),
            video: Some(Video {
                colour: Some(colour),
                ..Video::default()
            }),
            ..entry(1, 1, "V_MPEGH/ISO/HEVC")
        };
        let zlib = ContentEncoding {
            order: 0,
            scope: 1,
            kind: 0,
            compression: Some(ContentCompression {
                algorithm: 0,
                settings: None,
            }),
        };
        // an E-AC-3 stream under A_AC3, which ffprobe names by its stream
        let audio = TrackEntry {
            language_bcp47: Some("pt-BR".to_owned()),
            content_encodings: vec![zlib],
            ..entry(3, 2, "A_AC3")
        };
        let identity = Identity {
            // ffprobe passes over an audio entry of a video codec
            tracks: vec![
                video,
                entry(2, 2, "V_MPEG4/ISO/AVC"),
                audio,
                entry(4, 17, "S_HDMV/PGS"),
            ],
            ..Identity::default()
        };
        attach_matroska_identity(&mut info, &identity);

        let Track::Video(v) = &info.tracks[0] else {
            unreachable!()
        };
        assert_eq!(v.common.codec_id.as_deref(), Some("V_MPEGH/ISO/HEVC"));
        assert_eq!(v.common.language_ietf.as_deref(), Some("en-US"));
        assert_eq!((v.common.number, v.common.uid), (Some(1), Some(101)));
        // a siting or a coordinate left out of a pair is 0
        let expected = TrackHeader {
            default_duration: Some(41_708_333),
            color_primaries: Some(9),
            chroma_siting: Some((0, 2)),
            max_content_light: Some(1000),
            min_luminance: Some(0.005),
            chromaticity_coordinates: Some([(0.68, 0.0), (0.0, 0.0), (0.0, 0.0)]),
            white_color_coordinates: Some((0.0, 0.329)),
            ..TrackHeader::default()
        };
        assert_eq!(v.header, Some(expected));

        let c = info.tracks[1].common().unwrap();
        assert_eq!(
            (c.number, c.language_ietf.as_deref()),
            (Some(3), Some("pt-BR"))
        );
        assert_eq!(c.content_encoding_algorithms.as_deref(), Some("0"));
        let c = info.tracks[2].common().unwrap();
        assert_eq!(
            c.number, None,
            "a CodecID that disagrees with ffprobe's codec"
        );
        let disagrees = Unnumbered::CodecDisagrees {
            codec_id: "S_HDMV/PGS".to_owned(),
        };
        assert_eq!(c.unnumbered, Some(disagrees));
        assert_eq!(info.tracks[0].common().unwrap().unnumbered, None);
    }

    #[test]
    fn a_number_two_entries_have_goes_to_the_first_alone() {
        let mut info = info_of(vec![
            coded("subtitle", "subrip", 0),
            coded("subtitle", "subrip", 1),
            coded("subtitle", "subrip", 2),
        ]);
        let subtitles = |number, uid| TrackEntry {
            uid: Some(uid),
            ..entry(number, 0x11, "S_TEXT/UTF8")
        };
        let identity = Identity {
            tracks: vec![subtitles(1, 11), subtitles(1, 12), subtitles(2, 13)],
            ..Identity::default()
        };
        attach_matroska_identity(&mut info, &identity);

        let taken: Vec<_> = (info.tracks.iter())
            .map(|track| track.common().map(|c| (c.number, c.uid)))
            .collect();
        let expected = [(Some(1), Some(11)), (None, None), (Some(2), Some(13))];
        assert_eq!(taken, expected.map(Some));
        let repeated = Unnumbered::NumberRepeated { number: 1 };
        assert_eq!(info.tracks[1].common().unwrap().unnumbered, Some(repeated));
    }

    /// A stream of which the file's entries hold none gets no number, and
    /// the reason. So does an entry that states no TrackNumber
    #[test]
    fn a_stream_without_an_entry_or_a_number_gets_the_reason() {
        let mut info = info_of(vec![coded("audio", "ac3", 0), coded("audio", "ac3", 1)]);
        let unnumbered = TrackEntry {
            number: None,
            ..entry(1, 2, "A_AC3")
        };
        let identity = Identity {
            tracks: vec![unnumbered],
            ..Identity::default()
        };
        attach_matroska_identity(&mut info, &identity);

        let reasons: Vec<_> = (info.tracks.iter())
            .map(|track| track.common().unwrap().unnumbered.clone())
            .collect();
        assert_eq!(
            reasons,
            [Some(Unnumbered::NoNumber), Some(Unnumbered::NoEntry)]
        );
    }

    #[test]
    fn the_file_takes_the_attachments_mkvmerge_lists() {
        let file = |place, name: &str, media_type: &str, size, uid| AttachedFile {
            place,
            uid: Some(uid),
            name: Some(name.to_owned()),
            media_type: Some(media_type.to_owned()),
            description: Some(String::new()),
            size,
        };
        let identity = Identity {
            attachments: vec![
                // no data
                file(1, "empty.ttf", "font/ttf", None, 70),
                file(2, "a.ttf", "application/x-truetype-font", Some(30), 71),
                // a UID already listed
                file(3, "again.ttf", "font/ttf", Some(30), 71),
                file(4, "cover.jpg", "image/jpeg", Some(86_513), 72),
            ],
            ..Identity::default()
        };
        let mut info = info_of(Vec::new());
        attach_matroska_identity(&mut info, &identity);

        let listed: Vec<_> = (info.attachments.iter())
            .map(|a| (a.id, a.filename.as_deref(), a.mimetype.as_deref(), a.size))
            .collect();
        assert_eq!(
            listed,
            [
                (2, Some("a.ttf"), Some("font/ttf"), Some(30)),
                (4, Some("cover.jpg"), Some("image/jpeg"), Some(86_513))
            ]
        );
        assert_eq!(
            info.attachments[1].description, None,
            "an empty description is no description"
        );
        assert_eq!(info.attachments[1].uid, Some(72));
    }

    /// Tracks of four entries. ffprobe passes over the second, an audio
    /// entry of a subtitle codec, and the third, which has no CodecID
    fn entries_ffprobe_passes_over() -> Element {
        let text = |id, value: &str| Element::Data(id, value.as_bytes().to_vec());
        let subtitles = |number, language: &str, bcp47: &str| {
            track_entry(
                number,
                100 + number,
                vec![
                    Element::uint(id::TRACK_TYPE, 0x11),
                    text(id::CODEC_ID, "S_TEXT/UTF8"),
                    text(id::LANGUAGE, language),
                    text(id::LANGUAGE_BCP47, bcp47),
                ],
            )
        };
        let mislabelled = track_entry(
            2,
            102,
            vec![
                Element::uint(id::TRACK_TYPE, 2),
                text(id::CODEC_ID, "S_TEXT/UTF8"),
            ],
        );
        let without_codec = track_entry(3, 103, vec![Element::uint(id::TRACK_TYPE, 2)]);

        Element::Master(
            id::TRACKS,
            vec![
                subtitles(1, "eng", "en"),
                mislabelled,
                without_codec,
                subtitles(4, "ger", "de"),
            ],
        )
    }

    #[test]
    fn a_stream_takes_its_entry_past_the_entries_ffprobe_passes_over() {
        let info = Element::Master(
            id::INFO,
            vec![Element::uint(id::TIMESTAMP_SCALE, 1_000_000)],
        );
        let blocks = (1..=4).map(|track| simple_block(track, 0, b"text"));
        let segment = vec![
            info,
            entries_ffprobe_passes_over(),
            cluster(0, blocks.collect()),
        ];
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("in.mkv");
        std::fs::write(&path, matroska(segment)).unwrap();

        // ffprobe gives the first and the fourth entries a stream
        let file = path.to_string_lossy();
        let args = [
            "-v",
            "error",
            "-show_entries",
            "stream=index",
            "-of",
            "csv=p=0",
            &file,
        ];
        let (streams, _) = run_tool(&testing::ffprobe(), &args);
        assert_eq!(streams.lines().collect::<Vec<_>>(), ["0", "1"]);

        let probe = probed(&path);
        let taken: Vec<_> = (probe.tracks.iter())
            .map(|track| {
                let common = track.common().unwrap();
                (common.number, common.language_ietf.as_deref())
            })
            .collect();
        assert_eq!(taken, [(Some(1), Some("en")), (Some(4), Some("de"))]);
    }

    /// A track of any kind may hold a FlagTextDescriptions (RFC 9559,
    /// 5.1.4.1.9). ffprobe shows the flag of a subtitle track alone
    #[test]
    fn a_sound_track_takes_the_text_descriptions_flag_of_its_entry() {
        let text = |id, value: &str| Element::Data(id, value.as_bytes().to_vec());
        let pcm = |number, flag: Option<u64>| {
            let sound = vec![
                Element::Data(id::SAMPLING_FREQUENCY, 48_000f64.to_be_bytes().to_vec()),
                Element::uint(id::CHANNELS, 1),
                Element::uint(id::BIT_DEPTH, 16),
            ];
            let mut rest = vec![
                Element::uint(id::TRACK_TYPE, 2),
                text(id::CODEC_ID, "A_PCM/INT/LIT"),
                Element::Master(id::AUDIO, sound),
            ];
            rest.extend(flag.map(|set| Element::uint(id::FLAG_TEXT_DESCRIPTIONS, set)));
            track_entry(number, 100 + number, rest)
        };
        let info = Element::Master(
            id::INFO,
            vec![Element::uint(id::TIMESTAMP_SCALE, 1_000_000)],
        );
        let tracks = vec![pcm(1, Some(1)), pcm(2, Some(0)), pcm(3, None)];
        let blocks = (1..=3).map(|track| simple_block(track, 0, &[0; 96]));
        let segment = vec![
            info,
            Element::Master(id::TRACKS, tracks),
            cluster(0, blocks.collect()),
        ];
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("in.mka");
        std::fs::write(&path, matroska(segment)).unwrap();

        let file = path.to_string_lossy();
        let args = [
            "-v",
            "error",
            "-show_entries",
            "stream_disposition=descriptions",
            "-of",
            "csv=p=0",
            &file,
        ];
        let (shown, _) = run_tool(&testing::ffprobe(), &args);
        assert_eq!(shown.lines().collect::<Vec<_>>(), ["0", "0", "0"]);

        let probe = probed(&path);
        let flagged: Vec<bool> = (probe.tracks.iter())
            .map(|track| track.common().unwrap().text_descriptions)
            .collect();
        assert_eq!(flagged, [true, false, false]);
    }
}
