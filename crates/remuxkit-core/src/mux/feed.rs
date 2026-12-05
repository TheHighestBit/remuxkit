use std::cell::RefCell;
use std::io::{self, BufWriter};
use std::num::NonZeroU64;
use std::process::ChildStdin;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use muxkit::{Packet, PacketBuf, PacketFeed, TrackEntry};

use super::encoded::{carry_failed, with_short_clusters};
use super::reading::{ReadBy, Reader, Reading, reader_of};
use super::{Mux, MuxError};
use crate::backends::ffmpeg::fed_encode::{EncodeRun, FedEncode, StepCoders, run_on_coders};
use crate::dovi::{Carry, Failure, SplicedCarry};
use crate::tools::ToolProgram;
use crate::watched::Watch;

/// The bytes of a feed that go to ffmpeg's stdin in one write at the most.
/// A packet of TrueHD is some 60 bytes, and 1200 of them make a second. A
/// write each took a film's encode to FLAC 12.4 million writes [measured].
/// ffmpeg wakes for each write. A film's TrueHD fed in writes of 64 KiB
/// took ffmpeg a tenth more processor time than in writes of 256 KiB
/// [measured]
const FEED_BUFFER: usize = 256 << 10;

/// The most media time a feed holds back from ffmpeg. A sound of a low
/// bitrate fills `FEED_BUFFER` slowly. The read's other packets wait in
/// memory for as long as the encode lacks its sound
const FEED_SPAN: Duration = Duration::from_secs(1);

/// What the read of a fed track and the encode it feeds share
pub(super) struct FedState {
    /// ffmpeg's stdin. `None` once the feed has ended, or once ffmpeg
    /// stopped reading it
    pub(super) feed: Option<PacketFeed<BufWriter<ChildStdin>>>,
    /// Whether ffmpeg stopped reading its feed before the feed ended
    pub(super) stopped: bool,
    /// The packets fed
    pub(super) fed: u64,
    /// The time of the first packet fed
    pub(super) first_fed: Option<Duration>,
    /// The time of the packet fed when the feed last went to ffmpeg
    flushed_at: Duration,
    /// The bytes of the read's other packets that were read ahead and wait,
    /// since the fed track's last packet
    pub(super) waiting_since_fed: u64,
    /// The carry of the fed track's metadata into the encoded frames. It
    /// takes each fed frame as it is fed
    pub(super) carry: Option<SplicedCarry<PacketBuf>>,
    /// The failure of the carry with a fed frame. The encode's reader
    /// gives it
    pub(super) carry_failed: Option<Failure>,
    /// Whether the fed track has ended
    pub(super) ended: bool,
}

impl FedState {
    /// The state of a feed written to `feed`, with `carry` where the encode
    /// carries the fed track's metadata
    pub(super) fn new(
        feed: PacketFeed<BufWriter<ChildStdin>>,
        carry: Option<SplicedCarry<PacketBuf>>,
    ) -> FedState {
        FedState {
            feed: Some(feed),
            ..FedState::without_ffmpeg(carry)
        }
    }

    /// The state of a track fed to `carry` alone, which carries its
    /// metadata into a stream on disk
    pub(super) fn without_ffmpeg(carry: Option<SplicedCarry<PacketBuf>>) -> FedState {
        FedState {
            feed: None,
            stopped: false,
            fed: 0,
            first_fed: None,
            flushed_at: Duration::ZERO,
            waiting_since_fed: 0,
            carry,
            carry_failed: None,
            ended: false,
        }
    }

    /// Writes `packet` to ffmpeg's stdin, through the feed's buffer. Blocks
    /// while ffmpeg is busy. A write that fails means that ffmpeg stopped
    /// reading. The feed then ends, and the encode's reader fails the encode
    /// once its stream ends
    fn feed(&mut self, packet: &Packet<'_>) {
        self.fed += 1;
        self.first_fed.get_or_insert(packet.time);
        self.waiting_since_fed = 0;
        if let Some(carry) = &mut self.carry
            && self.carry_failed.is_none()
        {
            let time = u64::try_from(packet.time.as_nanos()).unwrap_or(u64::MAX);
            for frame in packet.frames.iter() {
                if let Err(failure) = carry.source_frame(time, frame) {
                    self.carry_failed = Some(failure);
                }
            }
        }

        let Some(feed) = &mut self.feed else {
            return;
        };
        let due = packet.time.saturating_sub(self.flushed_at) >= FEED_SPAN;
        let written = feed.packet(packet).and_then(|()| match due {
            true => feed.flush(),
            false => Ok(()),
        });
        if due {
            self.flushed_at = packet.time;
        }
        if written.is_err() {
            self.feed = None;
            self.stopped = true;
        }
    }

    /// Ends the feed. ffmpeg then writes the frames it held, ends its
    /// stream and exits. The carry learns that the fed track has ended
    pub(super) fn end(&mut self) {
        self.ended = true;
        if let Some(feed) = self.feed.take() {
            let flushed: io::Result<BufWriter<ChildStdin>> = feed.finish();
            // a stdin that is dropped is closed
            self.stopped |= flushed.is_err();
        }
        if let Some(carry) = &mut self.carry
            && self.carry_failed.is_none()
            && let Err(failure) = carry.end_source()
        {
            self.carry_failed = Some(failure);
        }
    }
}

/// A fed track of one read of a file
struct Fed {
    /// Its number in its file
    number: u64,
    /// Whether the output also keeps the track as the read gives it
    kept: bool,
    /// How a message names the track: `video #0`
    label: String,
    state: Rc<RefCell<FedState>>,
}

/// The fed tracks of one read of a file. Each packet of a fed track is fed
/// as the read reads it, in the file's order
#[derive(Default)]
pub(super) struct Feeds {
    fed: Vec<Fed>,
    /// Whether every feed has ended
    ended: bool,
}

impl Feeds {
    /// Feeds track `number` of the read to `state`'s encode. `kept` says
    /// whether the output also keeps the track as the read gives it.
    /// `label` is how a message names the track
    pub(super) fn add(
        &mut self,
        number: u64,
        kept: bool,
        label: String,
        state: Rc<RefCell<FedState>>,
    ) {
        self.fed.push(Fed {
            number,
            kept,
            label,
            state,
        });
    }

    /// How a message names the first fed track. `None` without one
    pub(super) fn first_label(&self) -> Option<&str> {
        self.fed.first().map(|fed| fed.label.as_str())
    }

    /// Whether the read feeds track `number` to an encode
    pub(super) fn feeds(&self, number: u64) -> bool {
        self.fed.iter().any(|fed| fed.number == number)
    }

    /// Whether the read feeds track `number` to an encode, and the output
    /// does not keep the track as the read gives it
    pub(super) fn only_feeds(&self, number: u64) -> bool {
        let fed = self.fed.iter().filter(|fed| fed.number == number);

        self.feeds(number) && fed.clone().all(|fed| !fed.kept)
    }

    /// Feeds `packet`, a packet of track `number` the read has read, to
    /// each encode of the track. A packet of another track that is read
    /// ahead, and that the read holds, is noted as one that waits behind
    /// each encode. A packet that is only fed to another encode is not held
    pub(super) fn feed(&mut self, number: u64, packet: &Packet<'_>, read_ahead: bool) {
        let held = read_ahead && !self.only_feeds(number);
        let bytes = packet.frames.iter().map(|frame| frame.len() as u64).sum();
        for fed in &mut self.fed {
            let mut state = fed.state.borrow_mut();
            if fed.number == number {
                state.feed(packet);
            } else if held {
                state.waiting_since_fed = state.waiting_since_fed.saturating_add(bytes);
            }
        }
    }

    /// Ends each feed at the read's end
    pub(super) fn end(&mut self) {
        if self.ended {
            return;
        }

        self.ended = true;
        for fed in &self.fed {
            fed.state.borrow_mut().end();
        }
    }
}

/// Starts the encode of each reader of `readers` that reads one, on
/// `coders`. The reader of its fed track feeds it. ffmpeg's log sets
/// `left_hardware` once a hardware decoder failed to start. `watch` kills
/// each ffmpeg at a cancel
pub(super) fn start_encodes(
    job: &Mux,
    ffmpeg: &ToolProgram,
    coders: &StepCoders,
    left_hardware: &Arc<AtomicBool>,
    watch: &Watch,
    readers: &mut [Reader<'_, '_, '_>],
) -> Result<(), MuxError> {
    for at in 0..readers.len() {
        let Reading::Encoded(read) = &readers[at].file else {
            continue;
        };
        let Some(encoding) = job.encoding(readers[at].source) else {
            continue;
        };
        let gone = || {
            MuxError::Failed(format!(
                "the source no longer has track {}",
                encoding.run.label
            ))
        };
        let fed = read.fed_reader.ok_or_else(gone)?;
        let (fed_source, fed_read_by) = (readers[fed].source, readers[fed].read_by);
        let (entry, scale) = fed_entry(&readers[fed].file, encoding.fed_number).ok_or_else(gone)?;
        let carry = match &encoding.carry {
            Some(carry) => Some(begun_carry(carry, &entry)?),
            None => None,
        };

        let hardware = (coders.decoder.as_ref()).and_then(|decoder| decoder.hardware.as_ref());
        let started = run_on_coders(encoding.run.clone(), hardware, coders.encoder.as_ref());
        let run = EncodeRun {
            args: with_short_clusters(&started.run.args),
            ..started.run
        };
        let spawned = FedEncode::spawn(
            ffmpeg,
            &started.coder_args,
            &run,
            started.fallback,
            left_hardware,
        );
        let (process, stdin, returned) = spawned.map_err(MuxError::Encode)?;
        for child in process.children() {
            watch.kill_at_cancel(&child);
        }
        // the buffer goes to ffmpeg once it is full, and at the feed's end.
        // The mux waits on ffmpeg only after that end
        let stdin = BufWriter::with_capacity(FEED_BUFFER, stdin);
        let feed = PacketFeed::new(stdin, &entry, crate::APP, scale)?;

        let state = Rc::new(RefCell::new(FedState::new(feed, carry)));
        let kept = kept_as_read(job, (fed_source, fed_read_by), encoding.fed_number);
        let label = encoding.run.label.clone();
        let fed_number = encoding.fed_number;
        readers[fed]
            .feeds
            .add(fed_number, kept, label, Rc::clone(&state));
        if let Reading::Encoded(read) = &mut readers[at].file {
            read.start(process, returned, state, entry);
        }
    }

    Ok(())
}

/// `carry` begun for a source track whose entry is `fed`. The carry learns
/// how the source frames are split
pub(super) fn begun_carry(
    carry: &Carry,
    fed: &TrackEntry,
) -> Result<SplicedCarry<PacketBuf>, MuxError> {
    let mut spliced = SplicedCarry::begin(carry).map_err(carry_failed)?;
    if let Some(codec_private) = fed.codec_private() {
        spliced
            .source_codec_private(codec_private)
            .map_err(carry_failed)?;
    }

    Ok(spliced)
}

/// Whether the output keeps track `number` of the read `read` of a file as
/// that read gives it
pub(super) fn kept_as_read(job: &Mux, read: (usize, ReadBy), number: u64) -> bool {
    (job.tracks.iter().enumerate()).any(|(place, track)| {
        reader_of(job, place) == read && track.source == read.0 && track.number == number
    })
}

/// The entry of track `number` of `file`, and the ticks its feed counts in.
/// A Matroska file's track is fed at its file's ticks, as the copy feeds it:
/// ffmpeg times the frames of sound by the ticks of its input. A track of
/// another file is fed at 1 ns, as its reader times it
pub(super) fn fed_entry(
    file: &Reading<'_, '_, '_>,
    number: u64,
) -> Option<(TrackEntry, NonZeroU64)> {
    match file {
        Reading::Matroska(file) => {
            let mut entries = file.tracks().iter();
            let entry = entries.find(|entry| entry.number() == Some(number))?;
            let scale = NonZeroU64::new(file.info().timestamp_scale)?;
            Some((entry.clone(), scale))
        }
        Reading::Mp4(track) => Some((track.entry().clone(), NonZeroU64::MIN)),
        Reading::Piped(file) => Some((file.entry(number)?.clone(), NonZeroU64::MIN)),
        Reading::OneTrack(file) => Some((file.entry().clone(), NonZeroU64::MIN)),
        Reading::Encoded(_) => None,
    }
}
