use muxkit::ebml::{write_element, write_uint};
use muxkit::{BlockAdditionMapping, id};

/// The TrackType of video (RFC 9559, 5.1.4.1.3)
const VIDEO: u64 = 1;

/// The language of a track whose language is not known, in ISO 639-2 and
/// in BCP 47
const UNDETERMINED: &[u8] = b"und";

/// The width and the height a frame of `size` is shown at, as mkvmerge
/// shows it. A sample aspect ratio of 1 or more widens the frame, and one
/// of less makes it taller, each to the nearest pixel. A frame without a
/// ratio is shown at its own size
fn display_size(size: (u64, u64), sample_aspect_ratio: Option<(u32, u32)>) -> (u64, u64) {
    let (width, height) = size;
    let Some((across, down)) = sample_aspect_ratio else {
        return size;
    };
    let (across, down) = (u64::from(across), u64::from(down));
    let nearest =
        |numerator: u64, denominator: u64| (2 * numerator + denominator) / (2 * denominator);

    match across >= down {
        true => (nearest(width * across, down), height),
        false => (width, nearest(height * down, across)),
    }
}

/// The data of the TrackEntry of a bare stream of pictures, as mkvmerge
/// writes it: the number 1, the type, lacing off, the language in both
/// forms, `codec_id`, a frame lasting `frame_nanos`, the frame's `size` and
/// the size the sample aspect ratio shows it at, `mappings`, and `record`
/// as the CodecPrivate. The plan gives the track its UID
pub(super) fn entry_data(
    codec_id: &[u8],
    record: &[u8],
    size: (u64, u64),
    sample_aspect_ratio: Option<(u32, u32)>,
    frame_nanos: u64,
    mappings: &[BlockAdditionMapping],
) -> Vec<u8> {
    let mut video = Vec::new();
    write_uint(&mut video, id::PIXEL_WIDTH, size.0);
    write_uint(&mut video, id::PIXEL_HEIGHT, size.1);
    let (display_width, display_height) = display_size(size, sample_aspect_ratio);
    write_uint(&mut video, id::DISPLAY_WIDTH, display_width);
    write_uint(&mut video, id::DISPLAY_HEIGHT, display_height);

    let mut data = Vec::new();
    write_uint(&mut data, id::TRACK_NUMBER, 1);
    write_uint(&mut data, id::TRACK_TYPE, VIDEO);
    write_uint(&mut data, id::FLAG_LACING, 0);
    write_element(&mut data, id::LANGUAGE, UNDETERMINED);
    write_element(&mut data, id::CODEC_ID, codec_id);
    write_uint(&mut data, id::DEFAULT_DURATION, frame_nanos);
    write_element(&mut data, id::LANGUAGE_BCP47, UNDETERMINED);
    write_element(&mut data, id::VIDEO, &video);
    for mapping in mappings {
        mapping.write(&mut data);
    }
    write_element(&mut data, id::CODEC_PRIVATE, record);

    data
}
