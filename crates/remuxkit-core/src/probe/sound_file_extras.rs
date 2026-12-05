use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use super::{ContainerInfo, EndTag};

/// The formats, as ffprobe names them, of the files whose end tag the probe
/// reads: FLAC and WavPack
const END_TAGGED_FORMATS: [&str; 2] = ["flac", "wv"];

/// The format, as ffprobe names it, of WavPack
const WAVPACK_FORMAT: &str = "wv";

/// The format, as ffprobe names it, of FLAC
const FLAC_FORMAT: &str = "flac";

/// The bytes of an ID3v1 tag, which are the last of a file
const ID3V1_BYTES: usize = 128;

/// How an ID3v1 tag starts
const ID3V1_START: &[u8] = b"TAG";

/// The bytes of an APE tag's footer, which ends the tag. The tag's header,
/// where it has one, takes as many
const APE_FOOTER_BYTES: usize = 32;

/// How an APE tag's footer starts
const APE_FOOTER_START: &[u8] = b"APETAGEX";

/// The flag in an APE footer's flags that says the tag has a header
const APE_HAS_A_HEADER: u32 = 1 << 31;

/// The flag in the flags of an APE tag's header or footer that says it is
/// the header
const APE_IS_THE_HEADER: u32 = 1 << 29;

/// The versions of the APE tag: APEv1 and APEv2
const APE_VERSIONS: [u32; 2] = [1000, 2000];

/// The bytes of an ID3v2 tag's footer and of its header (ID3v2.4, 3.1 and
/// 3.4)
const ID3V2_FOOTER_BYTES: usize = 10;

/// How an ID3v2 tag's footer starts
const ID3V2_FOOTER_START: &[u8] = b"3DI";

/// How the tags that may stand ahead of an ID3v1 tag end: Lyrics3v1, whose
/// length nothing states, and Lyrics3v2
const LYRICS3_ENDS: [&[u8]; 2] = [b"LYRICSEND", b"LYRICS200"];

/// How the enhanced ID3v1 tag starts. It takes the 227 bytes ahead of an
/// ID3v1 tag
const ENHANCED_ID3V1_START: &[u8] = b"TAG+";
const ENHANCED_ID3V1_BYTES: usize = 227;

/// The last bytes of a file that the probe reads for its end tags. They
/// hold an ID3v1 tag, the footer ahead of it, and the start of an enhanced
/// ID3v1 tag
const TAIL_BYTES: u64 = 512;

/// The tag that `tail`, the last bytes of a file, ends with. A tail of 128
/// bytes tells each tag. An APE tag that an ID3v1 tag follows is not the
/// last tag
pub(super) fn end_tag_of(tail: &[u8]) -> Option<EndTag> {
    let last = |bytes: usize| tail.len().checked_sub(bytes).map(|from| &tail[from..]);
    if last(ID3V1_BYTES).is_some_and(|tag| tag.starts_with(ID3V1_START)) {
        return Some(EndTag::Id3v1);
    }
    if last(APE_FOOTER_BYTES).is_some_and(|footer| footer.starts_with(APE_FOOTER_START)) {
        return Some(EndTag::Ape);
    }

    let footer = last(ID3V2_FOOTER_BYTES).filter(|footer| footer.starts_with(ID3V2_FOOTER_START));

    footer.map(|_| EndTag::Id3v2)
}

/// The bytes of the APE tag whose footer `bytes` ends with, its header
/// too. `None` where `bytes` ends with no APE footer that reads
fn ape_tag_bytes(bytes: &[u8]) -> Option<u64> {
    let footer = bytes.get(bytes.len().checked_sub(APE_FOOTER_BYTES)?..)?;
    let field = |at: usize| Some(u32::from_le_bytes(*footer.get(at..)?.first_chunk()?));
    let (version, size, flags) = (field(8)?, field(12)?, field(20)?);
    let is_a_footer = footer.starts_with(APE_FOOTER_START) && flags & APE_IS_THE_HEADER == 0;
    if !is_a_footer || !APE_VERSIONS.contains(&version) || size < APE_FOOTER_BYTES as u32 {
        return None;
    }

    let header = u64::from(flags & APE_HAS_A_HEADER != 0) * APE_FOOTER_BYTES as u64;

    Some(u64::from(size) + header)
}

/// The bytes of the ID3v2 tag whose footer `bytes` ends with: its header,
/// its frames and its footer. `None` where `bytes` ends with no ID3v2
/// footer that reads
fn id3v2_tag_bytes(bytes: &[u8]) -> Option<u64> {
    let footer = bytes.get(bytes.len().checked_sub(ID3V2_FOOTER_BYTES)?..)?;
    let size = footer.get(6..)?;
    if !footer.starts_with(ID3V2_FOOTER_START) || size.iter().any(|byte| *byte >= 0x80) {
        return None;
    }

    // four bytes of seven bits each (ID3v2.4, 6.2)
    let frames = size
        .iter()
        .fold(0, |size, byte| size << 7 | u64::from(*byte));

    Some(frames + 2 * ID3V2_FOOTER_BYTES as u64)
}

/// The kinds of the tags at the end of a file of `file_length` bytes, in
/// the file's order, and how many bytes the tags take. `tail` holds the
/// file's last bytes. An ID3v1 tag may end the file. An APE tag or an ID3v2
/// tag with a footer may end the file or stand ahead of the ID3v1 tag.
///
/// `None` for a file that ends with no tag. `None` too where a tag whose
/// length nothing states stands ahead of the ID3v1 tag, and where a tag
/// states more bytes than the file has
pub(super) fn end_tags_in(tail: &[u8], file_length: u64) -> Option<(Vec<EndTag>, u64)> {
    let id3v1 =
        tail.len() >= ID3V1_BYTES && tail[tail.len() - ID3V1_BYTES..].starts_with(ID3V1_START);
    let before = &tail[..tail.len() - usize::from(id3v1) * ID3V1_BYTES];
    let enhanced = (before.len().checked_sub(ENHANCED_ID3V1_BYTES))
        .is_some_and(|at| before[at..].starts_with(ENHANCED_ID3V1_START));
    if id3v1 && (enhanced || LYRICS3_ENDS.iter().any(|end| before.ends_with(end))) {
        return None;
    }

    let ape = ape_tag_bytes(before).map(|bytes| (EndTag::Ape, bytes));
    let ahead = ape.or_else(|| id3v2_tag_bytes(before).map(|bytes| (EndTag::Id3v2, bytes)));
    let bytes = u64::from(id3v1) * ID3V1_BYTES as u64 + ahead.map_or(0, |(_, bytes)| bytes);
    let kinds = (ahead.map(|(kind, _)| kind).into_iter()).chain(id3v1.then_some(EndTag::Id3v1));

    (bytes > 0 && bytes <= file_length).then(|| (kinds.collect(), bytes))
}

/// The last bytes of the file `input`, `TAIL_BYTES` of them or the whole
/// file where it is shorter, and the file's length
fn read_tail(input: &Path) -> io::Result<(Vec<u8>, u64)> {
    let mut file = File::open(input)?;
    let length = file.metadata()?.len();
    let tail = length.min(TAIL_BYTES);
    file.seek(SeekFrom::Start(length - tail))?;
    let mut bytes = Vec::with_capacity(TAIL_BYTES as usize);
    file.take(tail).read_to_end(&mut bytes)?;

    Ok((bytes, length))
}

/// The tags at the end of a file, where each states its length
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EndTags {
    /// The bytes the tags take
    pub(crate) bytes: u64,
    /// The kinds of the tags, in the file's order
    pub(crate) kinds: Vec<EndTag>,
    /// The file's last bytes, as many as the probe reads of its end. They
    /// end with the tags
    pub(crate) tail: Vec<u8>,
}

/// The tags at the end of the file `input` (`end_tags_in`). `None` for a
/// file that ends with no tag, for one whose tags do not each state their
/// length, and for a file that cannot be read
pub(crate) fn end_tags_of_file(input: &Path) -> Option<EndTags> {
    let (tail, length) = read_tail(input).ok()?;
    let (kinds, bytes) = end_tags_in(&tail, length)?;

    Some(EndTags { bytes, kinds, tail })
}

/// The tag the file `input` ends with (`end_tag_of`), where `container`
/// says it is a FLAC or a WavPack file. `None` for a file of another kind,
/// and for a file that cannot be read.
///
/// Must be called from within a tokio runtime
pub(super) async fn read_end_tag(input: &Path, container: &ContainerInfo) -> Option<EndTag> {
    let format = container.format.as_deref()?;
    if !END_TAGGED_FORMATS.contains(&format) {
        return None;
    }

    let input = input.to_owned();
    let tail = tokio::task::spawn_blocking(move || read_tail(&input)).await;
    let (tail, _) = tail.ok()?.ok()?;

    end_tag_of(&tail)
}

/// How many bytes the tags at the end of the file `input` take
/// (`end_tags_in`), where `container` says it is a FLAC or a WavPack
/// file. `None` for a file of another kind, and for a file that cannot be
/// read.
///
/// Must be called from within a tokio runtime
pub(super) async fn read_end_tag_bytes(input: &Path, container: &ContainerInfo) -> Option<u64> {
    let format = container.format.as_deref()?;
    if !END_TAGGED_FORMATS.contains(&format) {
        return None;
    }

    let input = input.to_owned();
    let tags = tokio::task::spawn_blocking(move || end_tags_of_file(&input)).await;

    tags.ok()?.map(|tags| tags.bytes)
}

/// Whether the STREAMINFO of the file `input` states a sample rate of 0,
/// where `container` says it is a FLAC file. ffmpeg times the frames of such
/// a file in ticks of 90 kHz, as if each frame's samples were ticks
/// [measured]. `false` for a file of another kind, and for a file whose
/// header does not read.
///
/// Must be called from within a tokio runtime
pub(super) async fn read_flac_rate_unstated(input: &Path, container: &ContainerInfo) -> bool {
    if container.format.as_deref() != Some(FLAC_FORMAT) {
        return false;
    }

    let input = input.to_owned();
    let rate = tokio::task::spawn_blocking(move || crate::mux::flac_stated_rate_of_file(&input));

    rate.await.ok().flatten() == Some(0)
}

/// The name of the correction file of the WavPack file `input`, as
/// mkvmerge looks for it: the file's name with a `c` added [measured,
/// mkvmerge v100]
pub(super) fn correction_file_of(input: &Path) -> PathBuf {
    let mut name = input.as_os_str().to_owned();
    name.push("c");

    PathBuf::from(name)
}

/// Whether a correction file lies beside the file `input`
/// (`correction_file_of`), where `container` says it is a WavPack file.
/// `false` for a file of another kind.
///
/// Must be called from within a tokio runtime
pub(super) async fn has_correction_file(input: &Path, container: &ContainerInfo) -> bool {
    if container.format.as_deref() != Some(WAVPACK_FORMAT) {
        return false;
    }

    let beside = tokio::fs::metadata(correction_file_of(input)).await;

    beside.is_ok_and(|beside| beside.is_file())
}
