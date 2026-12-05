/// A stream of an AVI file that `avi` writes (the AVI RIFF file reference,
/// Microsoft)
pub struct AviStream {
    /// fccType: `vids` for a picture, `auds` for sound
    pub kind: [u8; 4],
    /// fccHandler: a picture's codec, as its four-character code
    pub handler: [u8; 4],
    /// dwRate ÷ dwScale is the stream's rate: frames a second for a picture
    /// and for sound whose `sample_size` is 0, else the sound's bytes a
    /// second ÷ `sample_size`
    pub scale: u32,
    pub rate: u32,
    /// dwStart: where the stream starts, in units of dwScale ÷ dwRate
    /// seconds
    pub start: u32,
    /// dwSampleSize. 0 counts a chunk as one unit of the rate
    pub sample_size: u32,
    /// The stream format chunk's data (`strf`)
    pub format: Vec<u8>,
    /// Its chunks in their order. An empty one is a frame left out
    pub chunks: Vec<AviChunk>,
}

/// A chunk of a stream of an AVI file
#[derive(Debug, Clone)]
pub struct AviChunk {
    pub bytes: Vec<u8>,
    /// Whether the index flags it AVIIF_KEYFRAME
    pub keyframe: bool,
}

/// The flag of an index entry whose chunk is a keyframe
const AVIIF_KEYFRAME: u32 = 0x10;

/// The main header's flags: the file has an index, and its chunks are
/// interleaved
const AVIF_HASINDEX: u32 = 0x10;
const AVIF_ISINTERLEAVED: u32 = 0x100;

/// How `avi_with` writes the head of an AVI file where it differs from
/// the head `avi` writes
#[derive(Debug, Default)]
pub struct AviHead {
    /// Chunks between the form's type and the header list, as they are
    pub ahead_of_the_header_list: Vec<u8>,
    /// Whether a stream list of padding stands ahead of the streams'
    /// lists. Its header is of type `pads`
    pub padding_stream: bool,
    /// The main header's dwMicroSecPerFrame, in place of a frame of the
    /// first picture's rate
    pub frame_period: Option<u32>,
    /// Bytes at the header list's end, as they are. The list counts them
    pub header_list_end: Vec<u8>,
    /// Bytes the last stream list states past its end
    pub last_stream_list_overstates: u32,
}

/// `body` as a chunk of `code`, padded to an even size
pub fn riff_chunk(code: &[u8; 4], body: &[u8]) -> Vec<u8> {
    chunk(code, body)
}

/// `body` as a chunk of `code`, padded to an even size
fn chunk(code: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut out = code.to_vec();
    out.extend((body.len() as u32).to_le_bytes());
    out.extend_from_slice(body);
    if body.len() % 2 == 1 {
        out.push(0);
    }

    out
}

/// `body` as a list of `kind`
fn list(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    chunk(b"LIST", &[&kind[..], body].concat())
}

/// A BITMAPINFOHEADER of a picture of `width` by `height` in the codec of
/// `compression`, followed by the codec's own header `extra`. Its biSize
/// counts both
pub fn bitmap_info_header(width: u32, height: u32, compression: [u8; 4], extra: &[u8]) -> Vec<u8> {
    let mut header = (40 + extra.len() as u32).to_le_bytes().to_vec();
    header.extend(width.to_le_bytes());
    header.extend(height.to_le_bytes());
    // biPlanes, biBitCount
    header.extend(1u16.to_le_bytes());
    header.extend(24u16.to_le_bytes());
    header.extend(compression);
    // biSizeImage, the two pixels-a-metre, biClrUsed and biClrImportant
    header.extend([0; 20]);
    header.extend_from_slice(extra);

    header
}

/// Where each chunk of `stream` starts, in seconds of its rate. A stream
/// of no rate starts each chunk at 0
fn chunk_starts(stream: &AviStream) -> Vec<f64> {
    let mut units = f64::from(stream.start);
    let seconds_a_unit = match stream.rate {
        0 => 0.0,
        rate => f64::from(stream.scale) / f64::from(rate),
    };
    let mut starts = Vec::with_capacity(stream.chunks.len());
    for chunk in &stream.chunks {
        starts.push(units * seconds_a_unit);
        units += match stream.sample_size {
            0 => 1.0,
            size => chunk.bytes.len() as f64 / f64::from(size),
        };
    }

    starts
}

/// A stream header of a stream of type `kind` and `handler`
fn stream_header_of(kind: [u8; 4], handler: [u8; 4]) -> Vec<u8> {
    let mut header = Vec::new();
    header.extend(kind);
    header.extend(handler);

    header
}

/// The stream list of `stream`: its header and its format
fn stream_list(stream: &AviStream) -> Vec<u8> {
    let mut header = stream_header_of(stream.kind, stream.handler);
    // dwFlags, wPriority and wLanguage, dwInitialFrames
    header.extend([0; 12]);
    header.extend(stream.scale.to_le_bytes());
    header.extend(stream.rate.to_le_bytes());
    header.extend(stream.start.to_le_bytes());
    let length: u32 = match stream.sample_size {
        0 => stream.chunks.len() as u32,
        size => {
            stream
                .chunks
                .iter()
                .map(|c| c.bytes.len() as u32)
                .sum::<u32>()
                / size
        }
    };
    header.extend(length.to_le_bytes());
    // dwSuggestedBufferSize, then dwQuality of -1
    header.extend(0u32.to_le_bytes());
    header.extend(u32::MAX.to_le_bytes());
    header.extend(stream.sample_size.to_le_bytes());
    // rcFrame
    header.extend([0; 8]);

    list(
        b"strl",
        &[chunk(b"strh", &header), chunk(b"strf", &stream.format)].concat(),
    )
}

/// A stream list of padding: a stream header of type `pads` and no format
fn padding_stream_list() -> Vec<u8> {
    let mut header = stream_header_of(*b"pads", [0; 4]);
    header.resize(56, 0);

    list(b"strl", &chunk(b"strh", &header))
}

/// An AVI file of `streams`. Their chunks lie in the order of their starts,
/// a picture's ahead of sound that starts with it. `index` says whether the
/// file ends with an index, `idx1`, which flags each keyframe
pub fn avi(streams: &[AviStream], index: bool) -> Vec<u8> {
    avi_with(streams, index, &AviHead::default())
}

/// `avi`, with the head that `head` describes
pub fn avi_with(streams: &[AviStream], index: bool, head: &AviHead) -> Vec<u8> {
    let mut placed: Vec<(f64, usize, usize)> = Vec::new();
    for (number, stream) in streams.iter().enumerate() {
        let starts = chunk_starts(stream).into_iter().enumerate();
        placed.extend(starts.map(|(nth, start)| (start, number, nth)));
    }
    placed.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));

    // the index counts a chunk's offset from the `movi` of its list
    let mut movi = b"movi".to_vec();
    let mut entries = Vec::new();
    for (_, number, nth) in placed {
        let stream = &streams[number];
        let of = &stream.chunks[nth];
        let kind = if &stream.kind == b"vids" {
            b"dc"
        } else {
            b"wb"
        };
        let code = [
            b'0' + (number / 10) as u8,
            b'0' + (number % 10) as u8,
            kind[0],
            kind[1],
        ];
        entries.extend(code);
        let flags = if of.keyframe { AVIIF_KEYFRAME } else { 0 };
        entries.extend(flags.to_le_bytes());
        entries.extend((movi.len() as u32).to_le_bytes());
        entries.extend((of.bytes.len() as u32).to_le_bytes());
        movi.extend(chunk(&code, &of.bytes));
    }

    let picture = streams.iter().find(|stream| &stream.kind == b"vids");
    let micros = picture.map_or(0, |stream| {
        let micros = (1_000_000 * u64::from(stream.scale)).checked_div(u64::from(stream.rate));
        micros.unwrap_or(0) as u32
    });
    let micros = head.frame_period.unwrap_or(micros);
    let frames = picture.map_or(0, |stream| stream.chunks.len() as u32);
    let flags = if index {
        AVIF_HASINDEX | AVIF_ISINTERLEAVED
    } else {
        0
    };
    let mut main = Vec::new();
    main.extend(micros.to_le_bytes());
    // dwMaxBytesPerSec, dwPaddingGranularity
    main.extend([0; 8]);
    main.extend(flags.to_le_bytes());
    main.extend(frames.to_le_bytes());
    // dwInitialFrames
    main.extend(0u32.to_le_bytes());
    main.extend((streams.len() as u32).to_le_bytes());
    // dwSuggestedBufferSize, dwWidth, dwHeight and four reserved
    main.extend([0; 28]);

    let mut header = chunk(b"avih", &main);
    if head.padding_stream {
        header.extend(padding_stream_list());
    }
    for (number, stream) in streams.iter().enumerate() {
        let mut stream_list = stream_list(stream);
        if number + 1 == streams.len() {
            let stated = u32::from_le_bytes(stream_list[4..8].try_into().unwrap());
            let stated = stated + head.last_stream_list_overstates;
            stream_list[4..8].copy_from_slice(&stated.to_le_bytes());
        }
        header.extend(stream_list);
    }
    header.extend_from_slice(&head.header_list_end);
    let mut body = b"AVI ".to_vec();
    body.extend_from_slice(&head.ahead_of_the_header_list);
    body.extend(list(b"hdrl", &header));
    body.extend(chunk(b"LIST", &movi));
    if index {
        body.extend(chunk(b"idx1", &entries));
    }

    chunk(b"RIFF", &body)
}
