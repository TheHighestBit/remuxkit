use std::io::{self, Seek};

use muxkit::{Muxer, Packet};

use super::queue::Turn;
use super::reading::{Reader, Reading};
use super::start::Kept;
use super::{Mux, MuxError, of_source};

/// Writes the packets of `tracks` that `readers` give into `muxer`, in the
/// order of their times. `false` once a reader meets a block before 0 that
/// it did not look for
pub(super) fn merge<W: io::Write + Seek>(
    job: &Mux,
    readers: &mut [Reader<'_, '_, '_>],
    tracks: &mut [Kept<'_>],
    muxer: &mut Muxer<W>,
) -> Result<bool, MuxError> {
    for (place, reader) in readers.iter_mut().enumerate() {
        reader.turn = turn_of(job, place, reader, tracks)?;
    }
    loop {
        // an encode gives what ffmpeg wrote since, whatever turn comes
        let most_waiting = job.most_held_bytes / 4;
        for (place, reader) in readers.iter_mut().enumerate() {
            let Reading::Encoded(read) = &mut reader.file else {
                continue;
            };
            read.take_returned()?;
            read.let_go_past(most_waiting);
            let ivf_rate = job
                .encoding(reader.source)
                .and_then(|encoding| encoding.ivf_rate);
            for (track, entry) in read.take_late_entries() {
                let Kept {
                    planned, written, ..
                } = &mut tracks[track];
                written.take_entry(muxer, planned, entry, ivf_rate)?;
            }
            reader.turn = turn_of(job, place, reader, tracks)?;
        }

        // the reader whose turn comes first. One file is written in its
        // own order, and several are merged by time
        let mut first: Option<(usize, i128)> = None;
        for (place, reader) in readers.iter().enumerate() {
            if let Some(turn) = &reader.turn
                && first.is_none_or(|(_, earliest)| turn.time() < earliest)
            {
                first = Some((place, turn.time()));
            }
        }
        let Some((place, _)) = first else {
            break;
        };

        if let Some(Turn::Await { .. }) = readers[place].turn {
            take_more_of_an_encode(job, readers, place, tracks)?;
            continue;
        }
        let Reader {
            file,
            source,
            lanes,
            stage,
            feeds,
            turn,
            ..
        } = &mut readers[place];
        let source = *source;
        match turn.take() {
            Some(Turn::Queued { lane, .. }) => {
                if let Some(held) = lanes.take(lane) {
                    let track = &mut tracks[held.track];
                    track.written.write(muxer, &held.packet.as_packet())?;
                    lanes.give_back(held.packet);
                }
            }
            // the packet goes out as it is read, or waits in its lane for
            // a lane that holds nothing yet
            Some(read @ (Turn::Read { .. } | Turn::Hold { .. })) => {
                let next = stage.next_packet(file, lanes, feeds, job, source)?;
                // a file has few tracks, and a list of them is searched
                // faster than a map is
                let number = next.as_ref().map(|(number, _)| *number);
                let of_reader =
                    |track: &Kept| track.reader == place && Some(track.planned.number) == number;
                let index = tracks.iter().position(of_reader);
                if let (Some((_, packet)), Some(index)) = (next, index) {
                    let Kept {
                        planned,
                        lane,
                        synced,
                        written,
                        ..
                    } = &mut tracks[index];
                    let label = &planned.label;
                    let named = |why: String| MuxError::Failed(format!("track {label}: {why}"));
                    // a packet a sync puts before 0 is left out
                    let placed = match synced {
                        Some(synced) => synced.packet(&packet).map_err(named)?,
                        None => Some(packet),
                    };
                    // a lace that a sync cuts at 0 starts with its first
                    // frame that is kept, later than the turn it was read
                    // on. It waits in its lane for the turn of that time
                    let lands_after = |packet: &Packet<'_>, turn: i128| {
                        i128::try_from(packet.time.as_nanos()).is_ok_and(|lands| lands > turn)
                    };
                    let waits = match (&placed, read) {
                        (Some(_), Turn::Hold { .. }) => true,
                        (Some(packet), Turn::Read { time }) => lands_after(packet, time),
                        _ => false,
                    };
                    match placed {
                        Some(packet) if waits => {
                            let held = lanes.hold(*lane, index, &packet);
                            held.map_err(|why| of_source(job, source, MuxError::Failed(why)))?;
                        }
                        Some(packet) => written.write(muxer, &packet)?,
                        None => {}
                    }
                }
            }
            Some(Turn::Await { .. }) | None => {}
        }
        let reader = &mut readers[place];
        if reader.file.met_a_block_before_0() {
            return Ok(false);
        }
        reader.turn = turn_of(job, place, reader, tracks)?;
        // ffmpeg ends its stream once its feed ends
        if reader.turn.is_none() {
            reader.feeds.end();
        }
    }

    // the block may be a dropped track's, behind the last packet given
    Ok(!readers.iter().any(|r| r.file.met_a_block_before_0()))
}

/// What the output takes next of `reader`, the reader at `place`: its next
/// packet, a packet one of its lanes holds, or nothing until more of it is
/// read. `None` at its end
fn turn_of(
    job: &Mux,
    place: usize,
    reader: &mut Reader<'_, '_, '_>,
    tracks: &[Kept],
) -> Result<Option<Turn>, MuxError> {
    let source = reader.source;
    let time = reader.stage.next_time(&mut reader.file, job, source)?;
    let number = reader.stage.next_track(&mut reader.file, job, source)?;
    let next = time.zip(number).map(|(time, number)| {
        let of_reader = |track: &&Kept| track.reader == place && track.planned.number == number;
        let lane = tracks.iter().find(of_reader).map_or(0, |track| track.lane);
        (lane, time)
    });
    let turn = reader.lanes.turn(next);
    // an encode none of whose packets is back may still give one ahead of
    // every packet that is known. The mux waits for it where its feed has a
    // packet and what waits behind it is within its bound
    let Reading::Encoded(read) = &reader.file else {
        return Ok(turn);
    };
    if next.is_some() || read.is_done() {
        return Ok(turn);
    }
    let bound = match read.awaited_from() {
        Some(from) => reader.lanes.earliest_in_a_lane(from),
        None => i128::MAX,
    };
    let awaited = Turn::Await { bound };

    Ok(match turn {
        Some(turn) if turn.time() <= bound => Some(turn),
        _ => Some(awaited),
    })
}

/// Takes more of the encode the reader at `place` reads, which the mux
/// waits for: what ffmpeg wrote since, or else one more packet of the read
/// of its fed track, which is fed. Once that read has ended, the feed has
/// ended, and the mux waits for ffmpeg to write the rest. The packet read
/// ahead waits for its turn
fn take_more_of_an_encode(
    job: &Mux,
    readers: &mut [Reader<'_, '_, '_>],
    place: usize,
    tracks: &[Kept],
) -> Result<(), MuxError> {
    let Reading::Encoded(read) = &mut readers[place].file else {
        return Ok(());
    };
    let Some(fed) = read.fed_reader.filter(|_| read.feeds_on()) else {
        read.wait_for_returned()?;
        return Ok(());
    };

    let reader = &mut readers[fed];
    let source = reader.source;
    let (file, lanes, feeds) = (&mut reader.file, &mut reader.lanes, &mut reader.feeds);
    if !reader
        .stage
        .read_one_ahead(file, lanes, feeds, job, source)?
    {
        feeds.end();
    }
    reader.turn = turn_of(job, fed, reader, tracks)?;

    Ok(())
}
