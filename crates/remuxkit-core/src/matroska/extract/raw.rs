use std::io::{self, Write};

use super::DecodedFrame;

pub(super) struct RawWriter<W> {
    pub(super) out: W,
}

impl<W: Write> RawWriter<W> {
    pub(super) fn new(mut out: W, head: &[u8]) -> io::Result<RawWriter<W>> {
        out.write_all(head)?;

        Ok(RawWriter { out })
    }

    pub(super) fn frame(&mut self, frame: DecodedFrame) -> io::Result<()> {
        self.out.write_all(frame.data)
    }
}
