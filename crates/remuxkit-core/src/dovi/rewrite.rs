use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

use super::convert::{Pass, Summary};
use super::display_order::{Timestamps, is_irap};
use super::inject::Injection;
use super::matroska::{Record, units};
use super::writer::FrameWriter;
use super::{Conversion, Failure, Progress};
use crate::matroska::{Copier, CopyEdits, Frame};

/// One pass over a Matroska input that writes the output
#[derive(Debug, Clone)]
pub(crate) struct Rewrite {
    pub(crate) input: PathBuf,
    pub(crate) output: PathBuf,
    /// One per converted track, each with its track number and no output
    pub(crate) conversions: Vec<Conversion>,
    pub(crate) edits: CopyEdits,
}

/// A converted track
struct Track<'a> {
    number: u64,
    conversion: &'a Conversion,
    /// The metadata files the pass writes
    injection: Option<Injection>,
    converting: Option<Converting>,
}

/// A converted track's pass
struct Converting {
    pass: Pass<FrameWriter>,
    timestamps: Timestamps,
    /// Bytes in front of every NAL unit of a block
    length_size: usize,
}

impl Converting {
    /// Block `decoded` of the track
    fn block(&mut self, decoded: u64, timestamp: u64, frame: Frame) -> Result<(), Failure> {
        let nals = units(frame, self.length_size);
        self.pass
            .placed(self.timestamps.push(timestamp, is_irap(&nals)))?;
        self.pass.begin_unit(decoded)?;
        for nal in nals {
            self.pass.nal(nal)?;
        }

        self.pass.end_unit()
    }
}

/// The copy `rewrite` asks for, each converted track's frames written by
/// its pass. Blocks until the output is written. The copy takes the input
/// one cluster at a time. `cancel` is read before each cluster. The
/// progress is reported after each cluster. Returns each pass's summary,
/// in the order of the conversions, and the copy's warnings
pub(crate) fn rewrite(
    rewrite: &Rewrite,
    progress: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
) -> Result<(Vec<Summary>, Vec<String>), Failure> {
    // read before the output is created, since a file may not match
    let mut tracks = Vec::new();
    for conversion in &rewrite.conversions {
        let number = conversion
            .track
            .ok_or_else(|| Failure::Stream("a conversion of the copy names no track".to_owned()))?;
        let injection = Injection::read(
            conversion.rpu_in.as_deref(),
            conversion.hdr10plus_in.as_deref(),
        )?;
        tracks.push(Track {
            number,
            conversion,
            injection,
            converting: None,
        });
    }

    let len = fs::metadata(&rewrite.input)?.len();
    let mut progress = Progress::new(len, progress);
    let mut copier = Copier::open(&rewrite.input, &rewrite.output, rewrite.edits.clone())?;
    loop {
        if cancel.load(Relaxed) {
            return Err(Failure::Cancelled);
        }
        if !copier.read_next_cluster()? {
            break;
        }

        while let Some(block) = copier.next_block()? {
            let number = block.track;
            let track = (tracks.iter_mut())
                .find(|track| track.number == number)
                .ok_or_else(|| {
                    Failure::Stream(format!("track {number} is rewritten without a conversion"))
                })?;

            let converting = match &mut track.converting {
                Some(converting) => converting,
                none => {
                    let codec_private = block.codec_private.ok_or_else(|| {
                        Failure::Stream(format!("track {number} has no codec private data"))
                    })?;
                    let length_size = Record::parse(codec_private)?.length_size;
                    let frames = FrameWriter::new(length_size);
                    none.insert(Converting {
                        pass: track.conversion.pass(frames, track.injection.take()),
                        timestamps: Timestamps::default(),
                        length_size,
                    })
                }
            };

            converting.block(block.decoded, block.timestamp, block.frame)?;
            for (decoded, frame) in converting.pass.writer().take() {
                copier.replace(number, decoded, frame)?;
            }
        }

        progress.at(copier.input_position());
    }

    let mut summaries = Vec::new();
    for track in tracks {
        let Some(mut converting) = track.converting else {
            return Err(Failure::Stream(format!(
                "track {} has no block to convert",
                track.number
            )));
        };

        converting.pass.placed(converting.timestamps.finish())?;
        let (summary, mut frames) = converting.pass.finish()?;
        for (decoded, frame) in frames.take() {
            copier.replace(track.number, decoded, frame)?;
        }

        track.conversion.require_rpus(&summary)?;
        summaries.push(summary);
    }

    let warnings = copier.finish()?;
    progress.at(len);

    Ok((summaries, warnings))
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::fs::File;
    use std::io::{BufReader, Read};
    use std::path::Path;

    use matroska_demuxer::MatroskaFile;

    use super::super::record::mapping_edits;
    use super::super::{Nal, StreamFormat, Unit, convert};
    use super::*;
    use crate::backends::mkvmerge::header_elements;
    use crate::matroska::ebml::{Child, Header, children, uint_child};
    use crate::matroska::{FrameBuf, KeptTrack, MappingEdits, OutputTrack, check, id};
    use crate::probe::{self, Track};
    use crate::spec::{DolbyVision, DvTarget, HdrMetadataFiles};
    use crate::testing::{
        Element, annex_b, cluster, hevc_frame, hvcc, matroska, nals, rpu_nal, simple_block,
        track_entry,
    };
    use crate::tools::Tools;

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
            output: output.map(Path::to_owned),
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
            })
        };

        Rewrite {
            input: input.to_owned(),
            output: output.to_owned(),
            conversions: vec![to_81(input, 1, None, rpus)],
            edits: CopyEdits {
                tracks: vec![kept(1, true), kept(2, false)],
                fed: Vec::new(),
                drop_chapters: false,
            },
        }
    }

    /// The blocks of `file` in file order, each with its track, timestamp
    /// and frame, read as they are asked for
    fn blocks(file: &Path) -> impl Iterator<Item = (u64, u64, FrameBuf)> {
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
            let (summaries, warnings) = rewrite(&job, &mut |p| seen.push(p), &cancel).unwrap();
            assert_eq!(summaries.len(), 1);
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
            matches!(stopped, Err(Failure::Cancelled)),
            "got: {stopped:?}"
        );
        assert_eq!(reports, 1);
    }

    #[test]
    fn a_copy_that_converts_nothing_reports_its_progress_and_stops_at_a_cancel() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.mkv");
        std::fs::write(&input, film(&rpu_nal("transformers"))).unwrap();
        let mut job = film_to_81(&input, &dir.path().join("out.mkv"), None);
        job.conversions.clear();
        job.edits.tracks = [1, 2]
            .map(|number| {
                OutputTrack::Kept(KeptTrack {
                    number,
                    uid: 100 + number,
                    rewritten: false,
                    mappings: MappingEdits::default(),
                })
            })
            .to_vec();

        // a report after each of the two clusters
        let mut seen = Vec::new();
        rewrite(&job, &mut |p| seen.push(p), &AtomicBool::new(false)).unwrap();
        assert_eq!(seen.len(), 2, "{seen:?}");
        assert!(seen[0] < 1.0 && seen[1] == 1.0, "{seen:?}");

        let cancel = AtomicBool::new(false);
        let stopped = rewrite(&job, &mut |_| cancel.store(true, Relaxed), &cancel);
        assert!(
            matches!(stopped, Err(Failure::Cancelled)),
            "got: {stopped:?}"
        );
    }

    /// The tools in `tools/`
    fn dev_tools() -> Tools {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tools");
        let tool = |name: &str| dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
        Tools {
            ffprobe: tool("ffprobe"),
            ffmpeg: tool("ffmpeg"),
            mkvmerge: tool("mkvmerge"),
            mkvpropedit: tool("mkvpropedit"),
            mkvextract: tool("mkvextract"),
            mediainfo: tool("mediainfo"),
        }
    }

    /// A mapping's name, BlockAddIDType and BlockAddIDExtraData
    type Mapping = (Vec<u8>, u64, Vec<u8>);

    /// Track `number`'s entry in `file`: its CodecPrivate and its mappings
    fn entry(file: &Path, number: u64) -> (Vec<u8>, Vec<Mapping>) {
        let mut input = BufReader::new(File::open(file).unwrap());
        let ebml = Header::read(&mut input).unwrap().unwrap();
        input.seek_relative(ebml.size.unwrap() as i64).unwrap();
        Header::read(&mut input).unwrap().expect("a Segment");
        let tracks = loop {
            let header = Header::read(&mut input).unwrap().expect("Tracks");
            let size = header.size.unwrap();
            if header.id == id::TRACKS {
                let mut data = vec![0; size as usize];
                input.read_exact(&mut data).unwrap();
                break data;
            }
            input.seek_relative(size as i64).unwrap();
        };

        let data = |fields: &[Child], id| {
            let field = fields.iter().find(|f| f.header.id == id);
            field.map(|f| f.data.to_vec()).unwrap_or_default()
        };
        let entries = children(&tracks).unwrap().into_iter();
        for entry in entries.filter(|e| e.header.id == id::TRACK_ENTRY) {
            let fields = children(entry.data).unwrap();
            if uint_child(&fields, id::TRACK_NUMBER).unwrap() != Some(number) {
                continue;
            }

            let mut mappings = Vec::new();
            for mapping in &fields {
                if mapping.header.id != id::BLOCK_ADDITION_MAPPING {
                    continue;
                }
                let mapping = children(mapping.data).unwrap();
                let id_type = uint_child(&mapping, id::BLOCK_ADD_ID_TYPE).unwrap();
                mappings.push((
                    data(&mapping, id::BLOCK_ADD_ID_NAME),
                    id_type.unwrap_or_default(),
                    data(&mapping, id::BLOCK_ADD_ID_EXTRA_DATA),
                ));
            }
            return (data(&fields, id::CODEC_PRIVATE), mappings);
        }
        panic!("{} has no track {number}", file.display());
    }

    /// Set `REMUXKIT_DV_CLIP` to a profile 7 Matroska file, with mkvmerge,
    /// ffprobe and MediaInfo in `tools/`, to compare its copy converted to
    /// 8.1 with what the chain writes: the Annex B pass's stream, muxed by
    /// mkvmerge with the track's header
    #[tokio::test]
    async fn the_copy_writes_what_the_chain_writes() {
        let tools = dev_tools();
        let (Ok(clip), true) = (std::env::var("REMUXKIT_DV_CLIP"), tools.mkvmerge.is_file()) else {
            return;
        };
        let clip = PathBuf::from(clip);
        let info = probe::probe_with(&tools, &clip).await.unwrap();
        let video = (info.tracks.iter())
            .find_map(|track| match track {
                Track::Video(video) if video.rpu.is_some() => Some(video.as_ref()),
                _ => None,
            })
            .expect("the clip has Dolby Vision");
        let number = video.common.number.unwrap();
        let conversion = to_81(&clip, number, None, None);
        let dolby_vision = conversion.dolby_vision.as_ref();
        let files = HdrMetadataFiles::default();
        let mappings = mapping_edits(dolby_vision, None, video, &files).unwrap();

        let dir = tempfile::tempdir().unwrap();
        let copy = dir.path().join("copy.mkv");
        let kept = info.selectable().map(|(_, common)| {
            let rewritten = common.number == Some(number);
            OutputTrack::Kept(KeptTrack {
                number: common.number.unwrap(),
                uid: common.uid.unwrap(),
                rewritten,
                mappings: match rewritten {
                    true => mappings.clone(),
                    false => MappingEdits::default(),
                },
            })
        });
        let job = Rewrite {
            input: clip.clone(),
            output: copy.clone(),
            conversions: vec![conversion.clone()],
            edits: CopyEdits {
                tracks: kept.collect(),
                fed: Vec::new(),
                drop_chapters: false,
            },
        };
        let (_, warnings) = rewrite(&job, &mut |_| {}, &AtomicBool::new(false)).unwrap();
        assert_eq!(warnings, Vec::<String>::new());
        println!("{:?}", check(&copy).unwrap());

        let stream = dir.path().join("chain.hevc");
        let bare = Conversion {
            output: Some(stream.clone()),
            ..conversion
        };
        convert(&bare, &mut |_| {}, &AtomicBool::new(false)).unwrap();
        let chain = dir.path().join("chain.mkv");
        let mut args: Vec<OsString> = vec!["-o".into(), chain.clone().into()];
        let header = video.header.as_ref().map(header_elements);
        for (option, value) in header.unwrap_or_default() {
            args.extend([format!("--{option}").into(), format!("0:{value}").into()]);
        }
        args.push(stream.into());
        let muxed = std::process::Command::new(&tools.mkvmerge)
            .args(&args)
            .output()
            .unwrap();
        // 1 is success with warnings
        assert!(
            matches!(muxed.status.code(), Some(0 | 1)),
            "{}",
            String::from_utf8_lossy(&muxed.stdout)
        );

        // the copy keeps the source's record, which may have SEI arrays or
        // flags mkvmerge writes otherwise
        let ours = entry(&copy, number);
        let theirs = entry(&chain, 1);
        let (our_record, their_record) = (Record::parse(&ours.0), Record::parse(&theirs.0));
        let (our_record, their_record) = (our_record.unwrap(), their_record.unwrap());
        assert_eq!(our_record, their_record, "the parameter sets differ");
        if ours.0 != theirs.0 {
            println!("the codec private data differs beside the parameter sets");
        }
        assert_eq!(ours.1, theirs.1, "the mappings differ");

        let copied = blocks(&copy).filter(|(track, ..)| *track == number);
        let mut chained = blocks(&chain);
        let mut count = 0;
        // the copy's time less the chain's, in ticks
        let mut shifts = Vec::new();
        for (_, time, frame) in copied {
            let (_, chain_time, chain_frame) = (chained.next())
                .unwrap_or_else(|| panic!("the chain has {count} blocks, the copy more"));
            let same = units(&frame, our_record.length_size)
                == units(&chain_frame, their_record.length_size);
            assert!(same, "block {count} differs");
            shifts.push(time as i64 - chain_time as i64);
            count += 1;
        }
        assert!(
            chained.next().is_none(),
            "the chain has more than {count} blocks"
        );

        let shifted = shifts.iter().filter(|shift| **shift != 0).count();
        let least = shifts.iter().min().copied().unwrap_or_default();
        let most = shifts.iter().max().copied().unwrap_or_default();
        println!("{count} blocks, {shifted} at another time, by {least} to {most} ticks");
    }
}
