use muxkit::copy::Copier;

use super::convert::Summary;
use super::converting::Converting;
use super::inject::Injection;
use super::{Conversion, Failure};

/// The conversions of a Matroska copy, one per converted track. The copy
/// hands out the blocks of those tracks, and takes their new frames back
pub(crate) struct Conversions<'a> {
    tracks: Vec<Track<'a>>,
}

/// A converted track
struct Track<'a> {
    number: u64,
    conversion: &'a Conversion,
    /// The metadata files the pass writes
    injection: Option<Injection>,
    converting: Option<Converting>,
    /// How many of the track's blocks the pass has been given
    blocks: u64,
}

impl<'a> Conversions<'a> {
    /// Reads the metadata files each of `conversions` writes into its
    /// track. Each conversion names its track and has no output. A copy
    /// reads the files before it creates its output, since a file may not
    /// match
    pub(crate) fn read(conversions: &'a [Conversion]) -> Result<Conversions<'a>, Failure> {
        let mut tracks = Vec::new();
        for conversion in conversions {
            let number = conversion.track.ok_or_else(|| {
                Failure::Stream("a conversion of the copy names no track".to_owned())
            })?;
            let injection = conversion.read_injection()?;
            tracks.push(Track {
                number,
                conversion,
                injection,
                converting: None,
                blocks: 0,
            });
        }

        Ok(Conversions { tracks })
    }

    /// Converts each block `copier` has to hand out in the clusters it has
    /// read. The copier takes each new frame back once the track's pass
    /// has written it
    pub(crate) fn convert_blocks(&mut self, copier: &mut Copier) -> Result<(), Failure> {
        while let Some(block) = copier.next_block()? {
            let number = block.track;
            let track = (self.tracks.iter_mut())
                .find(|track| track.number == number)
                .ok_or_else(|| {
                    Failure::Stream(format!("track {number} is rewritten without a conversion"))
                })?;

            let converting = match &mut track.converting {
                Some(converting) => converting,
                none => {
                    let injection = track.injection.take();
                    let (codec_id, codec_private) = (block.codec_id, block.codec_private);
                    let named = number.to_string();
                    let begun = Converting::begin(
                        track.conversion,
                        injection,
                        &named,
                        codec_id,
                        codec_private,
                    )?;
                    none.insert(begun)
                }
            };

            converting.frame(block.decoded, block.timestamp, block.frame)?;
            track.blocks += 1;
            for (decoded, frame) in converting.take() {
                copier.replace(number, decoded, frame)?;
            }
        }

        Ok(())
    }

    /// Ends each pass, and gives `copier` the frames the pass still held.
    /// Returns the warnings of the passes, in the order of the
    /// conversions. A converted track without a block fails
    pub(crate) fn finish(self, copier: &mut Copier) -> Result<Vec<String>, Failure> {
        let mut warnings = Vec::new();
        for (conversion, summary) in self.end_passes(copier)? {
            warnings.extend(conversion.warnings_of_ended_pass(&summary)?);
        }

        Ok(warnings)
    }

    /// Ends each pass, and gives `copier` the frames the pass still held.
    /// Returns what each pass counted, in the order of the conversions. A
    /// converted track without a block fails
    fn end_passes(self, copier: &mut Copier) -> Result<Vec<(&'a Conversion, Summary)>, Failure> {
        let mut ended = Vec::new();
        for track in self.tracks {
            let Some(converting) = track.converting else {
                return Err(Failure::Stream(format!(
                    "track {} has no block to convert",
                    track.number
                )));
            };

            let (summary, mut frames) = converting.finish()?;
            for (decoded, frame) in frames.take() {
                copier.replace(track.number, decoded, frame)?;
            }

            ended.push((track.conversion, summary));
        }

        Ok(ended)
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::fs::File;
    use std::io::BufReader;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

    use matroska_demuxer::MatroskaFile;
    use muxkit::copy::CopyEdits;
    use muxkit::{CodecPrivateEdit, FrameBuf, KeptTrack, MappingEdits, OutputTrack, check, id};

    use super::super::matroska::units;
    use super::super::{Nal, StreamFormat, Unit, convert};
    use super::*;
    use crate::copy::{self, Rewrite};
    use crate::spec::{DolbyVision, DvTarget};
    use crate::testing::{
        Element, annex_b, cluster, hevc_frame, hvcc, matroska, nals, rpu_nal, simple_block,
        track_entry,
    };
    use crate::tools::ToolProgram;

    const AUD: Nal = &[0x46, 0x01, 0x50];
    const VPS: Nal = &[0x40, 0x01, 0x0C];
    const SPS: Nal = &[0x42, 0x01, 0x01];
    const PPS: Nal = &[0x44, 0x01, 0xC0];
    const IDR: Nal = &[0x26, 0x01, 0xAF];
    const TRAIL: Nal = &[0x02, 0x01, 0xD0];
    const EL: Nal = &[0x7E, 0x01, 0xAA];

    /// Element IDs the copy never reads
    const TRACK_TYPE: u32 = 0x83;
    const CODEC_ID: u32 = 0x86;

    /// HEVC on track 1 with the RPU `rpu` in every frame, and audio on
    /// track 2 after each frame. Two groups of four frames, one per cluster,
    /// each shown as 0, 3, 1, 2
    fn film(rpu: Nal) -> Vec<u8> {
        let video = track_entry(
            1,
            101,
            vec![
                Element::uint(TRACK_TYPE, 1),
                Element::Data(CODEC_ID, b"V_MPEGH/ISO/HEVC".to_vec()),
                Element::Data(id::CODEC_PRIVATE, hvcc(&[VPS, SPS, PPS])),
            ],
        );
        let audio = track_entry(
            2,
            102,
            vec![
                Element::uint(TRACK_TYPE, 2),
                Element::Data(CODEC_ID, b"A_AC3".to_vec()),
            ],
        );
        let info = vec![
            Element::uint(id::TIMESTAMP_SCALE, 1_000_000),
            Element::Data(id::MUXING_APP, b"test".to_vec()),
            Element::Data(id::WRITING_APP, b"test".to_vec()),
        ];
        let mut segment = vec![
            Element::Master(id::INFO, info),
            Element::Master(id::TRACKS, vec![video, audio]),
        ];

        let group = [(0, IDR), (120, TRAIL), (40, TRAIL), (80, TRAIL)];
        for n in 0..2 {
            let mut blocks = Vec::new();
            for (timecode, slice) in group {
                let unit: Unit = &[AUD, slice, rpu, EL];
                let audio = format!("audio {n} {timecode}");
                blocks.push(simple_block(1, timecode, &hevc_frame(unit)));
                blocks.push(simple_block(2, timecode, audio.as_bytes()));
            }
            segment.push(cluster(n * 160, blocks));
        }

        matroska(segment)
    }

    /// Track `track` of `input` converted to 8.1 with the RPU file `rpus`,
    /// into the bare stream `output` when one is given
    fn to_81(input: &Path, track: u64, output: Option<&Path>, rpus: Option<&Path>) -> Conversion {
        Conversion {
            input: input.to_owned(),
            format: StreamFormat::Matroska,
            track: Some(track),
            moved_nanos: 0,
            name: "video #0".to_owned(),
            output: output.map(Path::to_owned),
            output_format: StreamFormat::Raw,
            mappings: MappingEdits::default(),
            frame_rate: None,
            picture: None,
            dolby_vision: Some(DolbyVision {
                target: DvTarget::Profile81,
                ..DolbyVision::default()
            }),
            hdr10plus: None,
            rpu_in: rpus.map(Path::to_owned),
            hdr10plus_in: None,
            rpu_out: None,
            hdr10plus_out: None,
            generate: None,
            injects: false,
        }
    }

    /// `film`'s copy with track 1 converted to 8.1 with the RPU file `rpus`
    fn film_to_81(input: &Path, output: &Path, rpus: Option<&Path>) -> Rewrite {
        let kept = |number, rewritten| {
            OutputTrack::Kept(KeptTrack {
                number,
                uid: 100 + number,
                rewritten,
                mappings: MappingEdits::default(),
                codec_private: CodecPrivateEdit::Keep,
                ..Default::default()
            })
        };

        Rewrite {
            input: input.to_owned(),
            output: output.to_owned(),
            conversions: vec![to_81(input, 1, None, rpus)],
            carries: Vec::new(),
            encodes: Vec::new(),
            edits: CopyEdits {
                tracks: vec![kept(1, true), kept(2, false)],
                fed: Vec::new(),
                names: Default::default(),
                carried: Vec::new(),
                drop_chapters: false,
                ..Default::default()
            },
        }
    }

    /// The copy of `job`. The job has no encode, so the copy never starts
    /// ffmpeg
    pub(in crate::dovi) fn rewrite(
        job: &Rewrite,
        progress: &mut dyn FnMut(f32),
        cancel: &AtomicBool,
    ) -> Result<Vec<String>, copy::Failure> {
        let no_ffmpeg = ToolProgram::External("no-such-ffmpeg".into());
        copy::rewrite(job, &no_ffmpeg, None, None, progress, cancel)
    }

    /// The blocks of `file` in file order, each with its track, timestamp
    /// and frame, read as they are asked for
    pub(in crate::dovi) fn blocks(file: &Path) -> impl Iterator<Item = (u64, u64, FrameBuf)> {
        let input = BufReader::new(File::open(file).unwrap());
        let mut demuxer = MatroskaFile::open(input).unwrap();
        std::iter::from_fn(move || {
            let mut frame = matroska_demuxer::Frame::default();
            let more = demuxer.next_frame(&mut frame).unwrap();
            more.then_some((frame.track, frame.timestamp, frame.data))
        })
    }

    /// The blocks of track `number` of `file`
    fn track_blocks(file: &Path, number: u64) -> Vec<(u64, u64, FrameBuf)> {
        blocks(file)
            .filter(|(track, ..)| *track == number)
            .collect()
    }

    #[test]
    fn the_frames_are_the_units_the_annex_b_pass_writes() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.mkv");
        std::fs::write(&input, film(&rpu_nal("transformers"))).unwrap();
        let p8 = rpu_nal("pianist");
        let rpus = dir.path().join("in.bin");
        std::fs::write(&rpus, annex_b(&[&p8[2..]; 8])).unwrap();
        let output = dir.path().join("out.mkv");
        let stream = dir.path().join("out.hevc");
        let cancel = AtomicBool::new(false);

        // with the file, a group's frames come back once the next group starts
        for rpus in [None, Some(rpus.as_path())] {
            let mut seen = Vec::new();
            let job = film_to_81(&input, &output, rpus);
            let warnings = rewrite(&job, &mut |p| seen.push(p), &cancel).unwrap();
            assert_eq!(warnings, Vec::<String>::new());
            assert_eq!(seen.last(), Some(&1.0));
            check(&output).unwrap();

            // the bare stream has the record's sets in front of the first
            // unit, the copy has them in its codec private data
            convert(&to_81(&input, 1, Some(&stream), rpus), &mut |_| {}, &cancel).unwrap();
            let stream = std::fs::read(&stream).unwrap();
            let sets = [VPS, SPS, PPS];
            let bare: Vec<Nal> = (nals(&stream).into_iter())
                .filter(|nal| !sets.contains(nal))
                .collect();

            let converted = track_blocks(&output, 1);
            let times: Vec<u64> = converted.iter().map(|(_, time, _)| *time).collect();
            assert_eq!(times, [0, 120, 40, 80, 160, 280, 200, 240], "{rpus:?}");
            let units: Vec<Vec<Nal>> = (converted.iter())
                .map(|(_, _, frame)| units(frame, 4))
                .collect();
            assert!(units.iter().all(|unit| unit[0] == AUD), "one unit a frame");
            assert_eq!(units.concat(), bare, "{rpus:?}");
        }
    }

    #[test]
    fn the_other_tracks_keep_their_blocks() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.mkv");
        std::fs::write(&input, film(&rpu_nal("transformers"))).unwrap();
        let output = dir.path().join("out.mkv");
        let job = film_to_81(&input, &output, None);
        rewrite(&job, &mut |_| {}, &AtomicBool::new(false)).unwrap();
        check(&output).unwrap();

        assert_eq!(track_blocks(&output, 2), track_blocks(&input, 2));
        let order = |file| blocks(file).map(|(track, ..)| track).collect::<Vec<_>>();
        assert_eq!(order(&output), order(&input));
    }

    #[test]
    fn a_cancel_stops_the_copy_at_the_next_cluster() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.mkv");
        std::fs::write(&input, film(&rpu_nal("transformers"))).unwrap();
        let job = film_to_81(&input, &dir.path().join("out.mkv"), None);

        let cancel = AtomicBool::new(false);
        let mut reports = 0;
        let stopped = rewrite(
            &job,
            &mut |_| {
                reports += 1;
                cancel.store(true, Relaxed);
            },
            &cancel,
        );
        assert!(
            matches!(stopped, Err(copy::Failure::Pass(Failure::Cancelled))),
            "got: {stopped:?}"
        );
        assert_eq!(reports, 1);
    }
}
