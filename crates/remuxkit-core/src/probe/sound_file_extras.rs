use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use super::{ContainerInfo, EndTag};

/// The formats, as ffprobe names them, of the files whose end tag the probe
/// reads: FLAC and WavPack
const END_TAGGED_FORMATS: [&str; 2] = ["flac", "wv"];

/// The format, as ffprobe names it, of WavPack
const WAVPACK_FORMAT: &str = "wv";

/// The bytes of an ID3v1 tag, which are the last of a file
const ID3V1_BYTES: usize = 128;

/// How an ID3v1 tag starts
const ID3V1_START: &[u8] = b"TAG";

/// The bytes of an APE tag's footer, which ends the tag
const APE_FOOTER_BYTES: usize = 32;

/// How an APE tag's footer starts
const APE_FOOTER_START: &[u8] = b"APETAGEX";

/// The tag that `tail`, the last bytes of a file, ends with. A tail of 128
/// bytes tells either tag. An APE tag that an ID3v1 tag follows is not the
/// last tag
pub(super) fn end_tag_of(tail: &[u8]) -> Option<EndTag> {
    let last = |bytes: usize| tail.len().checked_sub(bytes).map(|from| &tail[from..]);
    if last(ID3V1_BYTES).is_some_and(|tag| tag.starts_with(ID3V1_START)) {
        return Some(EndTag::Id3v1);
    }

    let footer = last(APE_FOOTER_BYTES).filter(|footer| footer.starts_with(APE_FOOTER_START));

    footer.map(|_| EndTag::Ape)
}

/// The last bytes of the file `input`, as many as an ID3v1 tag has or the
/// whole file where it is shorter
fn read_tail(input: &Path) -> io::Result<Vec<u8>> {
    let mut file = File::open(input)?;
    let length = file.metadata()?.len();
    let tail = length.min(ID3V1_BYTES as u64);
    file.seek(SeekFrom::Start(length - tail))?;
    let mut bytes = Vec::with_capacity(ID3V1_BYTES);
    file.take(tail).read_to_end(&mut bytes)?;

    Ok(bytes)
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

    end_tag_of(&tail.ok()?.ok()?)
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
