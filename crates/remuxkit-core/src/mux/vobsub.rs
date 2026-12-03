use std::time::Duration;

/// The command of a control sequence that ends its commands (DVD-Video,
/// the sub-picture unit's CMD_END)
const END_OF_COMMANDS: u8 = 0xFF;

/// The command of a control sequence that stops the display (STP_DSP)
const STOP_DISPLAY: u8 = 0x02;

/// The command that changes the colour and the contrast of parts of the
/// picture (CHG_COLCON). Its parameters start with their own length, those
/// two bytes counted
const CHANGE_COLOUR_AND_CONTRAST: u8 = 0x07;

/// The ticks of 90 kHz in a step of a control sequence's delay
/// (SP_DCSQ_STM)
const TICKS_PER_DELAY_STEP: u64 = 1024;

/// The ticks of the clock of a delay in a second
const TICKS_PER_SECOND: u64 = 90_000;

/// The bytes of the parameters of `command`, a command of a control
/// sequence that is not CHG_COLCON. `None` for a command DVD-Video does not
/// name
fn parameter_bytes(command: u8) -> Option<usize> {
    match command {
        // FSTA_DSP, STA_DSP and STP_DSP
        0x00..=0x02 => Some(0),
        // SET_COLOR and SET_CONTR
        0x03 | 0x04 => Some(2),
        // SET_DAREA
        0x05 => Some(6),
        // SET_DSPXA
        0x06 => Some(4),
        _ => None,
    }
}

/// How long the picture of the sub-picture unit `spu` is shown: the delay
/// of its control sequence that stops the display. mkvmerge makes a
/// VobSub block last as long. `None` for a unit without such a sequence,
/// and for one that cannot be read.
///
/// A unit starts with its length and the place of its first control
/// sequence. Each sequence starts with its delay and the place of the next.
/// The last names its own place
pub(super) fn vobsub_display_time(spu: &[u8]) -> Option<Duration> {
    let word = |at: usize| Some(u16::from_be_bytes([*spu.get(at)?, *spu.get(at + 1)?]));
    let length = usize::from(word(0)?).min(spu.len());
    let mut sequence = usize::from(word(2)?);
    // each sequence lies after the one before it, so a unit of n bytes has
    // fewer than n
    for _ in 0..length {
        let delay = word(sequence)?;
        let next = usize::from(word(sequence + 2)?);
        let mut at = sequence + 4;
        while at < length {
            let command = spu[at];
            at += 1;
            let parameters = match command {
                END_OF_COMMANDS => break,
                STOP_DISPLAY => {
                    let ticks = u64::from(delay) * TICKS_PER_DELAY_STEP;
                    let nanos = ticks * 1_000_000_000 / TICKS_PER_SECOND;
                    return Some(Duration::from_nanos(nanos));
                }
                CHANGE_COLOUR_AND_CONTRAST => usize::from(word(at)?),
                command => parameter_bytes(command)?,
            };
            at += parameters;
        }
        if next <= sequence {
            return None;
        }

        sequence = next;
    }

    None
}
