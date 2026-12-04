use std::time::Duration;

use muxkit::{Frames, Packet, PacketBuf, TrackEntry, id};

use super::ssa::{
    FirstEventField, first_event_field, ssa_codec_id, ssa_event_as_mkvmerge_writes_it,
    ssa_header_as_mkvmerge_writes_it,
};
use super::ssa_event_order::with_the_scripts_format_lines;
use super::subrip::subrip_cue_as_mkvmerge_writes_it;
use super::vobsub::vobsub_display_time;
use super::windows_1252::utf8_of_windows_1252;

/// A file of subtitles that ffmpeg reads. The output takes its tracks as
/// mkvmerge writes a file of its kind
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PipedSubtitles {
    /// A SubRip file. Its text is read as Windows-1252 where
    /// `windows_1252` says so, and as ffmpeg gives it otherwise
    SubRip { windows_1252: bool },
    /// An SSA or ASS script. Its text is read as Windows-1252 where
    /// `windows_1252` says so, and as ffmpeg gives it otherwise
    Ssa { windows_1252: bool },
    /// A VobSub index, whose `.sub` file lies beside it
    VobSub,
}

/// The packets of a piped file of subtitles as mkvmerge writes them. The
/// read of the pipe takes each packet one ahead of the output, since a rule
/// may leave it out
pub(super) struct SubtitlesAhead {
    file: PipedSubtitles,
    /// The first field of a script's events
    first_event_field: FirstEventField,
    /// The track of the packet read ahead, by its number in the pipe.
    /// `None` where no packet is read ahead
    ahead: Option<u64>,
    held: PacketBuf,
}

impl SubtitlesAhead {
    /// The rules of `file`. `entries` are the entries of its tracks as the
    /// output takes them. A script's entry takes mkvmerge's CodecID and
    /// CodecPrivate. Fails for a script whose events ffmpeg reads in
    /// another order of fields (`first_event_field`).
    ///
    /// `format_lines` are the script's own `Format:` lines of `[Events]`,
    /// where ffmpeg read a copy with lines in its order in their place. The
    /// CodecPrivate holds the script's own lines, as mkvmerge writes it
    pub(super) fn new(
        file: PipedSubtitles,
        entries: &mut [TrackEntry],
        format_lines: &[Vec<u8>],
    ) -> Result<SubtitlesAhead, String> {
        let mut first = FirstEventField::Layer;
        if let PipedSubtitles::Ssa { windows_1252 } = file {
            for entry in entries {
                let written = entry.codec_private().unwrap_or_default();
                let as_utf8 = |text: &[u8]| match windows_1252 {
                    true => utf8_of_windows_1252(text),
                    false => text.to_vec(),
                };
                let header = as_utf8(written);
                let own = as_utf8(&with_the_scripts_format_lines(written, format_lines));
                first = first_event_field(&header)?;
                let codec_id = ssa_codec_id(&header);
                entry.set_child(id::CODEC_ID, Some(codec_id.as_bytes()));
                let private = ssa_header_as_mkvmerge_writes_it(&own);
                entry.set_child(id::CODEC_PRIVATE, Some(&private));
            }
        }

        Ok(SubtitlesAhead {
            file,
            first_event_field: first,
            ahead: None,
            held: PacketBuf::default(),
        })
    }

    /// The track of the packet read ahead, by its number in the pipe, and
    /// the packet's time. `None` where no packet is read ahead
    pub(super) fn ahead(&self) -> Option<(u64, Duration)> {
        let number = self.ahead?;

        Some((number, self.held.as_packet().time))
    }

    /// Reads `packet` of track `number` of the pipe ahead, as mkvmerge
    /// writes it. `false` for a packet mkvmerge leaves out.
    ///
    /// A packet of a lace is taken as it is. ffmpeg writes no lace of
    /// subtitles
    pub(super) fn read_ahead(&mut self, number: u64, packet: &Packet<'_>) -> bool {
        let mut made = *packet;
        let Some(frame) = packet.frames.only() else {
            self.hold(number, &made);
            return true;
        };

        let text = |windows_1252: bool| match windows_1252 {
            true => utf8_of_windows_1252(frame),
            false => frame.to_vec(),
        };
        let written = match self.file {
            PipedSubtitles::SubRip { windows_1252 } => {
                subrip_cue_as_mkvmerge_writes_it(&text(windows_1252), packet.duration)
            }
            PipedSubtitles::Ssa { windows_1252 } => Some(ssa_event_as_mkvmerge_writes_it(
                &text(windows_1252),
                self.first_event_field,
            )),
            // ffmpeg gives an index entry that points at another stream's
            // pack as a packet of no bytes. It holds no sub-picture unit
            PipedSubtitles::VobSub if frame.is_empty() => return false,
            PipedSubtitles::VobSub => {
                // ffmpeg's stream states no duration of a VobSub packet
                if let Some(shown) = vobsub_display_time(frame) {
                    made.duration = Some(shown);
                    made.keep_duration = true;
                }
                self.hold(number, &made);
                return true;
            }
        };
        let Some(written) = written else {
            return false;
        };

        made.frames = Frames::one(&written);
        self.hold(number, &made);

        true
    }

    fn hold(&mut self, number: u64, packet: &Packet<'_>) {
        self.held.hold(packet);
        self.ahead = Some(number);
    }

    /// The packet read ahead, with its track's number in the pipe. It is
    /// given once
    pub(super) fn take(&mut self) -> Option<(u64, Packet<'_>)> {
        let number = self.ahead.take()?;

        Some((number, self.held.as_packet()))
    }
}
