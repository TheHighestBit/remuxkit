//! A new Matroska or WebM file written by remuxkit's own muxer

mod adts;
mod adts_source;
#[cfg(test)]
mod adts_source_tests;
#[cfg(test)]
mod adts_tests;
mod annex_b;
#[cfg(test)]
mod annex_b_tests;
mod attachments;
mod avi_h264;
mod avi_header;
#[cfg(test)]
mod avi_header_tests;
mod avi_pictures;
mod avi_start;
#[cfg(test)]
mod avi_start_tests;
mod baked;
#[cfg(test)]
mod baked_av1_tests;
#[cfg(test)]
mod baked_carry_tests;
#[cfg(test)]
mod baked_sources_tests;
#[cfg(test)]
mod baked_tests;
mod baking;
mod bare_entry;
mod conversion;
#[cfg(test)]
mod conversion_damaged_frame_tests;
#[cfg(test)]
mod conversion_entry_tests;
#[cfg(test)]
mod conversion_held_tests;
#[cfg(test)]
mod conversion_kept_block_tests;
#[cfg(test)]
mod conversion_left_out_tests;
#[cfg(test)]
mod conversion_read_out_tests;
#[cfg(test)]
mod conversion_tests;
mod encode;
mod encoded;
mod encoded_entry;
#[cfg(test)]
mod encoded_entry_tests;
#[cfg(test)]
mod encoded_flac_tests;
#[cfg(test)]
mod encoded_mp4_tests;
#[cfg(test)]
mod encoded_read_tests;
#[cfg(test)]
mod encoded_tests;
#[cfg(test)]
mod encoded_wait_tests;
mod encoder_tags;
mod feed;
mod flac_end_tags;
#[cfg(test)]
mod flac_end_tags_tests;
mod flac_frame_numbers;
#[cfg(test)]
mod flac_frame_numbers_tests;
mod flac_frame_walk;
#[cfg(test)]
mod flac_frame_walk_tests;
mod frame_run;
#[cfg(test)]
mod frame_run_tests;
mod h264_access_units;
#[cfg(test)]
mod h264_access_units_tests;
#[cfg(test)]
mod h264_first_slice_tests;
#[cfg(test)]
mod h264_parameter_sets_tests;
mod h264_record;
#[cfg(test)]
mod h264_record_tests;
mod h264_stream;
#[cfg(test)]
mod h264_stream_tests;
mod h264_syntax;
#[cfg(test)]
mod h264_syntax_tests;
mod held_pictures;
mod hevc_access_units;
#[cfg(test)]
mod hevc_access_units_tests;
mod hevc_record;
#[cfg(test)]
mod hevc_record_tests;
mod hevc_stream;
#[cfg(test)]
mod hevc_stream_tests;
#[cfg(test)]
mod hevc_stream_times_tests;
mod hevc_syntax;
#[cfg(test)]
mod hevc_syntax_tests;
mod ivf_source;
#[cfg(test)]
mod ivf_source_clock_tests;
#[cfg(test)]
mod ivf_source_entry_tests;
#[cfg(test)]
mod ivf_source_tests;
#[cfg(test)]
mod ivf_source_times_tests;
#[cfg(test)]
mod ivf_source_vpx_tests;
mod job;
mod listed_times;
mod merge;
mod mp4;
#[cfg(test)]
mod mp4_codec_shapes_tests;
#[cfg(test)]
mod mp4_codecs_tests;
#[cfg(test)]
mod mp4_tests;
#[cfg(test)]
mod mp4_truehd_tests;
mod mpeg4_vop;
#[cfg(test)]
mod mpeg4_vop_tests;
mod mpeg_video_headers;
#[cfg(test)]
mod mpeg_video_headers_tests;
mod mpeg_video_times;
#[cfg(test)]
mod mpeg_video_times_tests;
mod nal_stream;
mod ogg_tags;
#[cfg(test)]
mod ogg_tags_tests;
mod one_track;
mod pcm;
#[cfg(test)]
mod pcm_tests;
mod piped;
#[cfg(test)]
mod piped_avi_divx3_tests;
#[cfg(test)]
mod piped_avi_h264_tests;
#[cfg(test)]
mod piped_avi_tests;
#[cfg(test)]
mod piped_bare_picture_tests;
#[cfg(test)]
mod piped_cancel_tests;
mod piped_clock;
#[cfg(test)]
mod piped_clock_tests;
mod piped_cut_start;
#[cfg(test)]
mod piped_cut_start_tests;
mod piped_decode_times;
#[cfg(test)]
mod piped_decode_times_tests;
mod piped_entry;
#[cfg(test)]
mod piped_entry_tests;
#[cfg(test)]
mod piped_feed_tests;
mod piped_ffmpeg;
#[cfg(test)]
mod piped_ffmpeg_tests;
#[cfg(test)]
mod piped_flv_tests;
#[cfg(test)]
mod piped_head_tests;
mod piped_joined;
#[cfg(test)]
mod piped_joined_tests;
#[cfg(test)]
mod piped_jumps_tests;
#[cfg(test)]
mod piped_lpcm_tests;
mod piped_ogg;
#[cfg(test)]
mod piped_ogg_tests;
#[cfg(test)]
mod piped_picture_tests;
mod piped_record;
#[cfg(test)]
mod piped_record_tests;
mod piped_scratch;
#[cfg(test)]
mod piped_scratch_tests;
mod piped_sound;
#[cfg(test)]
mod piped_sound_ahead_tests;
#[cfg(test)]
mod piped_sound_tests;
#[cfg(test)]
mod piped_sound_ticks_tests;
mod piped_steps_back;
#[cfg(test)]
mod piped_steps_back_tests;
#[cfg(test)]
mod piped_subtitle_tests;
mod piped_subtitles;
#[cfg(test)]
mod piped_tests;
mod piped_text_copy;
#[cfg(test)]
mod piped_text_copy_tests;
#[cfg(test)]
mod piped_times_tests;
#[cfg(test)]
mod piped_wav_tests;
mod queue;
mod reading;
mod remuxing;
#[cfg(test)]
mod several_sources_tests;
mod sound_file_headers;
mod sound_frames;
#[cfg(test)]
mod sound_frames_tests;
mod ssa;
mod ssa_event_order;
#[cfg(test)]
mod ssa_event_order_tests;
#[cfg(test)]
mod ssa_tests;
mod start;
mod subrip;
#[cfg(test)]
mod subrip_tests;
mod sync;
mod tap;
#[cfg(test)]
mod tests;
mod utf16;
#[cfg(test)]
mod utf16_tests;
mod vc1_private;
#[cfg(test)]
mod vc1_private_tests;
mod vobsub;
#[cfg(test)]
mod vobsub_tests;
mod vorbis_times;
#[cfg(test)]
mod vorbis_times_tests;
mod vpx_frame_headers;
#[cfg(test)]
mod vpx_frame_headers_tests;
#[cfg(test)]
mod vpx_keyframes_tests;
#[cfg(test)]
mod webm_tests;
mod windows_1252;
#[cfg(test)]
mod windows_1252_tests;
mod written;

use std::fs::File;
use std::io::{self, BufWriter};
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, mpsc};
use std::thread;

use muxkit::{MatroskaFile, Muxer};

pub(crate) use self::adts::adts_frame_bytes;
use self::adts_source::AdtsTrack;
pub(crate) use self::avi_pictures::AviPicture;
pub(crate) use self::avi_start::read_avi_streams;
use self::baked::{begin_bakes, of_baked_stream, open_baked_stream, start_bakes};
pub(crate) use self::baking::{BAKED_TRACK_NUMBER, BakedStream, Baking};
use self::conversion::ConversionStage;
pub(crate) use self::encode::Encoding;
use self::encoded::EncodedRead;
use self::feed::{Feeds, start_encodes};
use self::h264_stream::open_bare_h264;
pub(crate) use self::h264_stream::read_first_sps;
pub(crate) use self::h264_syntax::record_sample_aspect_ratio;
use self::hevc_stream::open_bare_hevc;
pub(crate) use self::hevc_stream::{BareHevc, UNTIMED_FRAME_NANOS};
use self::ivf_source::IvfTrack;
pub(crate) use self::ivf_source::{IvfFile, VpxIvfFile, ivf_frame_follows, ivf_frame_nanos};
pub(crate) use self::job::{Mux, MuxError, MuxWork, MuxedChapters, MuxedTrack, Source};
use self::merge::merge;
#[cfg(test)]
pub(crate) use self::mp4::mp4_move;
use self::mp4::{Asked, Mp4Track};
pub(crate) use self::mpeg_video_headers::starts_at_an_i_picture;
use self::piped::PipedFile;
pub(crate) use self::piped_clock::PipedClock;
pub(crate) use self::piped_cut_start::PipedStart;
use self::piped_scratch::scratch_of_read;
pub(crate) use self::piped_sound::PipedSound;
pub(crate) use self::piped_steps_back::EXTENDED_STREAMS;
pub(crate) use self::piped_subtitles::PipedSubtitles;
pub(crate) use self::piped_text_copy::TextCopy;
use self::queue::Lanes;
use self::reading::{Given, ReadBy, Reader, Reading, fed_by, fed_reader_of, reader_of};
use self::remuxing::AskedOfPipe;
pub(crate) use self::remuxing::{MovedFrom, ReadAlone, Remuxing};
pub(crate) use self::sound_file_headers::flac_stated_rate_of_file;
pub(crate) use self::ssa::{first_field_in_ffmpegs_order, starts_a_named_section};
pub(crate) use self::ssa_event_order::{
    ScriptLine, UnorderedScript, ssa_events_reordered, ssa_script_in_ffmpegs_order,
    ssa_script_lines,
};
use self::start::{Start, start};
pub(crate) use self::utf16::utf8_of_utf16;
pub(crate) use self::vpx_frame_headers::VpxCodec;
use self::written::{T35_BLOCK_ADD_ID, Written};
use crate::backends::ffmpeg::fed_encode::{StepCoders, resolve_coders};
use crate::dovi::job_outcome;
use crate::job::{JobError, JobOutcome};
use crate::local::Sink;
use crate::mp4::Movie;
use crate::spec::{CodecEncoder, VideoCodec};
use crate::tools::{ToolProgram, Tools};
use crate::watched::{KilledAtCancel, Watch, Watched, watched_read_buffer};

/// The write buffer of the output
const WRITE_BUFFER: usize = 1 << 20;

/// The job's input, which gives the output its title, its chapters, its
/// tags and its attachments
enum Input<'r, 'w, 'a, 'm> {
    /// A Matroska file that a reader of the job reads, or a file that
    /// ffmpeg reads for one
    OfAReader,
    /// A Matroska file no track of which is kept, opened for its head
    Alone(&'r mut MatroskaFile<Watched<'w, 'a>>),
    Mp4(&'m Movie),
    /// A file that ffmpeg reads, no track of which is kept. No ffmpeg
    /// reads it, and the output takes nothing of it. A bare ADTS file gives
    /// the output nothing beside its track either
    Unread,
}

/// `error` of a read of the file at `path`, an extra's, with the file
/// named. A job reads several files, and only the input goes without
/// saying
fn in_extra(error: MuxError, path: &Path) -> MuxError {
    let name = path.file_name().unwrap_or(path.as_os_str());
    let name = name.to_string_lossy();
    match error {
        MuxError::Cancelled => MuxError::Cancelled,
        MuxError::Io(error) => {
            MuxError::Io(io::Error::new(error.kind(), format!("{name}: {error}")))
        }
        MuxError::Failed(reason) => MuxError::Failed(format!("{name}: {reason}")),
        MuxError::FrameTimes(reason) => MuxError::FrameTimes(format!("{name}: {reason}")),
        // the failure names the encode's track
        MuxError::Encode(failure) => MuxError::Encode(failure),
        MuxError::Carry(reason) => MuxError::Carry(format!("{name}: {reason}")),
    }
}

/// The error of a read of `source`, one of the sources of `job`
fn of_source(job: &Mux, source: usize, error: impl Into<MuxError>) -> MuxError {
    match job.path_of(source) {
        Some(path) if source > 0 => in_extra(error.into(), path),
        _ => error.into(),
    }
}

/// The error of a packet's read from `source`, with the track it names
/// named by the label the job has for it. The reader names a track by its
/// TrackNumber
fn of_packet(job: &Mux, source: usize, error: muxkit::Error) -> MuxError {
    match error {
        muxkit::Error::Track { number, reason } => {
            let of_file = |track: &&MuxedTrack| track.source == source && track.number == number;
            let track = job.tracks.iter().find(of_file);
            let label = track.map_or_else(|| number.to_string(), |t| t.label.clone());
            MuxError::Failed(format!("track {label} {reason}"))
        }
        other => of_source(job, source, other),
    }
}

/// What each reader of `job` reads: a file, and which of its tracks. Where
/// the turns of two readers come at one time, the first reader's goes
/// first.
///
/// The readers of the input come first, and of a file's readers the one of
/// the tracks that share its read. The others keep the order of their
/// tracks in the output. A WebM job has a reader a track, and they are in
/// the order of the output's tracks whatever files they read: of two blocks
/// at one time, the one of the earlier track goes first
fn read_by(job: &Mux) -> Vec<(usize, ReadBy)> {
    let mut readers: Vec<(usize, ReadBy)> = Vec::new();
    // an encode or a bake is read whether the output keeps a track of it
    // or not, and so is the track it is fed
    let encodes = (0..job.sources.len()).filter(|source| job.made_of(*source).is_some());
    let encodes: Vec<usize> = encodes.collect();
    let of_tracks = (0..job.tracks.len()).map(|place| reader_of(job, place));
    let of_encodes = encodes.iter().map(|source| (*source, ReadBy::TheFile));
    let fed = encodes
        .iter()
        .filter_map(|source| fed_reader_of(job, *source));
    for reader in of_tracks.chain(of_encodes).chain(fed) {
        if !readers.contains(&reader) {
            readers.push(reader);
        }
    }
    if !job.webm {
        readers.sort_by_key(|(source, read_by)| (*source, *read_by != ReadBy::TheFile));
    }

    readers
}

/// `mux_on_coders` with no coders resolved: an encode of video decodes on
/// the CPU, and encodes on the CPU
#[cfg(test)]
pub(crate) fn mux(
    job: &Mux,
    ffmpeg: &ToolProgram,
    progress: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
) -> Result<Vec<String>, MuxError> {
    let left_hardware = Arc::new(AtomicBool::new(false));

    mux_on_coders(
        job,
        ffmpeg,
        &StepCoders::default(),
        &left_hardware,
        progress,
        cancel,
    )
}

/// Writes the output of `job`. Blocks until the file is written. Each read
/// of a source hears `cancel`, and tells `progress` the share of the
/// sources read. Returns the warnings of what the readers met in the
/// sources and went on from, such as an end that is cut off, and those of
/// the tracks' conversions and encodes.
///
/// The encodes decode and encode on `coders`, the coders resolved for the
/// job. An encode of video decodes on the CPU where they name no hardware
/// decoder. ffmpeg's log sets `left_hardware` once a hardware decoder
/// failed to start.
///
/// A frame a reader cannot give, such as one of a zlib track that does
/// not inflate, fails the mux, and the message names the track. Leaving
/// the frame out would lose it without a word that anyone reads, and
/// mkvmerge wrote the file as far as that frame. The track can be dropped
pub(crate) fn mux_on_coders(
    job: &Mux,
    ffmpeg: &ToolProgram,
    coders: &StepCoders,
    left_hardware: &Arc<AtomicBool>,
    progress: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
) -> Result<Vec<String>, MuxError> {
    // a file with a block before 0 has every track moved later, as
    // mkvmerge moves it. Few files hold one, and the look for it reads the
    // head of each block of the first half minute, a film's first 200 MB.
    // So the file is written as one that holds none, and written again
    // from its start, with the look, once such a block shows.
    //
    // A file whose cue points lead a read to no block is written again
    // too, read cluster by cluster. Each pass that ends early tells the
    // next one more, so there is one for each source and two more at the
    // most
    //
    // The read of a source that ffmpeg reads waits on ffmpeg, which may
    // write nothing for long. A thread of its own kills ffmpeg at a cancel
    //
    // An encode is not run again: a job with one looks at each file ahead
    // of its packets, and reads each file cluster by cluster.
    //
    // A write to the stdin of an encode's ffmpeg waits for ffmpeg, and so
    // does a wait for what it gives back. The thread kills each ffmpeg of
    // an encode too
    let children = KilledAtCancel::default();
    let (muxing, mux_ended) = mpsc::channel::<()>();
    let children = &children;
    let encodes = job.encodes();
    let muxed = thread::scope(|scope| {
        if encodes || job.sources.iter().any(|source| source.remuxing().is_some()) {
            scope.spawn(move || children.kill_at_cancel(cancel, &mux_ended));
        }
        // dropped when the mux ends, also by a panic. That ends the watcher
        let _muxing = muxing;
        let mut how = How {
            looked: encodes,
            walked: match encodes {
                true => (0..job.sources.len()).collect(),
                false => Vec::new(),
            },
        };
        for _ in 0..job.sources.len() + 2 {
            let on = Coders {
                ffmpeg,
                coders,
                left_hardware,
            };
            match written(job, &on, children, progress, cancel, &how)? {
                Ended::Whole(warnings) => return Ok(warnings),
                Ended::AtABlockBefore0 => how.looked = true,
                Ended::AtACuePointAstray(source) => how.walked.push(source),
            }
        }

        Err(MuxError::Failed(
            "a source reads another way each time it is read".to_owned(),
        ))
    });

    // the kill of an ffmpeg at a cancel fails the read of its pipe
    muxed.map_err(|error| match cancel.load(Relaxed) {
        true => MuxError::Cancelled,
        false => error,
    })
}

/// How a pass over the sources of a job reads them
#[derive(Debug, Default)]
struct How {
    /// Whether each file is looked at for a block before 0 ahead of its
    /// packets
    looked: bool,
    /// The files, by their places among the job's sources, that are read
    /// cluster by cluster whatever their cue points list
    walked: Vec<usize>,
}

/// What a pass over the sources of a job ended with
enum Ended {
    /// The output, whole. Its warnings
    Whole(Vec<String>),
    /// A block before 0, which the pass did not look for. The output holds
    /// what was written until then, at times that are not moved
    AtABlockBefore0,
    /// A cue point of this source that leads to no block of its track. The
    /// output holds what was written until then
    AtACuePointAstray(usize),
}

/// The ffmpeg of a job, and the coders its encodes run on
struct Coders<'c> {
    ffmpeg: &'c ToolProgram,
    coders: &'c StepCoders,
    /// Set once a hardware decoder failed to start
    left_hardware: &'c Arc<AtomicBool>,
}

/// Writes the output of `job` in one pass over its sources, which reads
/// them as `how` says. The ffmpeg of `on` reads the sources that neither
/// of remuxkit's readers reads, and makes each encode on its coders. A
/// cancel kills each ffmpeg that `children` holds
fn written(
    job: &Mux,
    on: &Coders<'_>,
    children: &KilledAtCancel,
    progress: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
    how: &How,
) -> Result<Ended, MuxError> {
    let read_by = read_by(job);
    let mut files = Vec::with_capacity(read_by.len());
    let mut len = 0u64;
    for (source, _) in &read_by {
        // an encode's stream is read off a pipe
        if job.encoding(*source).is_some() {
            files.push(None);
            continue;
        }
        let opened = (job.path_of(*source))
            .ok_or_else(|| io::Error::other("a track names a source the job does not have"))
            .and_then(File::open)
            .and_then(|file| Ok((file.metadata()?.len(), file)));
        // a bake's stream is a file of the job's own, which no message names
        let (file_len, file) = match job.baking(*source) {
            Some(baking) => opened.map_err(|error| of_baked_stream(&baking.label, error.into()))?,
            None => opened.map_err(|error| of_source(job, *source, error))?,
        };
        // a file that two readers read through counts twice
        len = len.saturating_add(file_len);
        // ffmpeg's write of a scratch file of it counts as one more read
        if job
            .remuxing(*source)
            .is_some_and(|remuxing| remuxing.scratch.is_some())
        {
            len = len.saturating_add(file_len);
        }
        files.push(Some((file, file_len)));
    }
    // the `moov` of each MP4 source, which its tracks' readers read by.
    // The input's is read whether a track of it is kept or not
    let mut movies: Vec<Option<Movie>> = Vec::with_capacity(job.sources.len());
    for (source, file) in job.sources.iter().enumerate() {
        let baked = (0..job.sources.len()).any(|baking| {
            job.baking(baking)
                .is_some_and(|baking| baking.fed_source == source)
        });
        let read_or_baked = source == 0 || baked || read_by.iter().any(|(of, _)| *of == source);
        let read = read_or_baked && file.is_mp4();
        let movie = match read {
            true => {
                let opened = File::open(file.path()).map_err(Into::into);
                // the walk of the boxes seeks from one to the next, which
                // empties a buffer each time
                let movie = opened.and_then(|mut file| Ok(Movie::read(&mut file)?));
                Some(movie.map_err(|error: MuxError| of_source(job, source, error))?)
            }
            false => None,
        };
        movies.push(movie);
    }

    let watch = Watch::new(cancel, len, progress).killing(children);
    // the readers of each MP4 source's kept tracks, and of its fed tracks,
    // each by the read it is
    let mut of_mp4: Vec<(ReadBy, Mp4Track)> = Vec::new();
    for (source, movie) in movies.iter().enumerate() {
        let Some((movie, path)) = movie.as_ref().zip(job.path_of(source)) else {
            continue;
        };
        let kept = job.tracks.iter().enumerate();
        let kept = kept.filter(|(_, t)| t.source == source);
        let mut asked: Vec<(ReadBy, Asked)> = kept
            .map(|(place, track)| {
                let asked = Asked {
                    number: track.number,
                    name: format!("track {}", track.label),
                };
                (ReadBy::Track(place), asked)
            })
            .collect();
        for encode in 0..job.sources.len() {
            let Some((_, number)) = job.made_of(encode) else {
                continue;
            };
            let name = job.label_of_made(encode).to_owned();
            if fed_reader_of(job, encode) == Some((source, ReadBy::Fed(encode))) {
                asked.push((ReadBy::Fed(encode), Asked { number, name }));
            }
        }
        let (reads, asked): (Vec<ReadBy>, Vec<Asked>) = asked.into_iter().unzip();
        let in_the_move = job.numbers_in_the_move(source);
        let tracks = mp4::tracks_of(movie, path, &asked, &in_the_move, &watch);
        let tracks = tracks.map_err(|error| of_source(job, source, error))?;
        of_mp4.extend(reads.into_iter().zip(tracks));
    }

    // each reader buffers its own reads
    let read_by_place = read_by.clone();
    let mut readers = Vec::with_capacity(files.len());
    for (file, (source, read_by)) in files.into_iter().zip(read_by) {
        if let Some(encoding) = job.encoding(source) {
            let fed = fed_reader_of(job, source);
            let fed = read_by_place.iter().position(|read| Some(*read) == fed);
            let fed = fed.ok_or_else(|| MuxError::Failed("an encode has no fed track".into()))?;
            let read = EncodedRead::new(job, source, encoding, fed);
            readers.push(Reader {
                file: Reading::Encoded(Box::new(read)),
                source,
                read_by,
                by_cues: false,
                lanes: Lanes::new(job.most_held_bytes),
                stage: ConversionStage::default(),
                feeds: Feeds::default(),
                turn: None,
            });
            continue;
        }
        let (file, file_len) = file.ok_or_else(|| io::Error::other("a source has no file"))?;
        if let Some(baking) = job.baking(source) {
            let held = job.most_held_bytes;
            let stream = open_baked_stream(file, file_len, baking, &watch, held)?;
            let fed = fed_reader_of(job, source);
            let fed = fed.and_then(|fed| read_by_place.iter().position(|read| *read == fed));
            let read = EncodedRead::of_bake(job, source, baking, stream, fed);
            readers.push(Reader {
                file: Reading::Encoded(Box::new(read)),
                source,
                read_by,
                by_cues: false,
                lanes: Lanes::new(job.most_held_bytes),
                stage: ConversionStage::default(),
                feeds: Feeds::default(),
                turn: None,
            });
            continue;
        }
        let of_track = match read_by {
            ReadBy::Track(_) | ReadBy::Fed(_) => {
                let at = of_mp4.iter().position(|(read, _)| *read == read_by);
                at.map(|at| of_mp4.swap_remove(at).1)
            }
            ReadBy::TheFile | ReadBy::Sync(_) => None,
        };
        let reading = match (of_track, job.remuxing(source)) {
            (Some(track), _) => Reading::Mp4(Box::new(track)),
            (None, Some(remuxing)) => {
                let own = (job.tracks.iter().enumerate())
                    .filter(|(place, _)| reader_of(job, *place) == (source, read_by));
                let mut asked: Vec<AskedOfPipe> = own
                    .map(|(_, track)| AskedOfPipe {
                        stream: track.number,
                        label: &track.label,
                    })
                    .collect();
                for (number, encode) in fed_by(job, source, read_by) {
                    // a message names a fed stream as it names the track
                    // that its encode writes
                    let written = job.tracks.iter().find(|track| track.source == encode);
                    let label = match (written, job.encoding(encode)) {
                        (Some(track), _) => track.label.as_str(),
                        (None, Some(encoding)) => encoding.run.label.as_str(),
                        (None, None) => "",
                    };
                    if !asked.iter().any(|asked| asked.stream == number) {
                        asked.push(AskedOfPipe {
                            stream: number,
                            label,
                        });
                    }
                }
                // each read of the file writes a scratch file of its own
                let nth = readers
                    .iter()
                    .filter(|reader: &&Reader| reader.source == source)
                    .count();
                let scratch =
                    (remuxing.scratch.as_deref()).map(|scratch| scratch_of_read(scratch, nth));
                let text_copy = (remuxing.text_copy.as_ref()).map(|copy| copy.of_read(nth));
                // a read of a fed track alone takes the move of that track
                let alone = match read_by {
                    ReadBy::Fed(encode) => job.encoding(encode).and_then(|e| e.read_alone.clone()),
                    ReadBy::TheFile | ReadBy::Sync(_) | ReadBy::Track(_) => None,
                };
                let (moved_nanos, moved_from) = match alone {
                    Some(alone) => (alone.moved_nanos, alone.moved_from),
                    None => (remuxing.moved_nanos, remuxing.moved_from.clone()),
                };
                let remuxing = &Remuxing {
                    scratch,
                    text_copy,
                    moved_nanos,
                    moved_from,
                    ..remuxing.clone()
                };
                let opened = PipedFile::open(on.ffmpeg, remuxing, &asked, file_len, &watch);
                let mut opened = opened.map_err(|error| of_source(job, source, error))?;
                opened.hold_at_most(job.most_held_bytes);
                Reading::Piped(Box::new(opened))
            }
            (None, None) => match job.sources.get(source) {
                Some(Source::Adts(_)) => {
                    let opened = AdtsTrack::open(file, file_len, &watch);
                    let opened = opened.map_err(|error| of_source(job, source, error))?;
                    Reading::OneTrack(Box::new(opened))
                }
                Some(Source::BareH264(_)) => {
                    let held = job.most_held_bytes;
                    let opened = open_bare_h264(file, file_len, &watch, held);
                    let opened = opened.map_err(|error| of_source(job, source, error))?;
                    Reading::OneTrack(Box::new(opened))
                }
                Some(Source::BareHevc(stream)) => {
                    let held = job.most_held_bytes;
                    let opened = open_bare_hevc(file, file_len, &watch, held, stream);
                    let opened = opened.map_err(|error| of_source(job, source, error))?;
                    Reading::OneTrack(Box::new(opened))
                }
                Some(Source::Ivf(ivf)) => {
                    let opened = IvfTrack::open(file, file_len, ivf, &watch);
                    let opened = opened.map_err(|error| of_source(job, source, error))?;
                    Reading::OneTrack(Box::new(opened))
                }
                Some(Source::VpxIvf(vpx)) => {
                    let opened = IvfTrack::open_vpx(file, file_len, vpx, &watch);
                    let opened = opened.map_err(|error| of_source(job, source, error))?;
                    Reading::OneTrack(Box::new(opened))
                }
                _ => {
                    let input = Watched::new(file, &watch);
                    let buffer = watched_read_buffer(file_len);
                    let opened = MatroskaFile::open_with_read_buffer(input, buffer);
                    let opened = opened.map_err(|error| of_source(job, source, error))?;
                    Reading::Matroska(Box::new(opened))
                }
            },
        };
        readers.push(Reader {
            file: reading,
            source,
            read_by,
            by_cues: false,
            lanes: Lanes::new(job.most_held_bytes),
            stage: ConversionStage::default(),
            feeds: Feeds::default(),
            turn: None,
        });
    }
    // the input gives the title, the chapters, the tags and the
    // attachments, whether a track of it is kept or not
    let of_a_reader = readers.iter().any(|reader| reader.source == 0);
    let piped = job.remuxing(0).is_some();
    let unread = job.reads_mp4(0) || piped || job.reads_one_track_file(0);
    let mut input_alone = match of_a_reader || unread {
        true => None,
        false => {
            let input = Watched::new(File::open(job.input())?, &watch);
            Some(MatroskaFile::open(input)?)
        }
    };
    let input = match (movies.first().and_then(Option::as_ref), &mut input_alone) {
        (Some(movie), _) => Input::Mp4(movie),
        (None, Some(file)) => Input::Alone(file),
        (None, None) if of_a_reader && !job.reads_one_track_file(0) => Input::OfAReader,
        (None, None) => Input::Unread,
    };
    // the entry of a bake's track goes into the head
    begin_bakes(job, &mut readers, &movies, &watch)?;
    let Start {
        head,
        mut tracks,
        mut warnings,
    } = start(job, &mut readers, input, how)?;
    drop(input_alone);
    // a reader that goes by the cue points sees no block of another track,
    // and so none before 0. A reader of its file that reads the clusters
    // meets such a block for it. Without one it looks ahead itself
    let walked: Vec<usize> = (readers.iter().filter(|reader| !reader.by_cues))
        .map(|reader| reader.source)
        .collect();
    for reader in &mut readers {
        let source = reader.source;
        let looks = how.looked || (reader.by_cues && !walked.contains(&source));
        let Some(file) = reader.file.matroska_mut() else {
            continue;
        };
        if looks {
            let moved = file.moved_by();
            moved.map_err(|error| of_source(job, source, error))?;
        } else {
            file.look_as_blocks_are_read();
        }
    }

    // a reader that goes by the cue points jumps from one block of its
    // tracks to the next, so its place says nothing of how far the mux has
    // come. The readers that read their files through tell that
    let read_through = readers.iter().filter(|reader| !reader.by_cues);
    let read_through: u64 = read_through.map(|reader| reader.file.file_length()).sum();
    if read_through > 0 {
        let by_cues = readers.iter().filter(|reader| reader.by_cues);
        for file in by_cues.filter_map(|reader| reader.file.matroska()) {
            file.get_ref().tell_nothing();
        }
        watch.reads_in_all(read_through);
    }

    start_bakes(job, &mut readers)?;
    start_encodes(
        job,
        on.ffmpeg,
        on.coders,
        on.left_hardware,
        &watch,
        &mut readers,
    )?;

    let output = BufWriter::with_capacity(WRITE_BUFFER, File::create(&job.output)?);
    let mut muxer = Muxer::start(output, head)?;
    watch.telling.set(true);
    let merged = merge(job, &mut readers, &mut tracks, &mut muxer);
    // the read a cue point led astray fails. The file's blocks may be whole
    // all the same, so it is read again without its cue points
    let astray = |reader: &&Reader| {
        let file = reader.file.matroska();
        file.is_some_and(MatroskaFile::a_cue_point_led_astray)
    };
    if let Some(reader) = readers.iter().find(astray) {
        return Ok(Ended::AtACuePointAstray(reader.source));
    }
    if !merged? {
        return Ok(Ended::AtABlockBefore0);
    }

    for reader in &mut readers {
        reader.feeds.end();
        if let Reading::Encoded(read) = &mut reader.file {
            warnings.extend(read.finish()?);
        }
        warnings.extend(reader.stage.finish(job, reader.source)?);
        let mut met = reader.stage.take_reader_warnings();
        met.extend(reader.file.take_warnings());
        let named = |warning: String| match job.path_of(reader.source) {
            Some(path) if reader.source > 0 => {
                let name = path.file_name().unwrap_or(path.as_os_str());
                format!("{}: {warning}", name.to_string_lossy())
            }
            _ => warning,
        };
        for warning in met.into_iter().map(named) {
            // a file read twice says the same of itself twice
            if !warnings.contains(&warning) {
                warnings.push(warning);
            }
        }
    }

    let finished = muxer.finish()?;
    finished.output.into_inner()?;
    // the statistics the output states are the muxer's own count. This
    // one is of what the readers gave
    let counted = finished.tracks.iter().map(|track| Given {
        frames: track.frames,
        bytes: track.bytes,
    });
    let mut taps = Vec::new();
    for (track, counted) in tracks.into_iter().zip(counted) {
        let given = track.written.given;
        if counted != given {
            return Err(MuxError::Failed(format!(
                "the source gave {} frames of {} bytes of track {}, and the output counts {} of \
                 {}",
                given.frames, given.bytes, track.planned.label, counted.frames, counted.bytes
            )));
        }
        taps.extend(track.written.tap);
    }
    for tap in taps {
        warnings.extend(tap.finish()?);
    }
    watch.tell_the_end();

    Ok(Ended::Whole(warnings))
}

/// `mux` as a step of a job. A job with an encode resolves its decoder and
/// its encoders first (`resolve_coders`). The job is told their names
pub(crate) fn run(job: &Mux, tools: &Tools, sink: &Sink) -> Result<JobOutcome, JobError> {
    let encoders: Vec<CodecEncoder> = (job.encodings())
        .filter_map(|encoding| encoding.run.encoder)
        .collect();
    let decoded: Vec<VideoCodec> = (job.encodings())
        .filter_map(|encoding| Some(encoding.run.decoded?.codec))
        .collect();
    let coders = resolve_coders(tools, &encoders, &decoded, sink)?;

    run_on(job, &tools.ffmpeg, &coders, sink)
}

/// `run` on `coders`, the coders resolved for the job. The job hears once
/// that ffmpeg left a hardware decoder for its software one, as soon as
/// the mux tells its progress after it
fn run_on(
    job: &Mux,
    ffmpeg: &ToolProgram,
    coders: &StepCoders,
    sink: &Sink,
) -> Result<JobOutcome, JobError> {
    let hardware = (coders.decoder.as_ref()).and_then(|decoder| decoder.hardware.as_ref());
    let left_hardware = Arc::new(AtomicBool::new(false));
    let fallback_named = AtomicBool::new(false);
    let fell_back = || {
        if let Some(hardware) = hardware
            && left_hardware.load(Relaxed)
            && !fallback_named.swap(true, Relaxed)
        {
            sink.decoder(hardware.fallback_name());
        }
    };
    let mut progress = |share| {
        sink.progress(share);
        fell_back();
    };
    let muxed = mux_on_coders(
        job,
        ffmpeg,
        coders,
        &left_hardware,
        &mut progress,
        sink.cancel(),
    );
    // every ffmpeg has exited, and its log has been read
    fell_back();

    // a failure is worded by the step's title
    let work = job.work();
    match muxed {
        Ok(warnings) => Ok(job_outcome(warnings, sink)),
        Err(MuxError::Cancelled) => Err(JobError::Cancelled),
        Err(MuxError::Io(error)) => Err(match work {
            MuxWork::Pass { .. } => JobError::ConversionIo(error),
            MuxWork::Encode => JobError::EncodeIo(error),
            MuxWork::Remux => JobError::MuxIo(error),
        }),
        Err(MuxError::Encode(failure)) => Err(JobError::Failed {
            code: failure.code,
            errors: failure.errors,
        }),
        Err(error) => {
            let message = error.to_string();
            sink.error(message.clone());
            let errors = vec![message];
            Err(match work {
                MuxWork::Pass { .. } => JobError::Conversion { errors },
                MuxWork::Encode => JobError::Encode { errors },
                MuxWork::Remux => JobError::Mux { errors },
            })
        }
    }
}
