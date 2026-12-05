use std::ops::Range;

/// The `tkhd` and `mvhd` matrix that leaves the picture as it is
pub const IDENTITY_MATRIX: [i32; 9] = [0x1_0000, 0, 0, 0, 0x1_0000, 0, 0, 0, 0x4000_0000];

/// `und` as `mdhd` packs a language
pub const UNDETERMINED_LANGUAGE: u16 = 0x55C4;

/// A box: its 32-bit size, its type, then `body`
pub fn mp4_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut out = ((body.len() + 8) as u32).to_be_bytes().to_vec();
    out.extend_from_slice(kind);
    out.extend_from_slice(body);
    out
}

/// A box with a 64-bit size, whatever its length
pub fn mp4_large_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut out = 1u32.to_be_bytes().to_vec();
    out.extend_from_slice(kind);
    out.extend(((body.len() + 16) as u64).to_be_bytes());
    out.extend_from_slice(body);
    out
}

/// A full box: its version and 24 bits of flags, then `body`
pub fn mp4_full_box(kind: &[u8; 4], version: u8, flags: u32, body: &[u8]) -> Vec<u8> {
    let mut fields = (u32::from(version) << 24 | flags & 0xFF_FFFF)
        .to_be_bytes()
        .to_vec();
    fields.extend_from_slice(body);
    mp4_box(kind, &fields)
}

/// An `ftyp` of `major` and `compatible` brands, of minor version 0
pub fn ftyp(major: &[u8; 4], compatible: &[&[u8; 4]]) -> Vec<u8> {
    let mut body = major.to_vec();
    body.extend(0u32.to_be_bytes());
    compatible
        .iter()
        .for_each(|brand| body.extend_from_slice(*brand));
    mp4_box(b"ftyp", &body)
}

/// A sample entry of `fourcc`: its reserved bytes and data reference
/// index 1, then `fields`, then `boxes`
pub fn sample_entry(fourcc: &[u8; 4], fields: &[u8], boxes: &[Vec<u8>]) -> Vec<u8> {
    let mut body = vec![0; 6];
    body.extend(1u16.to_be_bytes());
    body.extend_from_slice(fields);
    boxes.iter().for_each(|child| body.extend(child));
    mp4_box(fourcc, &body)
}

/// A visual sample entry of `fourcc`, `width` by `height` at 24 bits a
/// pixel, then `boxes`
pub fn visual_entry(fourcc: &[u8; 4], width: u16, height: u16, boxes: &[Vec<u8>]) -> Vec<u8> {
    let mut fields = vec![0; 16];
    fields.extend(width.to_be_bytes());
    fields.extend(height.to_be_bytes());
    // 72 dpi each way, the data size, one frame a sample
    fields.extend(0x48_0000u32.to_be_bytes());
    fields.extend(0x48_0000u32.to_be_bytes());
    fields.extend(0u32.to_be_bytes());
    fields.extend(1u16.to_be_bytes());
    // the compressor's name
    fields.extend([0; 32]);
    fields.extend(24u16.to_be_bytes());
    fields.extend((-1i16).to_be_bytes());
    sample_entry(fourcc, &fields, boxes)
}

/// A sound sample entry of `fourcc` in QuickTime's `version`, 0, 1 or 2,
/// then `boxes`. Version 2 holds `rate` and `channels` in its own fields,
/// and placeholders in those of version 0. Versions 0 and 1 hold a rate
/// of at most 65535
pub fn sound_entry(
    fourcc: &[u8; 4],
    version: u16,
    channels: u16,
    sample_size: u16,
    rate: u32,
    boxes: &[Vec<u8>],
) -> Vec<u8> {
    let mut fields = version.to_be_bytes().to_vec();
    fields.extend([0; 6]);
    let (v0_channels, v0_size, v0_rate) = match version {
        2 => (3, 16, 0x1_0000),
        _ => {
            let rate = u16::try_from(rate).expect("versions 0 and 1 hold a 16-bit rate");
            (channels, sample_size, u32::from(rate) << 16)
        }
    };
    fields.extend(v0_channels.to_be_bytes());
    fields.extend(v0_size.to_be_bytes());
    // the compression id and the packet size
    fields.extend([0; 4]);
    fields.extend(v0_rate.to_be_bytes());
    let bytes_per_sample = u32::from(sample_size / 8);
    match version {
        1 => {
            fields.extend(1u32.to_be_bytes());
            fields.extend(bytes_per_sample.to_be_bytes());
            fields.extend((bytes_per_sample * u32::from(channels)).to_be_bytes());
            fields.extend(2u32.to_be_bytes());
        }
        2 => {
            fields.extend(72u32.to_be_bytes());
            fields.extend(f64::from(rate).to_bits().to_be_bytes());
            fields.extend(u32::from(channels).to_be_bytes());
            fields.extend(0x7F00_0000u32.to_be_bytes());
            fields.extend(u32::from(sample_size).to_be_bytes());
            // the format flags
            fields.extend(0u32.to_be_bytes());
            fields.extend((bytes_per_sample * u32::from(channels)).to_be_bytes());
            fields.extend(1u32.to_be_bytes());
        }
        _ => {}
    }

    sample_entry(fourcc, &fields, boxes)
}

/// Where a version 2 sound entry holds its format flags: after the box's
/// header, the reserved bytes, the data reference index and 44 bytes of
/// fields
const FORMAT_FLAGS_OF_VERSION_2: Range<usize> = 60..64;

/// A stereo sound entry of `fourcc`, of `bits` at 48 kHz, then `boxes`
pub fn pcm_sound_entry(fourcc: &[u8; 4], bits: u16, boxes: &[Vec<u8>]) -> Vec<u8> {
    sound_entry(fourcc, 0, 2, bits, 48000, boxes)
}

/// A stereo `lpcm` entry of QuickTime version 2, of `bits` at 48 kHz, whose
/// format flags are `flags`: 1 float, 2 big-endian, 4 signed
pub fn lpcm_entry(flags: u32, bits: u16) -> Vec<u8> {
    let mut entry = sound_entry(b"lpcm", 2, 2, bits, 48000, &[]);
    entry[FORMAT_FLAGS_OF_VERSION_2].copy_from_slice(&flags.to_be_bytes());

    entry
}

/// The body of a table: its 32-bit count, then its entries
fn counted<E: AsRef<[u8]>>(entries: impl IntoIterator<Item = E>) -> Vec<u8> {
    let mut body = vec![0; 4];
    let mut count = 0u32;
    for entry in entries {
        body.extend_from_slice(entry.as_ref());
        count += 1;
    }

    body[..4].copy_from_slice(&count.to_be_bytes());
    body
}

/// Each of `words` in big-endian order
fn words(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|word| word.to_be_bytes()).collect()
}

/// A time field: 64 bits when `long`, else 32 bits, which `value` must fit
fn time_field(long: bool, value: u64) -> Vec<u8> {
    if long {
        value.to_be_bytes().to_vec()
    } else {
        let value = u32::try_from(value).expect("a time past 32 bits needs a long header");
        value.to_be_bytes().to_vec()
    }
}

/// Runs of equal values: each a count and the value
fn runs(values: impl Iterator<Item = u32>) -> Vec<(u32, u32)> {
    let mut runs: Vec<(u32, u32)> = Vec::new();
    for value in values {
        match runs.last_mut() {
            Some((count, last)) if *last == value => *count += 1,
            _ => runs.push((1, value)),
        }
    }

    runs
}

/// One sample of a built track
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mp4Sample {
    pub bytes: Vec<u8>,
    /// In the track's timescale
    pub duration: u32,
    pub composition_offset: i32,
    pub sync: bool,
}

impl Mp4Sample {
    /// A sync sample of `bytes`, presented as it decodes
    pub fn new(bytes: &[u8], duration: u32) -> Mp4Sample {
        Mp4Sample {
            bytes: bytes.to_vec(),
            duration,
            composition_offset: 0,
            sync: true,
        }
    }
}

/// One entry of a built `elst`
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mp4Edit {
    /// In the movie's timescale
    pub segment_duration: u64,
    /// In the track's timescale. -1 for an empty edit
    pub media_time: i64,
    /// In 16.16 fixed point
    pub media_rate: i32,
}

impl Mp4Edit {
    /// An edit at rate 1
    pub fn new(segment_duration: u64, media_time: i64) -> Mp4Edit {
        Mp4Edit {
            segment_duration,
            media_time,
            media_rate: 0x1_0000,
        }
    }
}

/// The `rap ` sample groups of a built track: an `sgpd` of `rap `
/// descriptions, and an `sbgp` that puts runs of samples in them
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mp4RandomAccess {
    /// The `rap ` descriptions in `sgpd`
    pub descriptions: u32,
    /// Each a count of samples and their description, from 1. 0 puts the
    /// samples in no group
    pub runs: Vec<(u32, u32)>,
    /// 0, 1 or 2. Version 0 has no default length, and takes a 1-byte
    /// description. Version 2 adds a default description index
    pub sgpd_version: u8,
    /// The default length of versions 1 and 2. 0 writes a length ahead of
    /// each description
    pub default_length: u32,
    /// 0, or 1 with a grouping type parameter
    pub sbgp_version: u8,
}

impl Mp4RandomAccess {
    /// Groups of `descriptions` and `runs`, in `sgpd` version 1 of 1-byte
    /// descriptions and in `sbgp` version 0
    pub fn new(descriptions: u32, runs: Vec<(u32, u32)>) -> Mp4RandomAccess {
        Mp4RandomAccess {
            descriptions,
            runs,
            sgpd_version: 1,
            default_length: 1,
            sbgp_version: 0,
        }
    }

    /// The `sgpd` and the `sbgp`
    fn boxes(&self) -> [Vec<u8>; 2] {
        let mut sgpd = b"rap ".to_vec();
        if self.sgpd_version >= 1 {
            sgpd.extend(self.default_length.to_be_bytes());
        }

        if self.sgpd_version >= 2 {
            sgpd.extend(0u32.to_be_bytes());
        }

        let description = match (self.sgpd_version, self.default_length) {
            (0, _) => vec![0],
            (_, 0) => vec![0, 0, 0, 1, 0],
            (_, length) => vec![0; length as usize],
        };
        sgpd.extend(counted((0..self.descriptions).map(|_| &description)));

        let mut sbgp = b"rap ".to_vec();
        if self.sbgp_version == 1 {
            sbgp.extend(0u32.to_be_bytes());
        }

        let pair = |&(count, description): &(u32, u32)| words(&[count, description]);
        sbgp.extend(counted(self.runs.iter().map(pair)));

        [
            mp4_full_box(b"sgpd", self.sgpd_version, 0, &sgpd),
            mp4_full_box(b"sbgp", self.sbgp_version, 0, &sbgp),
        ]
    }
}

/// A track of a built MP4 file. Its tables follow from its samples and
/// chunks, in the forms its fields pick
#[derive(Debug, Clone)]
pub struct Mp4Track {
    pub track_id: u32,
    pub handler: [u8; 4],
    /// Whole sample entries, for `stsd`
    pub entries: Vec<Vec<u8>>,
    pub timescale: u32,
    pub language: u16,
    pub samples: Vec<Mp4Sample>,
    /// The samples of each chunk, in order. The last count repeats
    pub chunk_sizes: Vec<u32>,
    /// The sample description each chunk uses, from 1, in order. The last
    /// repeats. None makes each chunk use the first
    pub chunk_descriptions: Vec<u32>,
    /// `None` writes no `edts`
    pub edits: Option<Vec<Mp4Edit>>,
    /// Each `tref` child: its type and the track ids it names
    pub references: Vec<([u8; 4], Vec<u32>)>,
    /// The body of `udta/name`
    pub name: Option<Vec<u8>>,
    /// The `tkhd` flags
    pub flags: u32,
    pub matrix: [i32; 9],
    /// The `tkhd` size, in whole pixels
    pub width: u16,
    pub height: u16,
    /// Version 1 of `tkhd`, `mdhd` and `elst`
    pub long_headers: bool,
    pub ctts_version: u8,
    /// One `stsz` size for every sample. The samples are all that size
    pub constant_size: bool,
    /// `stz2` with sizes of these bits, 4, 8 or 16, in place of `stsz`
    pub compact_sizes: Option<u8>,
    /// `co64` in place of `stco`
    pub large_offsets: bool,
    pub random_access: Option<Mp4RandomAccess>,
    /// Whole boxes that replace the `stbl` box of their type. One of a
    /// type `stbl` lacks joins it at its end
    pub table_boxes: Vec<Vec<u8>>,
}

impl Mp4Track {
    /// A track of `samples`, enabled and in the movie, one sample a chunk,
    /// with no edit list and the tables' plainest forms
    pub fn new(
        track_id: u32,
        handler: &[u8; 4],
        entry: Vec<u8>,
        timescale: u32,
        samples: Vec<Mp4Sample>,
    ) -> Mp4Track {
        Mp4Track {
            track_id,
            handler: *handler,
            entries: vec![entry],
            timescale,
            language: UNDETERMINED_LANGUAGE,
            samples,
            chunk_sizes: vec![1],
            chunk_descriptions: Vec::new(),
            edits: None,
            references: Vec::new(),
            name: None,
            flags: 0x3,
            matrix: IDENTITY_MATRIX,
            width: 0,
            height: 0,
            long_headers: false,
            ctts_version: 0,
            constant_size: false,
            compact_sizes: None,
            large_offsets: false,
            random_access: None,
            table_boxes: Vec::new(),
        }
    }

    /// The track's samples cut into its chunks
    fn chunks(&self) -> Vec<&[Mp4Sample]> {
        let mut chunks = Vec::new();
        let mut rest = self.samples.as_slice();
        let mut sizes = self.chunk_sizes.iter().copied();
        let mut size = 1;
        while !rest.is_empty() {
            size = sizes.next().unwrap_or(size).max(1);
            let (chunk, after) = rest.split_at((size as usize).min(rest.len()));
            chunks.push(chunk);
            rest = after;
        }

        chunks
    }

    /// The sum of the samples' durations, in the track's timescale
    fn duration(&self) -> u64 {
        self.samples.iter().map(|s| u64::from(s.duration)).sum()
    }

    /// The track's duration in `timescale`. 0 for a track of timescale 0
    fn duration_in(&self, timescale: u32) -> u64 {
        let ticks = self.duration() * u64::from(timescale);
        ticks.checked_div(self.timescale.into()).unwrap_or(0)
    }

    /// The `trak`, with its chunks at `chunk_offsets`
    fn trak(&self, movie_timescale: u32, chunk_offsets: &[u64]) -> Vec<u8> {
        let mut boxes = vec![self.tkhd(movie_timescale)];
        boxes.extend(self.edts());
        boxes.extend(self.tref());
        boxes.push(self.mdia(chunk_offsets));
        if let Some(name) = &self.name {
            boxes.push(mp4_box(b"udta", &mp4_box(b"name", name)));
        }

        mp4_box(b"trak", &boxes.concat())
    }

    fn tkhd(&self, movie_timescale: u32) -> Vec<u8> {
        let long = self.long_headers;
        // the creation and modification times
        let mut tkhd = [time_field(long, 0), time_field(long, 0)].concat();
        tkhd.extend(self.track_id.to_be_bytes());
        tkhd.extend([0; 4]);
        tkhd.extend(time_field(long, self.duration_in(movie_timescale)));
        // reserved, the layer and the alternate group
        tkhd.extend([0; 12]);
        let volume: u16 = if &self.handler == b"soun" { 0x100 } else { 0 };
        tkhd.extend(volume.to_be_bytes());
        tkhd.extend([0; 2]);
        tkhd.extend(self.matrix.iter().flat_map(|value| value.to_be_bytes()));
        tkhd.extend((u32::from(self.width) << 16).to_be_bytes());
        tkhd.extend((u32::from(self.height) << 16).to_be_bytes());

        mp4_full_box(b"tkhd", u8::from(long), self.flags, &tkhd)
    }

    /// The `edts` of the track's edits. `None` without edits
    fn edts(&self) -> Option<Vec<u8>> {
        let long = self.long_headers;
        let entry = |edit: &Mp4Edit| {
            let mut entry = time_field(long, edit.segment_duration);
            if long {
                entry.extend(edit.media_time.to_be_bytes());
            } else {
                let media_time = i32::try_from(edit.media_time)
                    .expect("a media time past 32 bits needs a long header");
                entry.extend(media_time.to_be_bytes());
            }

            entry.extend(edit.media_rate.to_be_bytes());
            entry
        };
        let entries = counted(self.edits.as_ref()?.iter().map(entry));
        let elst = mp4_full_box(b"elst", u8::from(long), 0, &entries);

        Some(mp4_box(b"edts", &elst))
    }

    /// The `tref` of the track's references. `None` without references
    fn tref(&self) -> Option<Vec<u8>> {
        if self.references.is_empty() {
            return None;
        }

        let children: Vec<u8> = (self.references.iter())
            .flat_map(|(kind, ids)| mp4_box(kind, &words(ids)))
            .collect();

        Some(mp4_box(b"tref", &children))
    }

    /// The `mdia`, with the track's chunks at `chunk_offsets`
    fn mdia(&self, chunk_offsets: &[u64]) -> Vec<u8> {
        let long = self.long_headers;
        // the creation and modification times
        let mut mdhd = [time_field(long, 0), time_field(long, 0)].concat();
        mdhd.extend(self.timescale.to_be_bytes());
        mdhd.extend(time_field(long, self.duration()));
        mdhd.extend(self.language.to_be_bytes());
        mdhd.extend([0; 2]);
        let mut hdlr = vec![0; 4];
        hdlr.extend(self.handler);
        hdlr.extend([0; 13]);
        let media_header = match &self.handler {
            b"vide" => mp4_full_box(b"vmhd", 0, 1, &[0; 8]),
            b"soun" => mp4_full_box(b"smhd", 0, 0, &[0; 4]),
            _ => mp4_full_box(b"nmhd", 0, 0, &[]),
        };
        let url = mp4_full_box(b"url ", 0, 1, &[]);
        let dref = mp4_full_box(b"dref", 0, 0, &counted([url]));
        let minf = [
            media_header,
            mp4_box(b"dinf", &dref),
            self.stbl(chunk_offsets),
        ];
        let mdia = [
            mp4_full_box(b"mdhd", u8::from(long), 0, &mdhd),
            mp4_full_box(b"hdlr", 0, 0, &hdlr),
            mp4_box(b"minf", &minf.concat()),
        ];

        mp4_box(b"mdia", &mdia.concat())
    }

    fn stbl(&self, chunk_offsets: &[u64]) -> Vec<u8> {
        let samples = &self.samples;
        let pair = |&(count, value): &(u32, u32)| words(&[count, value]);
        let durations = runs(samples.iter().map(|sample| sample.duration));
        let mut boxes = vec![
            mp4_full_box(b"stsd", 0, 0, &counted(&self.entries)),
            mp4_full_box(b"stts", 0, 0, &counted(durations.iter().map(pair))),
        ];
        if samples.iter().any(|sample| sample.composition_offset != 0) {
            let offsets = samples
                .iter()
                .map(|sample| sample.composition_offset as u32);
            let ctts = counted(runs(offsets).iter().map(pair));
            boxes.push(mp4_full_box(b"ctts", self.ctts_version, 0, &ctts));
        }

        if samples.iter().any(|sample| !sample.sync) {
            let numbers = (1u32..).zip(samples).filter(|(_, sample)| sample.sync);
            let stss = counted(numbers.map(|(number, _)| number.to_be_bytes()));
            boxes.push(mp4_full_box(b"stss", 0, 0, &stss));
        }

        boxes.push(self.stsc());
        boxes.push(self.sample_sizes());
        boxes.push(self.chunk_offsets(chunk_offsets));
        if let Some(groups) = &self.random_access {
            boxes.extend(groups.boxes());
        }

        for replacement in &self.table_boxes {
            let kind = &replacement[4..8];
            match boxes.iter().position(|built| &built[4..8] == kind) {
                Some(at) => boxes[at] = replacement.clone(),
                None => boxes.push(replacement.clone()),
            }
        }

        mp4_box(b"stbl", &boxes.concat())
    }

    /// The `stsc`: a run for each change in the samples a chunk holds, or
    /// in the description it uses
    fn stsc(&self) -> Vec<u8> {
        let mut runs: Vec<(u32, u32, u32)> = Vec::new();
        let mut descriptions = self.chunk_descriptions.iter().copied();
        let mut description = 1;
        for (first_chunk, chunk) in (1u32..).zip(self.chunks()) {
            let size = chunk.len() as u32;
            description = descriptions.next().unwrap_or(description);
            let same = |&(_, last, used): &(u32, u32, u32)| last == size && used == description;
            if !runs.last().is_some_and(same) {
                runs.push((first_chunk, size, description));
            }
        }

        let entry = |&(first_chunk, size, description): &(u32, u32, u32)| {
            words(&[first_chunk, size, description])
        };

        mp4_full_box(b"stsc", 0, 0, &counted(runs.iter().map(entry)))
    }

    /// The `stz2`, or the `stsz` of a size a sample or of one size
    fn sample_sizes(&self) -> Vec<u8> {
        let sizes: Vec<u32> = (self.samples.iter())
            .map(|sample| sample.bytes.len() as u32)
            .collect();
        let count = sizes.len() as u32;
        if let Some(bits) = self.compact_sizes {
            let mut body = vec![0, 0, 0, bits];
            body.extend(count.to_be_bytes());
            match bits {
                4 => body.extend(
                    sizes
                        .chunks(2)
                        .map(|pair| (pair[0] << 4 | pair.get(1).copied().unwrap_or(0)) as u8),
                ),
                8 => body.extend(sizes.iter().map(|&size| size as u8)),
                _ => body.extend(sizes.iter().flat_map(|&size| (size as u16).to_be_bytes())),
            }

            return mp4_full_box(b"stz2", 0, 0, &body);
        }

        let body = if self.constant_size {
            words(&[sizes.first().copied().unwrap_or(0), count])
        } else {
            [words(&[0, count]), words(&sizes)].concat()
        };

        mp4_full_box(b"stsz", 0, 0, &body)
    }

    /// The `co64`, or the `stco`, of `chunk_offsets`
    fn chunk_offsets(&self, chunk_offsets: &[u64]) -> Vec<u8> {
        if self.large_offsets {
            let co64 = counted(chunk_offsets.iter().map(|offset| offset.to_be_bytes()));
            return mp4_full_box(b"co64", 0, 0, &co64);
        }

        let short = |&offset: &u64| {
            let offset = u32::try_from(offset).expect("an offset past 32 bits needs co64");
            offset.to_be_bytes()
        };

        mp4_full_box(b"stco", 0, 0, &counted(chunk_offsets.iter().map(short)))
    }
}

/// A built MP4 file. Its `mdat` holds the tracks' chunks, the first chunk
/// of each track in track order, then the second of each, and so on
#[derive(Debug, Clone)]
pub struct Mp4File {
    /// The `ftyp`'s major and compatible brands. `None` writes no `ftyp`
    pub brands: Option<([u8; 4], Vec<[u8; 4]>)>,
    /// The `mvhd` timescale
    pub timescale: u32,
    /// Version 1 of `mvhd`
    pub long_header: bool,
    pub tracks: Vec<Mp4Track>,
    /// `moov` ahead of `mdat`, or after it
    pub moov_first: bool,
    /// A 64-bit size on `mdat`
    pub large_mdat: bool,
    /// Whole boxes after `ftyp`, ahead of `moov` and `mdat`
    pub leading_boxes: Vec<Vec<u8>>,
    /// Whole boxes in `moov`, after its tracks
    pub movie_boxes: Vec<Vec<u8>>,
}

impl Mp4File {
    /// A file of `tracks` as ffmpeg writes one by default: brand `isom`,
    /// a timescale of 1000, `moov` last
    pub fn new(tracks: Vec<Mp4Track>) -> Mp4File {
        Mp4File {
            brands: Some((*b"isom", vec![*b"isom", *b"iso2", *b"mp41"])),
            timescale: 1000,
            long_header: false,
            tracks,
            moov_first: false,
            large_mdat: false,
            leading_boxes: Vec::new(),
            movie_boxes: Vec::new(),
        }
    }

    /// The whole file: `ftyp`, the leading boxes, then `moov` and `mdat`
    /// in the order the file picks
    pub fn bytes(&self) -> Vec<u8> {
        let ftyp = match &self.brands {
            Some((major, compatible)) => ftyp(major, &compatible.iter().collect::<Vec<_>>()),
            None => Vec::new(),
        };
        let leading = self.leading_boxes.concat();

        // the chunks in `mdat` order, and where each starts in its body
        let chunks: Vec<Vec<&[Mp4Sample]>> = self.tracks.iter().map(Mp4Track::chunks).collect();
        let rounds = chunks.iter().map(Vec::len).max().unwrap_or(0);
        let mut media = Vec::new();
        let mut placed: Vec<Vec<u64>> = vec![Vec::new(); self.tracks.len()];
        for round in 0..rounds {
            for (track, chunks) in chunks.iter().enumerate() {
                let Some(chunk) = chunks.get(round) else {
                    continue;
                };
                placed[track].push(media.len() as u64);
                chunk.iter().for_each(|sample| media.extend(&sample.bytes));
            }
        }

        let mdat = if self.large_mdat {
            mp4_large_box(b"mdat", &media)
        } else {
            mp4_box(b"mdat", &media)
        };
        let mdat_header = (mdat.len() - media.len()) as u64;

        let moov_at = |base: u64| self.moov(&placed, base);
        let ahead = (ftyp.len() + leading.len()) as u64;
        if self.moov_first {
            let moov_length = moov_at(0).len() as u64;
            let moov = moov_at(ahead + moov_length + mdat_header);
            [ftyp, leading, moov, mdat].concat()
        } else {
            let moov = moov_at(ahead + mdat_header);
            [ftyp, leading, mdat, moov].concat()
        }
    }

    /// The `moov`, the chunks of `placed` counted from `base`
    fn moov(&self, placed: &[Vec<u64>], base: u64) -> Vec<u8> {
        let durations = self
            .tracks
            .iter()
            .map(|track| track.duration_in(self.timescale));
        let duration = durations.max().unwrap_or(0);
        let long = self.long_header;

        // the creation and modification times
        let mut mvhd = [time_field(long, 0), time_field(long, 0)].concat();
        mvhd.extend(self.timescale.to_be_bytes());
        mvhd.extend(time_field(long, duration));
        // the rate and the volume
        mvhd.extend(0x1_0000u32.to_be_bytes());
        mvhd.extend(0x100u16.to_be_bytes());
        mvhd.extend([0; 10]);
        mvhd.extend(IDENTITY_MATRIX.iter().flat_map(|value| value.to_be_bytes()));
        mvhd.extend([0; 24]);
        let next_track_id = self.tracks.iter().map(|t| t.track_id).max().unwrap_or(0) + 1;
        mvhd.extend(next_track_id.to_be_bytes());

        let mut boxes = vec![mp4_full_box(b"mvhd", u8::from(long), 0, &mvhd)];
        for (track, offsets) in self.tracks.iter().zip(placed) {
            let offsets: Vec<u64> = offsets.iter().map(|offset| base + offset).collect();
            boxes.push(track.trak(self.timescale, &offsets));
        }

        boxes.extend(self.movie_boxes.iter().cloned());

        mp4_box(b"moov", &boxes.concat())
    }
}

/// The boxes of `body` from its start: each one's type and its whole bytes
fn boxes_of(body: &[u8]) -> Vec<([u8; 4], &[u8])> {
    let mut found = Vec::new();
    let mut rest = body;
    while rest.len() >= 8 {
        let size = u32::from_be_bytes(rest[..4].try_into().unwrap()) as usize;
        let kind = rest[4..8].try_into().unwrap();
        found.push((kind, &rest[..size]));
        rest = &rest[size..];
    }

    found
}

/// `whole`, a box, with its first child of `kind` replaced by what `replace`
/// makes of it
fn with_child(whole: &[u8], kind: &[u8; 4], replace: impl FnOnce(&[u8]) -> Vec<u8>) -> Vec<u8> {
    with_nth_child(whole, kind, 0, replace)
}

/// `whole`, a box, with its child of `kind` at `place` among those of
/// `kind`, from 0, replaced by what `replace` makes of it
fn with_nth_child(
    whole: &[u8],
    kind: &[u8; 4],
    place: usize,
    replace: impl FnOnce(&[u8]) -> Vec<u8>,
) -> Vec<u8> {
    let mut replace = Some(replace);
    let mut children = Vec::new();
    let mut of_kind = 0;
    for (child_kind, child) in boxes_of(&whole[8..]) {
        let replaced = &child_kind == kind && of_kind == place;
        of_kind += usize::from(&child_kind == kind);
        match replace.take_if(|_| replaced) {
            Some(replace) => children.extend(replace(child)),
            None => children.extend_from_slice(child),
        }
    }

    mp4_box(whole[4..8].try_into().unwrap(), &children)
}

/// Where the `moov` of `file` starts. It must be the file's last box
fn moov_at_the_end(file: &[u8]) -> usize {
    let top = boxes_of(file);
    let (kind, moov) = top.last().expect("a box");
    assert_eq!(kind, b"moov", "the moov comes last");

    file.len() - moov.len()
}

/// The MP4 `file`, its `moov` last, with the `tkhd` of its track at
/// `place`, from 0, stating a picture `width` pixels wide. The width and
/// the height end the box, each a 16.16 fixed-point number (ISO/IEC
/// 14496-12, 8.3.2)
pub fn with_track_width(file: &[u8], place: usize, width: u32) -> Vec<u8> {
    let moov_at = moov_at_the_end(file);
    let moov = with_nth_child(&file[moov_at..], b"trak", place, |trak| {
        with_child(trak, b"tkhd", |tkhd| {
            let mut tkhd = tkhd.to_vec();
            let at = tkhd.len() - 8;
            tkhd[at..at + 4].copy_from_slice(&(width << 16).to_be_bytes());
            tkhd
        })
    });

    [&file[..moov_at], &moov].concat()
}

/// The MP4 `file`, its `moov` last, with each composition offset of its
/// first track lowered by the first one and by the first sample's duration.
/// Its `ctts` becomes version 1, whose offsets are signed. The track's first
/// shown frame then starts a frame before 0, without an edit list to move
/// it. The track must have a `ctts` of version 0
pub fn with_first_track_shown_a_frame_early(file: &[u8]) -> Vec<u8> {
    let moov_at = moov_at_the_end(file);
    let moov = with_child(&file[moov_at..], b"trak", |trak| {
        with_child(trak, b"mdia", |mdia| {
            with_child(mdia, b"minf", |minf| {
                with_child(minf, b"stbl", composition_offsets_a_frame_early)
            })
        })
    });

    [&file[..moov_at], &moov].concat()
}

/// `stbl`, a sample table box, with each composition offset lowered by the
/// first one and by the first sample's duration, in a `ctts` of version 1
fn composition_offsets_a_frame_early(stbl: &[u8]) -> Vec<u8> {
    let children = boxes_of(&stbl[8..]);
    let child = |kind: &[u8; 4]| {
        let found = children.iter().find(|(child_kind, _)| child_kind == kind);
        found.map(|(_, child)| *child).expect("the child box")
    };
    let word = |bytes: &[u8], at: usize| u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap());
    let (stts, ctts) = (child(b"stts"), child(b"ctts"));
    assert_eq!(ctts[8], 0, "a ctts of version 0");
    // past the header, the version and flags, the entry count and the first
    // entry's sample count
    let lowered = i64::from(word(ctts, 20)) + i64::from(word(stts, 20));
    let mut entries = ctts[12..16].to_vec();
    let (each_entry, _) = ctts[16..].as_chunks::<8>();
    for entry in each_entry {
        let earlier = i32::try_from(i64::from(word(entry, 4)) - lowered).unwrap();
        entries.extend_from_slice(&entry[..4]);
        entries.extend(earlier.to_be_bytes());
    }

    let ctts = mp4_full_box(b"ctts", 1, 0, &entries);
    with_child(stbl, b"ctts", |_| ctts)
}

/// The MP4 `file`, its `moov` last, with the edit list of its track at
/// `place`, from 0, made `edits`: each a segment duration and a media time.
/// The track must have an edit list already
pub fn with_track_edits(file: &[u8], place: usize, edits: &[(u32, i32)]) -> Vec<u8> {
    let moov_at = moov_at_the_end(file);
    let mut elst = (edits.len() as u32).to_be_bytes().to_vec();
    for &(duration, media_time) in edits {
        elst.extend(duration.to_be_bytes());
        elst.extend(media_time.to_be_bytes());
        elst.extend(0x1_0000u32.to_be_bytes());
    }

    let edts = mp4_box(b"edts", &mp4_full_box(b"elst", 0, 0, &elst));
    let moov = with_nth_child(&file[moov_at..], b"trak", place, |trak| {
        with_child(trak, b"edts", |_| edts)
    });

    [&file[..moov_at], &moov].concat()
}

/// One run of a track in a fragment of a built file
#[derive(Debug, Clone)]
pub struct Mp4Run {
    pub track_id: u32,
    /// The `tfdt` of the run's `traf`. `None` writes none
    pub decode_time: Option<u64>,
    pub samples: Vec<Mp4Sample>,
}

/// An `mvex` of a `trex` for each of `track_ids`. Each names the first
/// sample description, and gives no other default
pub fn mp4_mvex(track_ids: &[u32]) -> Vec<u8> {
    let trex = |track_id: &u32| {
        let fields = [*track_id, 1, 0, 0, 0].map(u32::to_be_bytes);
        mp4_full_box(b"trex", 0, 0, fields.as_flattened())
    };
    let boxes: Vec<u8> = track_ids.iter().flat_map(trex).collect();

    mp4_box(b"mvex", &boxes)
}

/// `file`, a built MP4 file, followed by `fragments`: a `moof` and an
/// `mdat` for each. A `moof` holds a `traf` for each run: a `tfhd` that
/// counts from the `moof`, a `tfdt` where the run states its time, and a
/// `trun` of version 1 that states each sample's duration, size, flags and
/// composition offset. The `mdat` holds the runs' samples in their order
pub fn with_fragments(file: &[u8], fragments: &[Vec<Mp4Run>]) -> Vec<u8> {
    // a data offset, and each field of a sample
    const STATES_ALL: u32 = 0x1 | 0x100 | 0x200 | 0x400 | 0x800;
    // a sample that depends on no other, and one that does and is no sync
    // sample
    const SYNC: u32 = 0x0200_0000;
    const NOT_SYNC: u32 = 0x0101_0000;
    const DEFAULT_BASE_IS_MOOF: u32 = 0x2_0000;

    let mut out = file.to_vec();
    for (sequence, runs) in (1u32..).zip(fragments) {
        // `data_at` is where the first run's bytes start, from the `moof`
        let moof = |data_at: u32| {
            let mut boxes = mp4_full_box(b"mfhd", 0, 0, &sequence.to_be_bytes());
            let mut run_at = data_at;
            for run in runs {
                let track_id = run.track_id.to_be_bytes();
                let tfhd = mp4_full_box(b"tfhd", 0, DEFAULT_BASE_IS_MOOF, &track_id);
                let tfdt = (run.decode_time).map_or(Vec::new(), |time| {
                    mp4_full_box(b"tfdt", 1, 0, &time.to_be_bytes())
                });
                let mut trun = (run.samples.len() as u32).to_be_bytes().to_vec();
                trun.extend(run_at.to_be_bytes());
                for sample in &run.samples {
                    let size = sample.bytes.len() as u32;
                    trun.extend(sample.duration.to_be_bytes());
                    trun.extend(size.to_be_bytes());
                    trun.extend(if sample.sync { SYNC } else { NOT_SYNC }.to_be_bytes());
                    trun.extend(sample.composition_offset.to_be_bytes());
                    run_at += size;
                }

                let trun = mp4_full_box(b"trun", 1, STATES_ALL, &trun);
                boxes.extend(mp4_box(b"traf", &[tfhd, tfdt, trun].concat()));
            }

            mp4_box(b"moof", &boxes)
        };
        // the `moof` is as long whatever the offset it states
        let moof_length = moof(0).len() as u32;
        out.extend(moof(moof_length + 8));
        let samples = runs.iter().flat_map(|run| &run.samples);
        let data: Vec<u8> = samples.flat_map(|sample| sample.bytes.clone()).collect();
        out.extend(mp4_box(b"mdat", &data));
    }

    out
}

/// The MP4 `file`, its `moov` last, without the edit list of its track at
/// `place`, from 0
pub fn without_track_edits(file: &[u8], place: usize) -> Vec<u8> {
    let moov_at = moov_at_the_end(file);
    let moov = with_nth_child(&file[moov_at..], b"trak", place, |trak| {
        with_child(trak, b"edts", |_| Vec::new())
    });

    [&file[..moov_at], &moov].concat()
}
