use std::fs::File;
use std::io::{BufReader, Read, Seek};
use std::path::Path;

use h264_reader::Context;
use h264_reader::nal::slice::FieldPic;
use h264_reader::nal::sps::PicOrderCntType;

use super::avi_h264::units_of_record;
use super::avi_header::{AviStream, CHUNK_HEAD_BYTES, avi_streams_of};
use super::avi_pictures::BITMAPINFOHEADER_BYTES;
use super::h264_syntax::{
    CODED_SLICE_OF_A_NON_IDR_PICTURE, CODED_SLICE_OF_AN_IDR_PICTURE, PICTURE_PARAMETER_SET,
    SEQUENCE_PARAMETER_SET, read_pps, read_slice_head, read_sps, unit_type,
};
use crate::dovi::Nal;
use crate::probe::{AviH264Start, AviStreamFacts};

/// The bytes of the frames' list that the read walks for the first picture
/// of each stream of H.264. The streams of a film's first second lie in its
/// first few megabytes
const MOST_WALKED_BYTES: u64 = 16 << 20;

/// The chunks of the frames' list that the read walks at the most
const MOST_WALKED_CHUNKS: u32 = 256;

/// The bytes of a chunk of H.264 that are read. They hold the sets ahead of
/// the chunk's picture and the head of its first slice
const MOST_CHUNK_BYTES: usize = 64 << 10;

/// The start code of a unit of an Annex B stream (ITU-T H.264, B.1)
const START_CODE: [u8; 3] = [0, 0, 1];

/// The units of `bytes`, an Annex B stream: each unit behind a start code,
/// without the zero bytes ahead of the next start code
fn annex_b_units(bytes: &[u8]) -> Vec<Nal<'_>> {
    let starts: Vec<usize> = memchr::memmem::find_iter(bytes, &START_CODE)
        .map(|at| at + START_CODE.len())
        .collect();
    let ends = starts.iter().skip(1).map(|start| start - START_CODE.len());
    let ends = ends.chain([bytes.len()]);
    let units = starts.iter().zip(ends).map(|(start, end)| {
        let unit = &bytes[*start..end.max(*start)];
        let whole = unit.iter().rposition(|byte| *byte != 0);

        &unit[..whole.map_or(0, |last| last + 1)]
    });

    units.filter(|unit| !unit.is_empty()).collect()
}

/// The units of `bytes`, each behind a length of `length_bytes` bytes, as an
/// AVCDecoderConfigurationRecord states (ISO/IEC 14496-15, 5.3.2). A unit cut
/// short by the bytes' end is kept as far as it goes
fn length_prefixed_units(bytes: &[u8], length_bytes: usize) -> Vec<Nal<'_>> {
    let mut units = Vec::new();
    let mut rest = bytes;
    while let Some((length, after)) = rest.split_at_checked(length_bytes) {
        let length = length
            .iter()
            .fold(0, |sum, byte| sum << 8 | usize::from(*byte));
        let (unit, after) = after.split_at(length.min(after.len()));
        units.push(unit);
        rest = after;
    }

    units
}

/// The read of a stream of H.264 up to its first picture
#[derive(Default)]
struct H264StartRead {
    /// The sets the slices are read by
    context: Context,
    pic_order_cnt_type: Option<u8>,
    /// Whether the first picture is coded as a field, once a slice of it
    /// is read
    first_picture_a_field: Option<bool>,
    /// The bytes of the length ahead of each unit, where the stream format
    /// holds a configuration record. `None` for an Annex B stream
    length_bytes: Option<usize>,
}

impl H264StartRead {
    /// The read of a stream whose format is `stream`'s. The codec's header
    /// behind its BITMAPINFOHEADER is what ffmpeg takes as the stream's
    /// sets: a configuration record, or units of an Annex B stream
    fn of(stream: &AviStream) -> H264StartRead {
        let mut read = H264StartRead::default();
        let header = stream.format.get(BITMAPINFOHEADER_BYTES as usize..);
        let header = header.unwrap_or_default();
        // a record starts with its configurationVersion of 1
        let record = header.first().is_some_and(|version| *version == 1);
        match record.then(|| units_of_record(header)).flatten() {
            Some((length_bytes, units)) => {
                read.length_bytes = Some(length_bytes);
                units.into_iter().for_each(|unit| read.take(unit));
            }
            None => annex_b_units(header)
                .into_iter()
                .for_each(|unit| read.take(unit)),
        }

        read
    }

    /// Whether the read came to the first picture
    fn done(&self) -> bool {
        self.first_picture_a_field.is_some()
    }

    /// Takes `chunk`, the next chunk of the stream, or as much of it as was
    /// read
    fn take_chunk(&mut self, chunk: &[u8]) {
        let units = match self.length_bytes {
            Some(length_bytes) => length_prefixed_units(chunk, length_bytes),
            None => annex_b_units(chunk),
        };
        for unit in units {
            self.take(unit);
        }
    }

    /// Takes `nal`, the next unit of the stream. A slice whose sets the
    /// stream has not given lies ahead of the first keyframe, and is passed
    /// over
    fn take(&mut self, nal: Nal) {
        if self.done() || nal.is_empty() {
            return;
        }

        match unit_type(nal) {
            SEQUENCE_PARAMETER_SET => {
                if let Some(sps) = read_sps(nal) {
                    let pic_order_cnt_type = match sps.pic_order_cnt {
                        PicOrderCntType::TypeZero { .. } => 0,
                        PicOrderCntType::TypeOne { .. } => 1,
                        PicOrderCntType::TypeTwo => 2,
                    };
                    self.pic_order_cnt_type.get_or_insert(pic_order_cnt_type);
                    self.context.put_seq_param_set(sps);
                }
            }
            PICTURE_PARAMETER_SET => {
                if let Ok(pps) = read_pps(&self.context, nal) {
                    self.context.put_pic_param_set(pps);
                }
            }
            CODED_SLICE_OF_A_NON_IDR_PICTURE | CODED_SLICE_OF_AN_IDR_PICTURE => {
                if let Ok(read) = read_slice_head(&self.context, nal) {
                    self.first_picture_a_field = Some(read.header.field_pic != FieldPic::Frame);
                }
            }
            _ => {}
        }
    }

    fn start(&self) -> AviH264Start {
        AviH264Start {
            pic_order_cnt_type: self.pic_order_cnt_type,
            first_picture_a_field: self.first_picture_a_field.unwrap_or(false),
        }
    }
}

/// The stream number of a chunk of a picture of `code`: its first two
/// characters in decimal digits, and `dc` or `db` behind them (the AVI RIFF
/// file reference). `None` for a chunk of another kind
fn picture_chunk_stream(code: [u8; 4]) -> Option<u64> {
    let [tens, ones, kind @ ..] = code;
    let digit = |byte: u8| byte.is_ascii_digit().then(|| u64::from(byte - b'0'));
    if !matches!(&kind, b"dc" | b"db") {
        return None;
    }

    Some(digit(tens)? * 10 + digit(ones)?)
}

/// Walks the chunks of `file` after its header list, into the frames'
/// list, and gives each chunk of a stream of `reads` to its read. Each of
/// `reads` is a stream's index and its read. The walk ends once each read
/// came to its first picture, at the file's end, past `MOST_WALKED_BYTES`,
/// or past `MOST_WALKED_CHUNKS`. A list's chunks are walked as if they
/// followed its head, as the frames' list and its lists of chunks, `rec `,
/// hold them
fn walk_first_chunks(file: &mut (impl Read + Seek), reads: &mut [(u64, H264StartRead)]) {
    let mut walked = 0u64;
    let mut chunk = Vec::new();
    for _ in 0..MOST_WALKED_CHUNKS {
        if reads.iter().all(|(_, read)| read.done()) || walked > MOST_WALKED_BYTES {
            return;
        }

        let mut head = [0; CHUNK_HEAD_BYTES];
        if file.read_exact(&mut head).is_err() {
            return;
        }
        let code = [head[0], head[1], head[2], head[3]];
        let size = u32::from_le_bytes([head[4], head[5], head[6], head[7]]);
        let padded = u64::from(size) + u64::from(size % 2);
        walked += CHUNK_HEAD_BYTES as u64;
        if &code == b"LIST" {
            // the list's type, and its chunks after it
            let mut kind = [0; 4];
            if file.read_exact(&mut kind).is_err() {
                return;
            }
            walked += kind.len() as u64;
            continue;
        }

        let of_stream = picture_chunk_stream(code);
        let read = reads
            .iter_mut()
            .find(|(stream, _)| Some(*stream) == of_stream);
        let mut skipped = padded;
        if let Some((_, read)) = read.filter(|(_, read)| !read.done()) {
            let taken = (size as usize).min(MOST_CHUNK_BYTES);
            chunk.resize(taken, 0);
            if file.read_exact(&mut chunk).is_err() {
                return;
            }
            read.take_chunk(&chunk);
            skipped -= taken as u64;
        }
        let skipped = i64::try_from(skipped).unwrap_or(i64::MAX);
        if file.seek_relative(skipped).is_err() {
            return;
        }
        walked += padded;
    }
}

/// What the header list of the AVI file at `path` states of each stream, in
/// the order ffmpeg numbers them, and what the H.264 of each stream of
/// `h264` says up to its first picture. `h264` holds the indexes of the
/// streams whose codec ffprobe names H.264. `None` where the header list
/// does not read, as `avi_streams` reads it for the mux
pub(crate) fn read_avi_streams(path: &Path, h264: &[u64]) -> Option<Vec<AviStreamFacts>> {
    let mut file = BufReader::new(File::open(path).ok()?);
    let streams = avi_streams_of(&mut file).ok()?;
    let of_h264 = h264.iter().filter_map(|index| {
        let stream = streams.get(usize::try_from(*index).ok()?)?;
        Some((*index, H264StartRead::of(stream)))
    });
    let mut reads: Vec<(u64, H264StartRead)> = of_h264.collect();
    walk_first_chunks(&mut file, &mut reads);

    let facts = streams.iter().zip(0u64..).map(|(stream, index)| {
        let read = reads.iter().find(|(of, _)| *of == index);
        AviStreamFacts {
            picture: &stream.kind == b"vids",
            frame_rate: stream.scale > 0 && stream.rate > 0,
            format_bytes: u32::try_from(stream.format.len()).unwrap_or(u32::MAX),
            h264: read.map(|(_, read)| read.start()),
        }
    });

    Some(facts.collect())
}
