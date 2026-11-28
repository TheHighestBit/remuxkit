mod piped_encode;

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::Duration;
use std::{fs, io, thread};

use piped_encode::{Killer, PipedEncode};

use crate::backends::ffmpeg::{
    DecodedStream, HardwareDecoding, StepEncoder, step_decoder, step_encoders, stream_decoder_args,
};
use crate::dovi::{self, Carry, Conversion, Conversions, Progress, SplicedCarry};
use crate::gpu_stream::GpuStreamPatch;
use crate::job::{JobError, JobOutcome};
use crate::local::Sink;
use crate::matroska::{self, Copier, CopyEdits};
use crate::probe::TrackKind;
use crate::spec::{CodecEncoder, TrackRef, VideoCodec};
use crate::tools::{ToolProgram, Tools};

/// How long the watcher waits between two reads of the cancel flag
const CANCEL_POLL: Duration = Duration::from_millis(20);

/// One pass over a Matroska input that writes the output
#[derive(Debug, Clone)]
pub(crate) struct Rewrite {
    pub(crate) input: PathBuf,
    pub(crate) output: PathBuf,
    /// One per converted track, each with its track number and no output
    pub(crate) conversions: Vec<Conversion>,
    /// One per carried track, each with its track number, no encoded file
    /// and no output. The track is fed to one of `encodes`
    pub(crate) carries: Vec<Carry>,
    /// One per fed track
    pub(crate) encodes: Vec<Encoding>,
    pub(crate) edits: CopyEdits,
}

impl Rewrite {
    /// Whether every converted and carried track only gets metadata it
    /// lacks
    pub(crate) fn injects(&self) -> bool {
        let conversions = self.conversions.iter().map(|c| c.injects);
        let carries = self.carries.iter().map(|c| c.injects);

        conversions.chain(carries).all(|injects| injects)
    }

    /// The codecs of the fed video tracks, which the copy decodes. Empty
    /// for a copy that encodes no video
    pub(crate) fn decoded_codecs(&self) -> Vec<VideoCodec> {
        (self.encodes.iter())
            .filter_map(|encoding| Some(encoding.decoded?.codec))
            .collect()
    }
}

/// One ffmpeg of the copy. It reads the feed of one source track on its
/// stdin. It writes the track's kept encodes on its stdout as one stream:
/// Matroska, or NUT that the ffmpeg of `rewrap` turns into Matroska. It
/// writes each encoded extraction of the track to a file
#[derive(Debug, Clone)]
pub(crate) struct Encoding {
    /// The input number of the track ffmpeg is fed
    pub(crate) fed: u64,
    /// The track ffmpeg is fed
    pub(crate) track: TrackRef,
    pub(crate) kind: TrackKind,
    /// ffmpeg's arguments after the global ones
    pub(crate) args: Vec<OsString>,
    /// The track of each output stream, by output then by stream. A
    /// warning names a stream by its track
    pub(crate) tracks: Vec<Vec<TrackRef>>,
    /// The arguments of a second ffmpeg that rewraps the first one's stdout
    /// into Matroska, after the global ones. `None` when the first ffmpeg
    /// writes Matroska itself
    pub(crate) rewrap: Option<Vec<OsString>>,
    /// What is written into the frames of the fed track's GPU encode, when
    /// it carries nothing dynamic
    pub(crate) gpu_stream_patch: Option<GpuStreamPatch>,
    /// What encodes the fed track's picture. `None` for an audio track
    pub(crate) encoder: Option<CodecEncoder>,
    /// The fed track's stream, which a video encode decodes. `None` for an
    /// audio track
    pub(crate) decoded: Option<DecodedStream>,
}

impl Encoding {
    /// How a message names the fed track: `video #0`
    pub(crate) fn name(&self) -> String {
        format!("{} #{}", self.kind, self.track)
    }
}

/// Why a copy stopped short
#[derive(Debug)]
pub(crate) enum Failure {
    /// The copy or one of its conversions stopped
    Pass(dovi::Failure),
    /// An ffmpeg failed
    Encode {
        code: Option<i32>,
        /// The last error lines of ffmpeg's log
        errors: Vec<String>,
    },
}

impl From<dovi::Failure> for Failure {
    fn from(failure: dovi::Failure) -> Failure {
        Failure::Pass(failure)
    }
}

impl From<matroska::Error> for Failure {
    fn from(error: matroska::Error) -> Failure {
        Failure::Pass(error.into())
    }
}

impl From<io::Error> for Failure {
    fn from(error: io::Error) -> Failure {
        Failure::Pass(error.into())
    }
}

/// The copy `job` asks for. Each converted track's frames are written by
/// its pass. Each fed track is encoded by an ffmpeg of its own. A video
/// encode's ffmpeg decodes on `hardware`, or on the CPU without it. A GPU
/// encode runs on `encoder`, the GPU encoder resolved for the copy. Blocks
/// until the output is written.
///
/// The copy takes the input one cluster at a time. `cancel` is read
/// before each cluster. The progress is reported after each cluster.
/// Returns the warnings of the passes, of the encodes and of the copy
pub(crate) fn rewrite(
    job: &Rewrite,
    ffmpeg: &ToolProgram,
    hardware: Option<HardwareDecoding<'_>>,
    encoder: Option<&StepEncoder>,
    progress: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
) -> Result<Vec<String>, Failure> {
    let conversions = Conversions::read(&job.conversions)?;
    // each carry reads its metadata files before the output is created
    let mut carries = HashMap::new();
    for carry in &job.carries {
        let is_fed = (job.encodes.iter()).any(|encoding| encoding.fed == carry.track);
        if !is_fed {
            let unfed = format!("the carry of track {} has no encode", carry.track);
            return Err(dovi::Failure::Stream(unfed).into());
        }

        carries.insert(carry.track, SplicedCarry::begin(carry)?);
    }

    let len = fs::metadata(&job.input)?.len();
    let mut progress = Progress::new(len, progress);
    let copier = Copier::open(&job.input, &job.output, job.edits.clone(), &crate::CALLER)?;
    let left_hardware = Arc::new(AtomicBool::new(false));
    let decoder = hardware.map(|hardware| hardware.decoder);
    let encodes = (job.encodes.iter())
        .map(|encoding| {
            let carry = carries.remove(&encoding.fed);
            let decoder_args = match encoding.decoded {
                Some(stream) => stream_decoder_args(decoder, &[stream]),
                None => Vec::new(),
            };
            let named_video = (encoding.decoded).map(|stream| (encoding.name(), stream));
            let fallback = decoder.and_then(|decoder| decoder.fallback(named_video));
            let on_gpu = (encoding.encoder).is_some_and(CodecEncoder::on_gpu);
            let Some(encoder) = encoder.filter(|_| on_gpu) else {
                return PipedEncode::spawn(
                    ffmpeg,
                    &decoder_args,
                    encoding,
                    carry,
                    fallback,
                    &left_hardware,
                );
            };

            let with_level = Encoding {
                args: encoder.with_vulkan_quality_level(&encoding.args),
                ..encoding.clone()
            };
            let coder_args = [decoder_args, encoder.device_args.clone()].concat();

            PipedEncode::spawn(
                ffmpeg,
                &coder_args,
                &with_level,
                carry,
                fallback,
                &left_hardware,
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    let killers: Vec<Killer> = encodes.iter().map(PipedEncode::killer).collect();
    // an encoder still holds its last frames once the whole input is
    // read. The progress waits just under its end until they are written
    let highest_position = match job.encodes.is_empty() {
        true => len,
        false => len.saturating_sub(1),
    };

    let tell_fallback = || {
        if let Some(hardware) = hardware
            && left_hardware.load(Relaxed)
        {
            (hardware.fell_back)();
        }
    };

    let (copying, copy_ended) = mpsc::channel::<()>();
    let copied = thread::scope(|scope| {
        let killers = &killers;
        scope.spawn(move || kill_at_cancel(killers, cancel, &copy_ended));
        // dropped when the copy ends, also by a panic. That ends the watcher
        let _copying = copying;
        let mut report = |position: u64| {
            progress.at(position.min(highest_position));
            tell_fallback();
        };

        copy_clusters(copier, conversions, encodes, cancel, &mut report)
    });

    match copied {
        // every ffmpeg has exited, and its log has been read
        Ok(warnings) => {
            tell_fallback();
            progress.at(len);
            Ok(warnings)
        }
        // an ffmpeg the watcher killed fails the copy wherever it is
        Err(_) if cancel.load(Relaxed) => Err(dovi::Failure::Cancelled.into()),
        Err(failure) => Err(failure),
    }
}

/// `rewrite` as a job's work. A copy that encodes video resolves its
/// decoder and its encoders first. The decoder is the one
/// `Tools::decode_on` picks for the codecs of the fed video tracks. A GPU
/// encoder runs on the GPU `Tools::encode_gpus` names for it. The job is
/// sent the decoder's name and every encoder's. Validate allows one GPU
/// encoder per file. Every GPU encode of the copy runs on the encoder's
/// GPU
pub(crate) fn run(job: &Rewrite, tools: &Tools, sink: &Sink) -> Result<JobOutcome, JobError> {
    let ffmpeg = &tools.ffmpeg;
    let encoders: Vec<CodecEncoder> = (job.encodes.iter())
        .filter_map(|encoding| encoding.encoder)
        .collect();
    let (decoder, resolved) = match CodecEncoder::of_step(encoders.iter().copied()) {
        Some(opened) => {
            let codecs = job.decoded_codecs();
            let decoder = step_decoder(ffmpeg, &tools.decode_on, &codecs, sink.cancel())?;
            let gpus = &tools.encode_gpus;
            let resolved = step_encoders(ffmpeg, gpus, opened, &encoders, sink.cancel())?;
            sink.decoder(decoder.name.clone());
            sink.encoder(resolved.name.clone());
            (Some(decoder), Some(resolved))
        }
        None => (None, None),
    };
    let hardware = (decoder.as_ref()).and_then(|decoder| decoder.hardware.as_ref());
    // the copy tells of a fallback after each cluster. The job hears of it
    // once
    let fallback_named = AtomicBool::new(false);
    let fell_back = || {
        if let Some(hardware) = hardware
            && !fallback_named.swap(true, Relaxed)
        {
            sink.decoder(hardware.fallback_name());
        }
    };
    let hardware = hardware.map(|decoder| HardwareDecoding {
        decoder,
        fell_back: &fell_back,
    });

    let progress = &mut |p| sink.progress(p);
    let encoder = resolved.as_ref();
    match rewrite(job, ffmpeg, hardware, encoder, progress, sink.cancel()) {
        Ok(warnings) => Ok(dovi::job_outcome(warnings, sink)),
        Err(Failure::Pass(failure)) if job.conversions.is_empty() => {
            Err(match dovi::job_error(failure, sink) {
                JobError::Conversion { errors } => JobError::Encode { errors },
                JobError::ConversionIo(error) => JobError::EncodeIo(error),
                error => error,
            })
        }
        Err(Failure::Pass(failure)) => Err(dovi::job_error(failure, sink)),
        Err(Failure::Encode { code, errors }) => Err(JobError::Failed { code, errors }),
    }
}

/// Kills each ffmpeg of `killers` once `cancel` is set. A copy that waits
/// on a write to an ffmpeg's stdin never reads the flag itself. Returns
/// once the sender of `copy_ended` is dropped. The copy drops it when it
/// ends
fn kill_at_cancel(killers: &[Killer], cancel: &AtomicBool, copy_ended: &Receiver<()>) {
    while let Err(RecvTimeoutError::Timeout) = copy_ended.recv_timeout(CANCEL_POLL) {
        if cancel.load(Relaxed) {
            killers.iter().for_each(Killer::kill);
            return;
        }
    }
}

/// Copies the input through `copier`, one cluster at a time. Each cluster
/// read is fed to the encodes and converted. What the encodes have
/// returned by then is placed. `report` is given the input position after
/// each cluster. At the end of the input the passes and the encodes are
/// ended, and then the copy. Returns their warnings.
///
/// The encodes are dropped before this returns, also when it fails. Each
/// ffmpeg has exited by then
fn copy_clusters(
    mut copier: Copier,
    mut conversions: Conversions,
    mut encodes: Vec<PipedEncode>,
    cancel: &AtomicBool,
    report: &mut dyn FnMut(u64),
) -> Result<Vec<String>, Failure> {
    loop {
        if cancel.load(Relaxed) {
            return Err(dovi::Failure::Cancelled.into());
        }
        if !copier.read_next_cluster()? {
            break;
        }

        for part in copier.take_feed_parts() {
            encode_of(&mut encodes, part.from)?.feed(&part, &copier)?;
        }

        for fed in copier.take_ended_feeds() {
            encode_of(&mut encodes, fed)?.end_feed()?;
        }

        conversions.convert_blocks(&mut copier)?;
        for encode in &mut encodes {
            encode.splice_returned(&mut copier)?;
        }

        report(copier.input_position());
    }

    let mut warnings = conversions.finish(&mut copier)?;
    // each feed ends with the input, so every ffmpeg writes its last
    // blocks while the copy waits for the first one
    for encode in &mut encodes {
        encode.end_feed()?;
    }

    for encode in encodes {
        warnings.extend(encode.finish(&mut copier)?);
    }

    warnings.extend(copier.finish()?);

    Ok(warnings)
}

/// The encode whose ffmpeg is fed source track `fed`
fn encode_of(encodes: &mut [PipedEncode], fed: u64) -> Result<&mut PipedEncode, Failure> {
    let encode = encodes.iter_mut().find(|encode| encode.fed() == fed);

    encode.ok_or_else(|| dovi::Failure::Stream(format!("track {fed} is fed to no ffmpeg")).into())
}

#[cfg(test)]
mod tests {
    use std::fs::File;
    use std::io::BufReader;
    use std::path::Path;
    use std::time::Instant;

    use matroska_demuxer::MatroskaFile;

    use super::*;
    use crate::backends::ffmpeg::{
        EncodeInput, EncodeOutput, EncodedTrack, encode_args, rewrap_args,
    };
    use crate::matroska::{
        CodecPrivateEdit, FrameBuf, KeptTrack, MappingEdits, OutputTrack, SplicedTrack, check, id,
    };
    use crate::ops::audio_encode_check;
    use crate::probe::{self, AudioTrack, Track};
    use crate::spec::{
        AudioCodec, AudioEncode, Preset, VideoCodec, VideoEncode, VideoEncoder, X265Preset,
    };
    use crate::testing::{
        self, Element, assert_decodes, cluster, dev_tool, matroska, mpeg4_ac3_file, simple_block,
        track_entry,
    };

    /// The copy of `job` on ffmpeg's own decoder, with no GPU opened
    fn rewrite_on_cpu(
        job: &Rewrite,
        ffmpeg: &ToolProgram,
        progress: &mut dyn FnMut(f32),
        cancel: &AtomicBool,
    ) -> Result<Vec<String>, Failure> {
        rewrite(job, ffmpeg, None, None, progress, cancel)
    }

    /// Track `number` with UID `uid` kept as it is
    fn kept((number, uid): (u64, u64)) -> OutputTrack {
        OutputTrack::Kept(KeptTrack {
            number,
            uid,
            rewritten: false,
            mappings: MappingEdits::default(),
            codec_private: CodecPrivateEdit::Keep,
            ..Default::default()
        })
    }

    /// Track `number` replaced by the first track its encode writes. The
    /// new track keeps the UID `uid`
    fn replaced((number, uid): (u64, u64)) -> OutputTrack {
        OutputTrack::Spliced(SplicedTrack {
            from: number,
            number: 1,
            uid: Some(uid),
            derived: false,
            mappings: Vec::new(),
            ..Default::default()
        })
    }

    /// The copy of `input` into `output` that keeps `tracks` and runs
    /// `encodes`, each fed its track
    fn job(
        input: &Path,
        output: &Path,
        tracks: Vec<OutputTrack>,
        encodes: Vec<Encoding>,
    ) -> Rewrite {
        Rewrite {
            input: input.to_owned(),
            output: output.to_owned(),
            conversions: Vec::new(),
            carries: Vec::new(),
            edits: CopyEdits {
                tracks,
                fed: encodes.iter().map(|encoding| encoding.fed).collect(),
                names: Default::default(),
                carried: Vec::new(),
                drop_chapters: false,
                ..Default::default()
            },
            encodes,
        }
    }

    #[test]
    fn a_copy_that_converts_nothing_reports_its_progress_and_stops_at_a_cancel() {
        let info = vec![
            Element::uint(id::TIMESTAMP_SCALE, 1_000_000),
            Element::Data(id::MUXING_APP, b"test".to_vec()),
            Element::Data(id::WRITING_APP, b"test".to_vec()),
        ];
        let entries = vec![
            track_entry(1, 101, Vec::new()),
            track_entry(2, 102, Vec::new()),
        ];
        let blocks = || vec![simple_block(1, 0, b"video"), simple_block(2, 0, b"audio")];
        let file = matroska(vec![
            Element::Master(id::INFO, info),
            Element::Master(id::TRACKS, entries),
            cluster(0, blocks()),
            cluster(40, blocks()),
        ]);
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.mkv");
        fs::write(&input, file).unwrap();
        let tracks = vec![kept((1, 101)), kept((2, 102))];
        let job = job(&input, &dir.path().join("out.mkv"), tracks, Vec::new());
        // the copy runs no ffmpeg
        let ffmpeg = &ToolProgram::External("no-such-ffmpeg".into());

        // a report after each of the two clusters
        let mut seen = Vec::new();
        rewrite_on_cpu(&job, ffmpeg, &mut |p| seen.push(p), &AtomicBool::new(false)).unwrap();
        assert_eq!(seen.len(), 2, "{seen:?}");
        assert!(seen[0] < 1.0 && seen[1] == 1.0, "{seen:?}");

        let cancel = AtomicBool::new(false);
        let stopped = rewrite_on_cpu(&job, ffmpeg, &mut |_| cancel.store(true, Relaxed), &cancel);
        assert!(
            matches!(stopped, Err(Failure::Pass(dovi::Failure::Cancelled))),
            "got: {stopped:?}"
        );
    }

    #[test]
    fn a_copy_names_remuxkit_as_the_app_and_each_attached_file_by_its_kind() {
        use crate::matroska::{AddedAttachment, AttachmentEdits, identify};

        let info = vec![
            Element::uint(id::TIMESTAMP_SCALE, 1_000_000),
            Element::Data(id::MUXING_APP, b"test".to_vec()),
            Element::Data(id::WRITING_APP, b"test".to_vec()),
        ];
        let file = matroska(vec![
            Element::Master(id::INFO, info),
            Element::Master(id::TRACKS, vec![track_entry(1, 101, Vec::new())]),
            cluster(0, vec![simple_block(1, 0, b"video")]),
        ]);
        let dir = tempfile::tempdir().unwrap();
        let (input, output) = (dir.path().join("in.mkv"), dir.path().join("out.mkv"));
        fs::write(&input, file).unwrap();
        // a picture is told by its bytes, whatever its name
        let files = [
            ("cover.bin", testing::png_header(1, 1)),
            ("font.otf", b"OTTO".to_vec()),
            ("notes.txt", b"notes".to_vec()),
        ];
        let added = files.iter().map(|(name, bytes)| {
            fs::write(dir.path().join(name), bytes).unwrap();
            AddedAttachment {
                path: dir.path().join(name),
                name: (*name).to_owned(),
            }
        });
        let mut job = job(&input, &output, vec![kept((1, 101))], Vec::new());
        job.edits.attachments = Some(AttachmentEdits {
            kept: Vec::new(),
            added: added.collect(),
        });
        // the copy runs no ffmpeg
        let ffmpeg = &ToolProgram::External("no-such-ffmpeg".into());
        rewrite_on_cpu(&job, ffmpeg, &mut |_| {}, &AtomicBool::new(false)).unwrap();

        let app = concat!("remuxkit ", env!("CARGO_PKG_VERSION"));
        let copy = fs::read(&output).unwrap();
        for named in [id::MUXING_APP, id::WRITING_APP] {
            let element = Element::Data(named, app.as_bytes().to_vec()).bytes();
            let written = copy.windows(element.len()).any(|bytes| bytes == element);
            assert!(written, "element {named:#x} does not name {app}");
        }
        let attached = identify(&output).unwrap().attachments;
        let attached: Vec<(Option<&str>, Option<&str>)> = (attached.iter())
            .map(|file| (file.name.as_deref(), file.media_type.as_deref()))
            .collect();
        let expected = [
            (Some("cover.bin"), Some("image/png")),
            (Some("font.otf"), Some("font/otf")),
            (Some("notes.txt"), Some("text/plain")),
        ];
        assert_eq!(attached, expected);
    }

    /// The bundle's helper as ffmpeg, and mkvmerge from `tools/`. `None`
    /// when `tools/` has no mkvmerge
    fn ffmpeg_and_mkvmerge() -> Option<(ToolProgram, PathBuf)> {
        Some((testing::ffmpeg(), dev_tool("mkvmerge")?))
    }

    /// The file `mpeg4_ac3_file` writes into `dir`. Its path comes with
    /// the number and the UID of its video track, then of its audio track
    fn sample(
        ffmpeg: &ToolProgram,
        mkvmerge: &Path,
        dir: &Path,
        video_secs: u32,
        audio_secs: u32,
    ) -> (PathBuf, [(u64, u64); 2]) {
        let input = mpeg4_ac3_file(ffmpeg, mkvmerge, dir, video_secs, audio_secs);
        let [video, audio] = tracks(&input)[..] else {
            panic!("the sample has two tracks");
        };

        (input, [video, audio])
    }

    /// The audio track of `sample`, as a probe has it
    fn sample_audio() -> AudioTrack {
        let Track::Audio(mut audio) = testing::audio(1) else {
            unreachable!()
        };
        audio.common.codec = "ac3".to_owned();
        audio.channels = Some(1);
        audio.channel_layout = Some("mono".to_owned());
        audio.sample_rate = Some(44_100);

        audio
    }

    /// The audio track `track` is, when it is one
    fn audio_of(track: &Track) -> Option<&AudioTrack> {
        match track {
            Track::Audio(audio) => Some(audio),
            _ => None,
        }
    }

    /// The encode of `source` to `codec`, read from the feed
    fn encoded(source: &AudioTrack, codec: AudioCodec, kbps: Option<u32>) -> EncodedTrack<'_> {
        EncodedTrack::Audio {
            stream: 0,
            encode: AudioEncode {
                codec,
                bitrate_kbps: kbps,
                downmix: None,
            },
            source,
        }
    }

    /// The ffmpeg that is fed track 2 and writes `outputs`
    fn fed_track_2(outputs: &[EncodeOutput]) -> Encoding {
        Encoding {
            fed: 2,
            track: TrackRef::input(1),
            kind: TrackKind::Audio,
            args: encode_args(&EncodeInput::Feed, outputs),
            tracks: Vec::new(),
            rewrap: None,
            gpu_stream_patch: None,
            encoder: None,
            decoded: None,
        }
    }

    fn demuxer(file: &Path) -> MatroskaFile<BufReader<File>> {
        MatroskaFile::open(BufReader::new(File::open(file).unwrap())).unwrap()
    }

    /// The number and the UID of each track of `file`
    fn tracks(file: &Path) -> Vec<(u64, u64)> {
        let demuxer = demuxer(file);
        let tracks = demuxer.tracks().iter();

        tracks
            .map(|track| (track.track_number().get(), track.track_uid().get()))
            .collect()
    }

    fn codec_ids(file: &Path) -> Vec<String> {
        let demuxer = demuxer(file);
        let tracks = demuxer.tracks().iter();

        tracks.map(|track| track.codec_id().to_owned()).collect()
    }

    /// The time and the frame of each block of track `number` of `file`,
    /// in file order
    fn track_blocks(file: &Path, number: u64) -> Vec<(u64, FrameBuf)> {
        let mut demuxer = demuxer(file);
        let mut blocks = Vec::new();
        let mut frame = matroska_demuxer::Frame::default();
        while demuxer.next_frame(&mut frame).unwrap() {
            if frame.track == number {
                blocks.push((frame.timestamp, frame.data.clone()));
            }
        }

        blocks
    }

    #[test]
    fn an_encode_takes_the_place_of_its_track_in_the_copy() {
        let Some((ffmpeg, mkvmerge)) = ffmpeg_and_mkvmerge() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        // the audio ends 27 s before the video does, so its feed ends
        // before the input does
        let (input, [video, audio]) = sample(&ffmpeg, &mkvmerge, dir.path(), 30, 3);
        let output = dir.path().join("out.mkv");

        let source = sample_audio();
        let flac = encoded(&source, AudioCodec::Flac, None);
        let stdout = EncodeOutput::Stdout { tracks: vec![flac] };
        let job = job(
            &input,
            &output,
            vec![kept(video), replaced(audio)],
            vec![fed_track_2(&[stdout])],
        );
        let mut seen = Vec::new();
        let never = AtomicBool::new(false);
        let warnings = rewrite_on_cpu(&job, &ffmpeg, &mut |p| seen.push(p), &never).unwrap();
        assert_eq!(warnings, Vec::<String>::new());
        assert_eq!(seen.last(), Some(&1.0));

        check(&output).expect("the copy passes the checker");
        assert_eq!(tracks(&output), [video, audio], "the FLAC has the UID");
        assert_eq!(codec_ids(&output), ["V_MPEG4/ISO/ASP", "A_FLAC"]);
        assert_eq!(track_blocks(&output, 1), track_blocks(&input, 1));
        // the FLAC runs from the AC-3's first block to its end, at 1 ms a
        // tick
        let flac = track_blocks(&output, 2);
        let (first, last) = (flac[0].0, flac.last().unwrap().0);
        assert_eq!(first, track_blocks(&input, 2)[0].0);
        assert!(
            (2_800..3_100).contains(&last),
            "the last block is at {last}"
        );
        assert_decodes(&ffmpeg, &output);
    }

    #[test]
    fn a_derived_track_goes_beside_its_source_track_and_into_a_file_of_its_own() {
        let Some((ffmpeg, mkvmerge)) = ffmpeg_and_mkvmerge() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let (input, [video, audio]) = sample(&ffmpeg, &mkvmerge, dir.path(), 3, 3);
        let (output, extraction) = (dir.path().join("out.mkv"), dir.path().join("out.flac"));

        let source = sample_audio();
        let derived = OutputTrack::Spliced(SplicedTrack {
            from: audio.0,
            number: 1,
            uid: None,
            derived: true,
            mappings: Vec::new(),
            ..Default::default()
        });
        let outputs = [
            EncodeOutput::Stdout {
                tracks: vec![encoded(&source, AudioCodec::Opus, Some(64))],
            },
            EncodeOutput::Extraction {
                path: &extraction,
                track: encoded(&source, AudioCodec::Flac, None),
            },
        ];
        let job = job(
            &input,
            &output,
            vec![kept(video), kept(audio), derived],
            vec![fed_track_2(&outputs)],
        );
        let warnings = rewrite_on_cpu(&job, &ffmpeg, &mut |_| {}, &AtomicBool::new(false)).unwrap();
        assert_eq!(warnings, Vec::<String>::new());

        check(&output).expect("the copy passes the checker");
        assert_eq!(
            codec_ids(&output),
            ["V_MPEG4/ISO/ASP", "A_AC3", "A_OPUS"],
            "the Opus follows the track it is made of"
        );
        assert_eq!(tracks(&output)[..2], [video, audio]);
        assert_eq!(track_blocks(&output, 2), track_blocks(&input, 2));
        let last = track_blocks(&output, 3).last().unwrap().0;
        assert!(
            (2_800..3_100).contains(&last),
            "the last block is at {last}"
        );
        assert_decodes(&ffmpeg, &output);
        assert_decodes(&ffmpeg, &extraction);
    }

    #[test]
    fn an_encode_that_is_only_extracted_leaves_the_tracks_as_they_are() {
        let Some((ffmpeg, mkvmerge)) = ffmpeg_and_mkvmerge() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let (input, [video, audio]) = sample(&ffmpeg, &mkvmerge, dir.path(), 3, 3);
        let (output, extraction) = (dir.path().join("out.mkv"), dir.path().join("out.flac"));

        // ffmpeg writes the file, and nothing to its stdout
        let source = sample_audio();
        let file = EncodeOutput::Extraction {
            path: &extraction,
            track: encoded(&source, AudioCodec::Flac, None),
        };
        let job = job(
            &input,
            &output,
            vec![kept(video), kept(audio)],
            vec![fed_track_2(&[file])],
        );
        let warnings = rewrite_on_cpu(&job, &ffmpeg, &mut |_| {}, &AtomicBool::new(false)).unwrap();
        assert_eq!(warnings, Vec::<String>::new());

        check(&output).expect("the copy passes the checker");
        assert_eq!(tracks(&output), [video, audio]);
        assert_eq!(track_blocks(&output, 2), track_blocks(&input, 2));
        assert_decodes(&ffmpeg, &extraction);
    }

    #[test]
    fn an_ffmpeg_that_fails_fails_the_copy_with_its_exit_code_and_its_error_lines() {
        let Some((ffmpeg, mkvmerge)) = ffmpeg_and_mkvmerge() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let (input, [video, audio]) = sample(&ffmpeg, &mkvmerge, dir.path(), 3, 3);

        // the feed has one stream, and the run maps a sixth
        let source = sample_audio();
        let missing = encoded(&source, AudioCodec::Flac, None).reading_stream(5);
        let stdout = EncodeOutput::Stdout {
            tracks: vec![missing],
        };
        let job = job(
            &input,
            &dir.path().join("out.mkv"),
            vec![kept(video), kept(audio)],
            vec![fed_track_2(&[stdout])],
        );
        let failed = rewrite_on_cpu(&job, &ffmpeg, &mut |_| {}, &AtomicBool::new(false));
        let Err(Failure::Encode { code, errors }) = failed else {
            panic!("expected ffmpeg's failure, got: {failed:?}");
        };
        assert!(code.is_some_and(|code| code != 0), "{code:?}");
        let named = errors
            .iter()
            .any(|line| line.contains("matches no streams"));
        assert!(named, "{errors:?}");
    }

    #[test]
    fn an_encode_written_as_nut_is_rewrapped_into_matroska_and_copied_alike() {
        let Some((ffmpeg, mkvmerge)) = ffmpeg_and_mkvmerge() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let (input, [video, audio]) = sample(&ffmpeg, &mkvmerge, dir.path(), 30, 3);
        let source = sample_audio();
        // the FLAC on the run's stdout as NUT, when a rewrap reads it
        let copied = |rewrap: Option<Vec<OsString>>, name: &str| {
            let output = dir.path().join(name);
            let flac = encoded(&source, AudioCodec::Flac, None);
            let mut encoding = fed_track_2(&[EncodeOutput::Stdout { tracks: vec![flac] }]);
            if rewrap.is_some() {
                let muxer = encoding.args.len() - 2;
                assert_eq!(encoding.args[muxer], "matroska");
                encoding.args[muxer] = "nut".into();
            }
            encoding.rewrap = rewrap;
            let job = job(
                &input,
                &output,
                vec![kept(video), replaced(audio)],
                vec![encoding],
            );
            let copy = rewrite_on_cpu(&job, &ffmpeg, &mut |_| {}, &AtomicBool::new(false));
            (copy, output)
        };

        let (copy, direct) = copied(None, "direct.mkv");
        assert_eq!(copy.unwrap(), Vec::<String>::new());
        let (copy, rewrapped) = copied(Some(rewrap_args()), "rewrapped.mkv");
        assert_eq!(copy.unwrap(), Vec::<String>::new());
        check(&rewrapped).expect("the copy passes the checker");
        assert_eq!(codec_ids(&rewrapped), ["V_MPEG4/ISO/ASP", "A_FLAC"]);
        assert_eq!(track_blocks(&rewrapped, 2), track_blocks(&direct, 2));

        // a rewrap that fails fails the copy, and says so first: it left the
        // encode no pipe to write to
        let broken = ["-f", "nut", "-i", "pipe:0", "-f", "no_such_muxer", "pipe:1"];
        let broken = broken.map(OsString::from).to_vec();
        let (failed, _) = copied(Some(broken), "broken.mkv");
        let Err(Failure::Encode { code, errors }) = failed else {
            panic!("expected the rewrap's failure, got: {failed:?}");
        };
        assert!(code.is_some_and(|code| code != 0), "{code:?}");
        let rewrap_failed = "the ffmpeg that turns the encode of audio #1 into Matroska failed";
        assert_eq!(
            errors[..2],
            ["the encode of audio #1 failed", rewrap_failed],
            "{errors:?}"
        );
    }

    #[test]
    fn a_video_encoder_that_refuses_its_settings_fails_the_copy_with_its_error_line() {
        let Some((ffmpeg, mkvmerge)) = ffmpeg_and_mkvmerge() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let (input, [video, audio]) = sample(&ffmpeg, &mkvmerge, dir.path(), 3, 3);

        // x265 takes a CRF of 51 at most
        let Track::Video(source) = testing::video(0) else {
            unreachable!()
        };
        let encode = VideoEncode {
            codec: VideoCodec::Hevc,
            encoder: VideoEncoder::Cpu,
            quality: 99,
            preset: Some(Preset::X265(X265Preset::UltraFast)),
            crop: None,
            scale: None,
            fel: None,
            parallelism: None,
        };
        let refused = EncodedTrack::Video {
            stream: 0,
            encode,
            source: &source,
            written_hdr10: None,
            first_frame_shift_nanos: 0,
        };
        let stdout = EncodeOutput::Stdout {
            tracks: vec![refused],
        };
        let encoding = Encoding {
            fed: 1,
            track: TrackRef::input(0),
            kind: TrackKind::Video,
            args: encode_args(&EncodeInput::Feed, &[stdout]),
            tracks: Vec::new(),
            rewrap: None,
            gpu_stream_patch: None,
            encoder: Some(encode.codec_encoder()),
            decoded: Some(DecodedStream {
                index: 0,
                codec: VideoCodec::Hevc,
            }),
        };
        let job = job(
            &input,
            &dir.path().join("out.mkv"),
            vec![replaced(video), kept(audio)],
            vec![encoding],
        );

        let failed = rewrite_on_cpu(&job, &ffmpeg, &mut |_| {}, &AtomicBool::new(false));
        let Err(Failure::Encode { code, errors }) = failed else {
            panic!("expected ffmpeg's failure, got: {failed:?}");
        };
        assert!(code.is_some_and(|code| code != 0), "{code:?}");
        let own_line = "[x265] Valid quality based range: -qpBDOffsetY to 51";
        assert!(errors.iter().any(|line| line == own_line), "{errors:?}");
    }

    #[test]
    fn an_ffmpeg_that_exits_before_its_feed_ends_fails_the_copy() {
        let Some((ffmpeg, mkvmerge)) = ffmpeg_and_mkvmerge() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        // far more audio than ffmpeg reads ahead and a pipe holds
        let (input, [video, audio]) = sample(&ffmpeg, &mkvmerge, dir.path(), 120, 120);

        // an output that ends after half a second, which ends the run
        let source = sample_audio();
        let stdout = EncodeOutput::Stdout {
            tracks: vec![encoded(&source, AudioCodec::Flac, None)],
        };
        let mut encoding = fed_track_2(&[stdout]);
        // before `-f matroska pipe:1`
        let before_muxer = encoding.args.len() - 3;
        let half_a_second = ["-t".into(), "0.5".into()];
        encoding
            .args
            .splice(before_muxer..before_muxer, half_a_second);
        let job = job(
            &input,
            &dir.path().join("out.mkv"),
            vec![kept(video), replaced(audio)],
            vec![encoding],
        );

        let failed = rewrite_on_cpu(&job, &ffmpeg, &mut |_| {}, &AtomicBool::new(false));
        let Err(Failure::Encode { code, errors }) = failed else {
            panic!("expected ffmpeg's early exit, got: {failed:?}");
        };
        assert_eq!(code, Some(0));
        assert_eq!(
            errors,
            [
                "the encode of audio #1 failed",
                "ffmpeg exited before its feed ended"
            ]
        );
    }

    #[test]
    fn a_cancel_reaches_a_copy_that_waits_on_a_write_to_ffmpeg() {
        let Some((ffmpeg, mkvmerge)) = ffmpeg_and_mkvmerge() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let (input, [video, audio]) = sample(&ffmpeg, &mkvmerge, dir.path(), 120, 120);

        // an ffmpeg that runs for a minute and never reads its stdin, so
        // the pipe fills up and the copy's write waits
        #[rustfmt::skip]
        let idle = ["-re", "-f", "lavfi", "-i", "anullsrc", "-t", "60", "-f", "null", "-"];
        let encoding = Encoding {
            fed: 2,
            track: TrackRef::input(1),
            kind: TrackKind::Audio,
            args: idle.map(OsString::from).to_vec(),
            tracks: Vec::new(),
            rewrap: None,
            gpu_stream_patch: None,
            encoder: None,
            decoded: None,
        };
        let job = job(
            &input,
            &dir.path().join("out.mkv"),
            vec![kept(video), kept(audio)],
            vec![encoding],
        );

        let cancel = AtomicBool::new(false);
        let started = Instant::now();
        let stopped = thread::scope(|scope| {
            scope.spawn(|| {
                thread::sleep(Duration::from_millis(500));
                cancel.store(true, Relaxed);
            });
            rewrite_on_cpu(&job, &ffmpeg, &mut |_| {}, &cancel)
        });
        assert!(
            matches!(stopped, Err(Failure::Pass(dovi::Failure::Cancelled))),
            "got: {stopped:?}"
        );
        let waited = started.elapsed();
        assert!(
            waited < Duration::from_secs(20),
            "the copy waited {waited:?}"
        );
    }

    /// Set `REMUXKIT_DV_CLIP` to a Matroska file with an audio track to
    /// run this test. It needs MKVToolNix in `tools/`. It copies the file
    /// with its first audio track encoded to FLAC. It checks the copy, and
    /// verifies the FLAC as a job's encode is verified
    #[tokio::test]
    async fn the_first_audio_track_of_a_clip_is_replaced_by_its_flac() {
        let tools = testing::dev_tools();
        let in_tools = tools.mkvmerge.is_file();
        let (Ok(clip), true) = (std::env::var("REMUXKIT_DV_CLIP"), in_tools) else {
            return;
        };
        let clip = PathBuf::from(clip);
        let info = probe::probe_with(&tools, &clip).await.unwrap();
        let Some(source) = info.tracks.iter().find_map(audio_of) else {
            return;
        };
        let number = source.common.number.expect("a Matroska track has a number");

        let flac = encoded(source, AudioCodec::Flac, None);
        let tracks = info.selectable().map(|(_, common)| {
            let track = (common.number.unwrap(), common.uid.unwrap());
            match track.0 == number {
                true => replaced(track),
                false => kept(track),
            }
        });
        let encoding = Encoding {
            fed: number,
            track: TrackRef::input(number - 1),
            kind: TrackKind::Audio,
            args: encode_args(
                &EncodeInput::Feed,
                &[EncodeOutput::Stdout { tracks: vec![flac] }],
            ),
            tracks: Vec::new(),
            rewrap: None,
            gpu_stream_patch: None,
            encoder: None,
            decoded: None,
        };
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("copy.mkv");
        let job = job(&clip, &output, tracks.collect(), vec![encoding]);
        let never = AtomicBool::new(false);
        let warnings = rewrite_on_cpu(&job, &tools.ffmpeg, &mut |_| {}, &never).unwrap();
        println!("{warnings:?}");
        println!("{:?}", check(&output).unwrap());

        let copied = probe::probe_with(&tools, &output).await.unwrap();
        let written = copied.tracks.iter().find_map(audio_of);
        let written = written.expect("the copy has the FLAC");
        let EncodedTrack::Audio {
            encode: flac_encode,
            ..
        } = flac
        else {
            unreachable!()
        };
        let diverged = audio_encode_check::check(&flac_encode, source, written, None);
        assert!(diverged.is_empty(), "{diverged:?}");
    }
}
