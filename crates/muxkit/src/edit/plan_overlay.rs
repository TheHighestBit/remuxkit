use std::io::{self, BufReader, Read, Seek, SeekFrom};

use super::super::read::seek_to;
use super::writes::{AttachedFiles, PieceSource, Step, Write};

/// The file that steps of an edit make, read without writing them. Where no
/// step wrote, the edited file's own bytes show
pub(super) struct PlanOverlay<'a, R> {
    input: &'a mut BufReader<R>,
    attached: AttachedFiles,
    /// The writes and cuts of the steps, in order
    layers: Vec<Layer<'a>>,
    /// The file's length under each count of layers, from none to all
    lens: Vec<u64>,
    position: u64,
}

#[derive(Clone, Copy)]
enum Layer<'a> {
    Write(&'a Write),
    /// Sets the file's length
    Truncate,
}

/// The file under the first `count` layers of an overlay, as the pieces of
/// the layer after them read it
struct Below<'s, 'a, R> {
    overlay: &'s mut PlanOverlay<'a, R>,
    count: usize,
}

impl<R: Read + Seek> PieceSource for Below<'_, '_, R> {
    fn read_kept(&mut self, at: u64, buf: &mut [u8]) -> io::Result<usize> {
        self.overlay.read_at(self.count, at, buf)
    }

    fn attached_files(&mut self) -> &mut AttachedFiles {
        &mut self.overlay.attached
    }
}

impl<'a, R: Read + Seek> PlanOverlay<'a, R> {
    /// The file `steps` make of the file on `input`, buffered as the plans
    /// read files
    pub(super) fn reader(
        input: &'a mut BufReader<R>,
        steps: &'a [Step],
    ) -> io::Result<BufReader<PlanOverlay<'a, R>>> {
        let mut lens = vec![input.seek(SeekFrom::End(0))?];
        let mut layers = Vec::new();
        for step in steps {
            let last = *lens.last().unwrap_or(&0);
            match step {
                Step::Write(write) => {
                    lens.push(last.max(write.at + write.length()));
                    layers.push(Layer::Write(write));
                }
                Step::Truncate(length) => {
                    lens.push(*length);
                    layers.push(Layer::Truncate);
                }
                Step::Sync => {}
            }
        }

        Ok(BufReader::new(PlanOverlay {
            input,
            attached: AttachedFiles::default(),
            layers,
            lens,
            position: 0,
        }))
    }

    fn len(&self) -> u64 {
        *self.lens.last().unwrap_or(&0)
    }

    /// Reads into `buf` from `at` in the file the first `count` layers
    /// make. Stops at the file's end and at the edge of a layer
    fn read_at(&mut self, count: usize, at: u64, buf: &mut [u8]) -> io::Result<usize> {
        let len = self.lens[count];
        if at >= len || buf.is_empty() {
            return Ok(0);
        }

        let buf_len = buf.len().min((len - at) as usize);
        let buf = &mut buf[..buf_len];
        let Some(layer) = count.checked_sub(1).map(|n| self.layers[n]) else {
            seek_to(self.input, at)?;
            return self.input.read(buf);
        };
        let write = match layer {
            Layer::Write(write) if (write.at..write.at + write.length()).contains(&at) => write,
            _ => return self.read_below(count, at, buf),
        };

        let mut piece_at = write.at;
        for piece in &write.pieces {
            let piece_end = piece_at + piece.length();
            if at < piece_end {
                let below = &mut Below {
                    overlay: self,
                    count: count - 1,
                };
                return piece.read_at(at - piece_at, buf, below);
            }

            piece_at = piece_end;
        }

        Ok(0)
    }

    /// `read_at` where the last of the `count` layers writes nothing. A cut
    /// that lengthens the file, and a write past its end, leave zeros
    fn read_below(&mut self, count: usize, at: u64, buf: &mut [u8]) -> io::Result<usize> {
        let edge = match self.layers[count - 1] {
            Layer::Write(write) if at < write.at => write.at,
            _ => self.lens[count],
        };
        let below = self.lens[count - 1];
        let buf_len = buf.len().min((edge - at) as usize);
        let buf = &mut buf[..buf_len];
        if at >= below {
            buf.fill(0);
            return Ok(buf_len);
        }

        let buf_len = buf_len.min((below - at) as usize);
        self.read_at(count - 1, at, &mut buf[..buf_len])
    }
}

impl<R: Read + Seek> Read for PlanOverlay<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.read_at(self.layers.len(), self.position, buf)?;
        self.position += read as u64;
        Ok(read)
    }
}

impl<R: Read + Seek> Seek for PlanOverlay<'_, R> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let position = match to {
            SeekFrom::Start(at) => Some(at),
            SeekFrom::End(by) => self.len().checked_add_signed(by),
            SeekFrom::Current(by) => self.position.checked_add_signed(by),
        };
        self.position = position.ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "a seek before the start")
        })?;
        Ok(self.position)
    }
}
