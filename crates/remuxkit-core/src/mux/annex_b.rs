use std::io::{self, Read};

/// The bytes read from the stream at a time
pub(super) const READ_BYTES: usize = 1 << 20;

/// The bytes of a start code. A zero byte ahead of it belongs to no unit
const START_CODE: [u8; 3] = [0, 0, 1];

/// Where the read of a unit of `AnnexBUnits` stops
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum UnitEnd {
    /// At the start code of the next unit
    AtAStartCode,
    /// At the stream's end. Nothing says whether the unit is whole
    AtTheStreamsEnd,
    /// Inside the unit, once the bytes it is appended to hold more than the
    /// most they may. The rest of the unit is not read
    PastTheMost,
}

/// A unit that `AnnexBUnits` read
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct UnitRead {
    /// Where the unit starts in the stream, behind its start code
    pub(super) at: u64,
    pub(super) end: UnitEnd,
}

/// The NAL units of a byte stream of ITU-T H.264 or H.265, Annex B: each
/// unit behind a start code. The stream is read forward through a buffer of
/// `READ_BYTES`. A unit longer than the buffer passes through it in parts.
///
/// A unit ends ahead of the next start code. The zero bytes ahead of a start
/// code are no unit's. A unit of no bytes is passed over
pub(super) struct AnnexBUnits<R> {
    stream: R,
    buffer: Vec<u8>,
    /// Where the bytes not yet taken start in `buffer`
    at: usize,
    /// The bytes of the stream ahead of `buffer`
    passed: u64,
    /// Whether `buffer` holds the stream to its end
    read_to_end: bool,
    /// Whether the first start code is found
    started: bool,
    /// The bytes ahead of the first start code, but for the zero bytes in
    /// front of it
    ahead: u64,
    /// The zero bytes in a row that the bytes passed over ahead of the first
    /// start code end with
    zeros: u64,
}

impl<R: Read> AnnexBUnits<R> {
    pub(super) fn new(stream: R) -> AnnexBUnits<R> {
        AnnexBUnits {
            stream,
            buffer: Vec::with_capacity(READ_BYTES),
            at: 0,
            passed: 0,
            read_to_end: false,
            started: false,
            ahead: 0,
            zeros: 0,
        }
    }

    /// The bytes ahead of the stream's first start code, which belong to no
    /// unit. The zero bytes in front of the start code do not count
    pub(super) fn bytes_ahead(&self) -> u64 {
        self.ahead
    }

    /// Appends the bytes of the next unit to `into`. `None` at the stream's
    /// end, with nothing appended. The read stops inside the unit once
    /// `into` holds more than `most` bytes, one read of the stream past them
    /// at the most
    pub(super) fn next_unit(
        &mut self,
        into: &mut Vec<u8>,
        most: usize,
    ) -> io::Result<Option<UnitRead>> {
        if !self.started && !self.find_the_first_start_code()? {
            return Ok(None);
        }

        loop {
            let start = into.len();
            let at = self.passed + self.at as u64;
            let end = self.append_unit(into, most)?;
            if end == UnitEnd::PastTheMost {
                return Ok(Some(UnitRead { at, end }));
            }
            // the zero bytes ahead of the next start code, or of the
            // stream's end
            let whole = into[start..].iter().rposition(|&byte| byte != 0);
            into.truncate(start + whole.map_or(0, |last| last + 1));
            if into.len() > start {
                return Ok(Some(UnitRead { at, end }));
            }
            if end == UnitEnd::AtTheStreamsEnd {
                return Ok(None);
            }
        }
    }

    /// Passes over the bytes ahead of the first start code, and the code.
    /// `false` for a stream without one
    fn find_the_first_start_code(&mut self) -> io::Result<bool> {
        loop {
            let rest = &self.buffer[self.at..];
            if let Some(found) = start_code(rest) {
                self.pass_ahead(found);
                self.at += START_CODE.len();
                self.started = true;
                return Ok(true);
            }
            if self.read_to_end {
                let rest = rest.len();
                self.pass_ahead(rest);
                return Ok(false);
            }

            // the last two bytes may start a start code
            let kept = rest.len().min(START_CODE.len() - 1);
            self.pass_ahead(rest.len() - kept);
            self.read_more()?;
        }
    }

    /// Takes the next `count` bytes as bytes ahead of the first start code
    fn pass_ahead(&mut self, count: usize) {
        let passed = &self.buffer[self.at..self.at + count];
        match passed.iter().rposition(|&byte| byte != 0) {
            Some(last) => {
                self.ahead += self.zeros + last as u64 + 1;
                self.zeros = (count - last - 1) as u64;
            }
            None => self.zeros += count as u64,
        }
        self.at += count;
    }

    /// Appends the bytes up to the next start code, or to the stream's end,
    /// to `into`, and takes the start code. Stops ahead of the next read
    /// once `into` holds more than `most` bytes
    fn append_unit(&mut self, into: &mut Vec<u8>, most: usize) -> io::Result<UnitEnd> {
        loop {
            let rest = &self.buffer[self.at..];
            if let Some(found) = start_code(rest) {
                into.extend_from_slice(&rest[..found]);
                self.at += found + START_CODE.len();
                return Ok(UnitEnd::AtAStartCode);
            }
            if self.read_to_end {
                into.extend_from_slice(rest);
                self.at = self.buffer.len();
                return Ok(UnitEnd::AtTheStreamsEnd);
            }

            // the last two bytes may start a start code
            let kept = rest.len().min(START_CODE.len() - 1);
            into.extend_from_slice(&rest[..rest.len() - kept]);
            self.at = self.buffer.len() - kept;
            if into.len() > most {
                return Ok(UnitEnd::PastTheMost);
            }

            self.read_more()?;
        }
    }

    /// Drops what `buffer` holds ahead of the bytes not yet taken, and reads
    /// more of the stream after them, in one read
    fn read_more(&mut self) -> io::Result<()> {
        self.buffer.drain(..self.at);
        self.passed += self.at as u64;
        self.at = 0;
        let held = self.buffer.len();
        self.buffer.resize(held.max(READ_BYTES), 0);
        let read = loop {
            match self.stream.read(&mut self.buffer[held..]) {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                read => break read,
            }
        };
        let read = read.inspect_err(|_| self.buffer.truncate(held))?;
        self.buffer.truncate(held + read);
        self.read_to_end = read == 0;

        Ok(())
    }
}

/// Where the first start code of `bytes` starts
fn start_code(bytes: &[u8]) -> Option<usize> {
    memchr::memmem::find(bytes, &START_CODE)
}
