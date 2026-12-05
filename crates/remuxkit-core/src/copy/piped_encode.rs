use std::io::{self, BufRead as _, BufReader, Write as _};
use std::process::{Child, ChildStdin, ChildStdout};
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex};

use muxkit::copy::Copier;
use muxkit::{Encoded, EncodedBlock, EncodedStream, FeedPart};

use super::{Encoding, Failure};
use crate::backends::ffmpeg::fed_encode::{FedEncode, RunOnCoders};
use crate::dovi::{self, FfmpegIvf, SplicedCarry, SplicedGpuStreamPatch};
use crate::raw_frames::lock_child;
use crate::tools::ToolProgram;

/// What the reader thread sends. It is the next entry or block of the
/// encoded stream, or the error that stopped the reading
type Returned = Result<Encoded, muxkit::Error>;

/// The running ffmpegs of one `Encoding`, the stdin the copy feeds, and
/// the copy's own read of their encoded stream
pub(super) struct PipedEncode {
    fed: u64,
    /// How a message names the fed track: `video #0`
    name: String,
    /// What rewrites each returned block before the block is spliced.
    /// `None` splices the blocks as ffmpeg returned them
    rewrite: Option<FrameRewrite>,
    fed_block_count: u64,
    returned_block_count: u64,
    /// `None` once the feed has ended
    stdin: Option<ChildStdin>,
    returned: Receiver<Returned>,
    /// The encoded stream has ended, and the copier has been told
    stream_ended: bool,
    /// The ffmpeg fed the track, and the one that rewraps its stream
    process: FedEncode,
    /// The AV1 files of their own that ffmpeg writes
    ivfs: Vec<FfmpegIvf>,
}

/// What writes into the frames an encode returns
enum FrameRewrite {
    /// The carry of the fed track's metadata
    Carry(Box<SplicedCarry<EncodedBlock>>),
    /// The patch of a GPU encode that carries nothing dynamic
    GpuStreamPatch(SplicedGpuStreamPatch),
}

/// Kills the ffmpegs of one `PipedEncode` from another thread
pub(super) struct Killer(Vec<Arc<Mutex<Child>>>);

impl Killer {
    pub(super) fn kill(&self) {
        for child in &self.0 {
            let _ = lock_child(child).kill();
        }
    }
}

impl PipedEncode {
    /// Starts the ffmpegs of `encoding` as `started` says. `carry` is the
    /// carry of the fed track, when it has one. ffmpeg's log sets
    /// `left_hardware` once its hardware decoder failed to start
    pub(super) fn spawn(
        ffmpeg: &ToolProgram,
        started: RunOnCoders,
        encoding: &Encoding,
        carry: Option<SplicedCarry<EncodedBlock>>,
        left_hardware: &Arc<AtomicBool>,
    ) -> Result<PipedEncode, Failure> {
        let RunOnCoders {
            run,
            coder_args,
            fallback,
        } = started;
        let spawned = FedEncode::spawn_reading_stdout(
            ffmpeg,
            &coder_args,
            &run,
            fallback,
            left_hardware,
            read_stream,
        );
        // an ffmpeg that did not start fails the copy with its one line
        let (process, stdin, returned) =
            spawned.map_err(|failure| dovi::Failure::Stream(failure.errors.concat()))?;

        Ok(PipedEncode {
            fed: encoding.fed,
            name: encoding.name(),
            rewrite: carry
                .map(|carry| FrameRewrite::Carry(Box::new(carry)))
                .or_else(|| {
                    let patch = (encoding.gpu_stream_patch).zip(encoding.encoder);
                    let spliced = patch
                        .map(|(patch, encoder)| SplicedGpuStreamPatch::new(patch, encoder.codec));
                    spliced.map(FrameRewrite::GpuStreamPatch)
                }),
            fed_block_count: 0,
            returned_block_count: 0,
            stdin: Some(stdin),
            returned,
            stream_ended: false,
            process,
            ivfs: encoding.ivfs.clone(),
        })
    }

    /// The input number of the track ffmpeg is fed
    pub(super) fn fed(&self) -> u64 {
        self.fed
    }

    pub(super) fn killer(&self) -> Killer {
        Killer(self.process.children())
    }

    /// Writes `part`, the next part of the feed, to ffmpeg's stdin. Blocks
    /// while ffmpeg is busy. A write fails when ffmpeg has stopped reading,
    /// and that fails the copy. The carry takes the part's frames first,
    /// so it knows each frame before ffmpeg can return it. `copier` is
    /// the copy the part came from
    pub(super) fn feed(&mut self, part: &FeedPart, copier: &Copier) -> Result<(), Failure> {
        self.fed_block_count += part.block_count;
        if let Some(FrameRewrite::Carry(carry)) = &mut self.rewrite {
            if !carry.has_source_codec_private() && !part.frames.is_empty() {
                let Some(codec_private) = copier.fed_codec_private(self.fed)? else {
                    let missing = format!("{} has no codec private data", self.name);
                    return Err(dovi::Failure::Stream(missing).into());
                };
                carry.source_codec_private(codec_private)?;
            }

            let tick = copier.timestamp_scale();
            for (time, frame) in &part.frames {
                carry.source_frame(time.saturating_mul(tick), frame)?;
            }
        }

        let Some(stdin) = &mut self.stdin else {
            let ended = format!("track {} has a block after its feed ended", self.fed);
            return Err(dovi::Failure::Stream(ended).into());
        };

        if stdin.write_all(&part.bytes).is_err() {
            return Err(self.stopped_early());
        }

        Ok(())
    }

    /// Ends the feed. ffmpeg then writes the blocks it kept back, ends its
    /// stream and exits. The carry learns that the source has ended
    pub(super) fn end_feed(&mut self) -> Result<(), Failure> {
        self.close_stdin();
        if let Some(FrameRewrite::Carry(carry)) = &mut self.rewrite {
            carry.end_source()?;
        }

        Ok(())
    }

    /// Closes ffmpeg's stdin. ffmpeg reads that as the end of its feed
    fn close_stdin(&mut self) {
        self.stdin = None;
    }

    /// Gives `copier` the entries and the blocks ffmpeg has returned so
    /// far. Does not wait for more
    pub(super) fn splice_returned(&mut self, copier: &mut Copier) -> Result<(), Failure> {
        while !self.stream_ended {
            match self.returned.try_recv() {
                Ok(returned) => self.splice(returned, copier)?,
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => self.end_stream(copier)?,
            }
        }

        // a frame fed since the last call may have brought the metadata a
        // returned block waited for
        self.splice_carried(copier)
    }

    /// Ends the feed, gives `copier` the rest of the encoded stream and
    /// waits for ffmpeg to exit, and for the ffmpeg that rewraps its
    /// stream. The frames of each AV1 file of its own that ffmpeg wrote
    /// then take the rate of their times (`FfmpegIvf::retime`). Returns the
    /// warnings of the run. An exit code other than 0 fails
    pub(super) fn finish(mut self, copier: &mut Copier) -> Result<Vec<String>, Failure> {
        self.end_feed()?;
        while !self.stream_ended {
            match self.returned.recv() {
                Ok(returned) => self.splice(returned, copier)?,
                Err(_) => self.end_stream(copier)?,
            }
        }

        let (fed, returned) = (self.fed_block_count, self.returned_block_count);
        let missing_blocks = self.process.missing_blocks_warning(fed, returned);
        let mut warnings = self.process.finish()?;
        for ivf in &self.ivfs {
            warnings.extend(ivf.retime()?);
        }

        // a carry gives the leading-frames warning itself, from the
        // frames' times
        match self.rewrite.take() {
            Some(FrameRewrite::Carry(carry)) => warnings.extend(carry.finish()?),
            _ => warnings.extend(missing_blocks),
        }

        Ok(warnings)
    }

    fn splice(&mut self, returned: Returned, copier: &mut Copier) -> Result<(), Failure> {
        match returned {
            Ok(Encoded::Entry { number, mut data }) => {
                if let Some(rewrite) = &mut self.rewrite {
                    let Some(codec_private) = muxkit::codec_private(&data)? else {
                        let name = &self.name;
                        let missing = format!("the encode of {name} has no codec private data");
                        return Err(dovi::Failure::Stream(missing).into());
                    };
                    let patched = match rewrite {
                        FrameRewrite::Carry(carry) => carry.encoded_codec_private(codec_private)?,
                        FrameRewrite::GpuStreamPatch(patch) => {
                            patch.encoded_codec_private(codec_private)?
                        }
                    };
                    // the SPS of the CodecPrivate takes the patch's colour too
                    if let Some(hvcc) = patched {
                        data = muxkit::with_codec_private(&data, &hvcc)?;
                    }
                }

                copier.take_encoded_entry(self.fed, number, &data)?;
            }
            Ok(Encoded::Block(block)) => {
                self.returned_block_count += 1;
                match &mut self.rewrite {
                    Some(FrameRewrite::Carry(carry)) => {
                        let time = block.ticks.saturating_mul(block.timestamp_scale);
                        let frame = block.frame()?.to_vec();
                        carry.returned_frame(time, frame, block);
                        self.splice_carried(copier)?;
                    }
                    Some(FrameRewrite::GpuStreamPatch(patch)) => {
                        let frame = patch.rewrite(block.frame()?)?;
                        copier.splice(self.fed, block.with_frame(&frame, None)?)?;
                    }
                    None => copier.splice(self.fed, block)?,
                }
            }
            Err(error) => return Err(self.stream_failed(error)),
        }

        Ok(())
    }

    /// Gives `copier` each returned block the carry has written its
    /// metadata into. The block takes its source frame's time, in the
    /// input's ticks
    fn splice_carried(&mut self, copier: &mut Copier) -> Result<(), Failure> {
        let Some(FrameRewrite::Carry(carry)) = &mut self.rewrite else {
            return Ok(());
        };
        let tick = copier.timestamp_scale().max(1);
        for carried in carry.take_carried()? {
            let time = carried.source_time / tick;
            let block = carried.block.with_frame(&carried.frame, Some(time))?;
            copier.splice(self.fed, block)?;
        }

        Ok(())
    }

    /// Tells `copier` that the encoded stream has ended. A stream that
    /// ends before its feed does means ffmpeg stopped early. That fails
    /// the copy
    fn end_stream(&mut self, copier: &mut Copier) -> Result<(), Failure> {
        if self.stdin.is_some() {
            return Err(self.stopped_early());
        }

        self.stream_ended = true;
        self.splice_carried(copier)?;
        copier.note_encode_ended(self.fed)?;

        Ok(())
    }

    /// The failure of an ffmpeg that stopped before its feed ended, as
    /// `FedEncode::stopped_early` gives it once the feed is closed
    fn stopped_early(&mut self) -> Failure {
        self.close_stdin();

        self.process.stopped_early().into()
    }

    /// The failure of an encoded stream that cannot be read further
    /// because of `error`. Waits for ffmpeg to exit, and for the rewrap's.
    /// When one failed, the failure is theirs. Otherwise it is `error`
    fn stream_failed(&mut self, error: muxkit::Error) -> Failure {
        self.close_stdin();

        match self.process.stream_failed() {
            Some(failure) => failure.into(),
            None => error.into(),
        }
    }
}

/// Reads the encoded stream on `stdout` to its end and sends what it holds
/// to `found`. A stream that cannot be read further is sent as its error.
/// The rest of `stdout` is then read and dropped, so ffmpeg never waits on
/// a full pipe
fn read_stream(mut stdout: ChildStdout, found: &Sender<Returned>) {
    if let Err(error) = send_stream(&mut stdout, found) {
        let _ = found.send(Err(error));
    }

    let _ = io::copy(&mut stdout, &mut io::sink());
}

/// Sends each entry and block of the encoded stream on `stdout` to `found`
fn send_stream(stdout: &mut ChildStdout, found: &Sender<Returned>) -> Result<(), muxkit::Error> {
    let mut stdout = BufReader::new(stdout);
    // an ffmpeg that only writes extractions writes nothing to its stdout
    if stdout.fill_buf()?.is_empty() {
        return Ok(());
    }

    let mut stream = EncodedStream::open(stdout)?;
    while let Some(next) = stream.next()? {
        // the copy has failed, and no longer takes the stream
        if found.send(Ok(next)).is_err() {
            break;
        }
    }

    Ok(())
}
