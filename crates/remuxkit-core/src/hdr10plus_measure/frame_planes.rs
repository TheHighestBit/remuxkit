use remuxkit_ffmpeg::decode::DecodedFrame;

/// How a frame's samples lie in its planes
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PlaneLayout {
    /// A Y' plane, a Cb plane and a Cr plane. A sample holds its 10-bit
    /// code in its low bits
    Planar,
    /// A Y' plane, and a plane of Cb and Cr in turn. A sample holds its
    /// 10-bit code in its top bits
    P010,
}

impl PlaneLayout {
    /// How many bits up a sample holds its code
    pub(crate) fn sample_shift(self) -> u32 {
        match self {
            PlaneLayout::Planar => 0,
            PlaneLayout::P010 => 6,
        }
    }

    /// How many planes a frame has. A P010 frame's Cb and Cr share one
    pub(crate) fn plane_count(self) -> usize {
        match self {
            PlaneLayout::Planar => 3,
            PlaneLayout::P010 => 2,
        }
    }
}

/// One of a picture's two chroma components
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Chroma {
    Cb,
    Cr,
}

/// The planes of a 4:2:0 frame. Each sample is two bytes, little-endian. A
/// plane's rows lie its stride apart. A plane's last row ends where its
/// samples end
#[derive(Clone, Copy)]
pub(crate) struct FramePlanes<'a> {
    pub(crate) layout: PlaneLayout,
    /// The width and height in luma samples
    pub(crate) size: (usize, usize),
    /// The Y', Cb and Cr planes. A P010 frame's second plane holds Cb and
    /// Cr, and its third is empty
    pub(crate) planes: [&'a [u8]; 3],
    /// The bytes from one row's start to the next's, plane by plane
    pub(crate) strides: [usize; 3],
}

impl<'a> FramePlanes<'a> {
    /// The planes of `frame`, a planar frame of `size` with no bytes
    /// between its rows. The Y' plane comes first, then the Cb plane, then
    /// the Cr plane
    pub(crate) fn packed(frame: &'a [u8], size: (usize, usize)) -> FramePlanes<'a> {
        let (width, height) = size;
        let chroma_row_len = 2 * width.div_ceil(2);
        let chroma_len = chroma_row_len * height.div_ceil(2);
        let (luma, chroma) = frame.split_at(2 * width * height);
        let (cb, cr) = chroma.split_at(chroma_len);

        FramePlanes {
            layout: PlaneLayout::Planar,
            size,
            planes: [luma, cb, &cr[..chroma_len]],
            strides: [2 * width, chroma_row_len, chroma_row_len],
        }
    }

    /// The Y' samples of row `row`, each holding its code in its low bits.
    /// A P010 row is shifted into `scratch`
    pub(crate) fn luma_row<'r>(
        &'r self,
        row: usize,
        scratch: &'r mut Vec<[u8; 2]>,
    ) -> &'r [[u8; 2]] {
        let samples = row_samples(self.planes[0], self.strides[0], row, self.size.0);
        match self.layout {
            PlaneLayout::Planar => samples,
            PlaneLayout::P010 => {
                scratch.clear();
                scratch.extend(samples.iter().map(|&sample| p010_code(sample)));
                scratch
            }
        }
    }

    /// The `chroma` samples of chroma row `row`. Each sample holds its code
    /// in its low bits. A P010 row is split and shifted into `scratch`
    pub(crate) fn chroma_row<'r>(
        &'r self,
        chroma: Chroma,
        row: usize,
        scratch: &'r mut Vec<[u8; 2]>,
    ) -> &'r [[u8; 2]] {
        let width = self.size.0.div_ceil(2);
        match self.layout {
            PlaneLayout::Planar => {
                let plane = match chroma {
                    Chroma::Cb => 1,
                    Chroma::Cr => 2,
                };
                row_samples(self.planes[plane], self.strides[plane], row, width)
            }
            PlaneLayout::P010 => {
                let pairs = row_samples(self.planes[1], self.strides[1], row, 2 * width);
                let first = match chroma {
                    Chroma::Cb => 0,
                    Chroma::Cr => 1,
                };
                let samples = pairs.iter().skip(first).step_by(2);
                scratch.clear();
                scratch.extend(samples.map(|&sample| p010_code(sample)));
                scratch
            }
        }
    }
}

/// The first `len` samples of row `row` of `plane`, whose rows lie
/// `stride` bytes apart
fn row_samples(plane: &[u8], stride: usize, row: usize, len: usize) -> &[[u8; 2]] {
    plane[row * stride..][..2 * len].as_chunks().0
}

/// The P010 sample `sample` with its code in its low bits
fn p010_code(sample: [u8; 2]) -> [u8; 2] {
    (u16::from_le_bytes(sample) >> PlaneLayout::P010.sample_shift()).to_le_bytes()
}

/// A frame that a measurement takes whole and holds until it is measured
pub(crate) trait HeldFrame: Send {
    fn planes(&self) -> FramePlanes<'_>;
}

/// A planar frame with no bytes between its rows, as `FramePlanes::packed`
/// reads it
pub(super) struct PackedFrame {
    bytes: Vec<u8>,
    /// The width and height in luma samples
    size: (usize, usize),
}

impl HeldFrame for PackedFrame {
    fn planes(&self) -> FramePlanes<'_> {
        FramePlanes::packed(&self.bytes, self.size)
    }
}

/// A frame that a measurement takes
pub(super) enum TakenFrame<'a> {
    /// A planar frame with no bytes between its rows, which its caller
    /// keeps. A kernel that keeps frames copies it
    Packed {
        bytes: &'a [u8],
        /// The width and height in luma samples
        size: (usize, usize),
    },
    /// A frame handed over whole
    Held(Box<dyn HeldFrame>),
    /// A decoded frame whose picture stays in its decoder's Vulkan image,
    /// on the device the GPU kernel shares. Its samples are P010's. Only
    /// that kernel can measure it
    InImage(DecodedFrame),
}

impl TakenFrame<'_> {
    /// The frame's width and height in luma samples, and the layout of its
    /// samples
    pub(super) fn size_and_layout(&self) -> ((usize, usize), PlaneLayout) {
        match self {
            TakenFrame::InImage(frame) => ((frame.width(), frame.height()), PlaneLayout::P010),
            frame => {
                let planes = frame.planes().expect("a frame in memory has planes");
                (planes.size, planes.layout)
            }
        }
    }

    /// The frame's planes. `None` for a frame in its decoder's image
    pub(super) fn planes(&self) -> Option<FramePlanes<'_>> {
        match self {
            TakenFrame::Packed { bytes, size } => Some(FramePlanes::packed(bytes, *size)),
            TakenFrame::Held(frame) => Some(frame.planes()),
            TakenFrame::InImage(_) => None,
        }
    }

    /// The frame as a kernel keeps it. A packed frame is copied into
    /// `buffer`. A frame in its decoder's image cannot be kept
    pub(super) fn keep(self, mut buffer: Vec<u8>) -> KeptFrame {
        match self {
            TakenFrame::Packed { bytes, size } => {
                buffer.clear();
                buffer.extend_from_slice(bytes);
                KeptFrame::Copied(PackedFrame {
                    bytes: buffer,
                    size,
                })
            }
            TakenFrame::Held(frame) => KeptFrame::Held(frame),
            TakenFrame::InImage(_) => panic!("a frame in its decoder's image is not kept"),
        }
    }
}

/// A frame that a kernel keeps until it is measured
pub(super) enum KeptFrame {
    /// A copy of a frame its caller kept
    Copied(PackedFrame),
    /// A frame handed over whole
    Held(Box<dyn HeldFrame>),
}

impl KeptFrame {
    pub(super) fn planes(&self) -> FramePlanes<'_> {
        match self {
            KeptFrame::Copied(frame) => frame.planes(),
            KeptFrame::Held(frame) => frame.planes(),
        }
    }

    /// The frame as a measurement takes it again
    pub(super) fn into_taken(self) -> TakenFrame<'static> {
        match self {
            KeptFrame::Copied(frame) => TakenFrame::Held(Box::new(frame)),
            KeptFrame::Held(frame) => TakenFrame::Held(frame),
        }
    }

    /// The buffer of a copied frame, for the next copy
    pub(super) fn into_spare_buffer(self) -> Option<Vec<u8>> {
        match self {
            KeptFrame::Copied(frame) => Some(frame.bytes),
            KeptFrame::Held(_) => None,
        }
    }
}

/// The P010 sample of the 10-bit `code`
#[cfg(test)]
pub(super) fn p010_sample(code: u16) -> [u8; 2] {
    (code << PlaneLayout::P010.sample_shift()).to_le_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_p010_frame_gives_the_codes_of_its_planar_twin() {
        // 3 by 3 luma, so 2 by 2 chroma. Each row has padding after it but
        // the chroma plane's last
        let luma_codes: Vec<u16> = (100..109).collect();
        let (cb_codes, cr_codes) = ([500, 501, 502, 503], [900, 901, 902, 903]);
        let planar: Vec<u8> = (luma_codes.iter().chain(&cb_codes).chain(&cr_codes))
            .flat_map(|code| code.to_le_bytes())
            .collect();
        let packed = FramePlanes::packed(&planar, (3, 3));

        let padding = [0xee; 4];
        let luma: Vec<u8> = (luma_codes.chunks(3))
            .flat_map(|row| {
                row.iter()
                    .flat_map(|&code| p010_sample(code))
                    .chain(padding)
            })
            .collect();
        let chroma: Vec<u8> = (0..2)
            .flat_map(|row| {
                let pairs = (0..2).flat_map(move |column| {
                    let at = 2 * row + column;
                    [p010_sample(cb_codes[at]), p010_sample(cr_codes[at])]
                });
                pairs.flatten().chain(padding)
            })
            .collect();
        let p010_planes = FramePlanes {
            layout: PlaneLayout::P010,
            size: (3, 3),
            planes: [&luma, &chroma[..chroma.len() - padding.len()], &[]],
            strides: [3 * 2 + padding.len(), 2 * 4 + padding.len(), 0],
        };

        let (mut planar_scratch, mut p010_scratch) = (Vec::new(), Vec::new());
        for row in 0..3 {
            assert_eq!(
                p010_planes.luma_row(row, &mut p010_scratch),
                packed.luma_row(row, &mut planar_scratch),
                "luma row {row}"
            );
        }

        for chroma in [Chroma::Cb, Chroma::Cr] {
            for row in 0..2 {
                assert_eq!(
                    p010_planes.chroma_row(chroma, row, &mut p010_scratch),
                    packed.chroma_row(chroma, row, &mut planar_scratch),
                    "{chroma:?} row {row}"
                );
            }
        }
    }
}
