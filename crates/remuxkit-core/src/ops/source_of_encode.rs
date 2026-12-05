use std::borrow::Cow;

use super::bake::{baked_hdr10, written_level6};
use super::encode::frames_ffmpeg_reads;
use super::mkvmerge_move::reader_start_and_length_secs;
use crate::backends::ffmpeg::{known_siting, whole_mastering_display};
use crate::probe::{ContainerInfo, Hdr10Info, Level6, VideoTrack};
use crate::spec::{Intents, RpuSource, bakes_fel, carries_rpu};

/// The track the encode in `intents` starts from. It is `source` as its
/// bake describes it when `intents` bake the FEL. It is `source` with the
/// static values of `level6_static_values` when the encode takes them from
/// L6. It is `source` itself otherwise. Its frames are those ffmpeg reads
/// (`frames_ffmpeg_reads`). A bake reads every frame the probe counts: a
/// Matroska file's, or the blocks remuxkit's MP4 reader gives. A bake of an
/// MP4 track starts and lasts as the reader times those blocks. ffprobe's
/// start and length follow the track's edit list instead. `container` is
/// the file `source` is in. `into_webm` says whether the output is a WebM
/// file that keeps the track
pub(crate) fn source_of_encode<'a>(
    intents: &Intents,
    source: &'a VideoTrack,
    container: &ContainerInfo,
    into_webm: bool,
) -> Cow<'a, VideoTrack> {
    let mut encoded_from = described_source(intents, source, container, into_webm);
    let baked = (intents.video_encode()).is_some_and(|encode| bakes_fel(encode, source, container));
    let frames = match baked {
        true => source.common.frames,
        false => frames_ffmpeg_reads(&source.common, container),
    };
    if encoded_from.common.frames != frames {
        encoded_from.to_mut().common.frames = frames;
    }

    let read = reader_start_and_length_secs(&source.common, container);
    if baked && let Some((start, length)) = read {
        let common = &mut encoded_from.to_mut().common;
        (common.start_secs, common.duration_secs) = (Some(start), Some(length));
    }

    encoded_from
}

/// `source` as the bake or the static values of the encode in `intents`
/// describe it, as `source_of_encode` takes it
fn described_source<'a>(
    intents: &Intents,
    source: &'a VideoTrack,
    container: &ContainerInfo,
    into_webm: bool,
) -> Cow<'a, VideoTrack> {
    if let Some(encode) = intents.video_encode()
        && bakes_fel(encode, source, container)
    {
        let mut baked = source.clone();
        describe_as_baked(&mut baked, intents.video().and_then(written_level6));
        return Cow::Owned(baked);
    }

    match level6_static_values(intents, source, container, into_webm) {
        // the track header keeps the source's values. The mux and the copy
        // keep the source's track entry, and mkvmerge's route passes the
        // header on
        Some(hdr10) => {
            let mut encoded_from = source.clone();
            describe_static_values(&mut encoded_from, hdr10);
            Cow::Owned(encoded_from)
        }
        None => Cow::Borrowed(source),
    }
}

/// The static HDR10 metadata the encode in `intents` writes for `source`
/// in place of the track's own. The encode takes a mastering display from
/// the L6 of the track's own RPUs when the track gives no display that
/// ffmpeg hands an encoder whole. The encode must carry those RPUs. The L6
/// is the one the spec writes into them, else the first RPU's. Its
/// luminances make the display, with the track's primaries, since L6 has
/// none. The track's MaxCLL and MaxFALL stay, and L6 gives those it lacks.
/// x265 and SVT-AV1 take the values as an option. The pass after a GPU's
/// encode writes them into its stream (`gpu_stream_patch`). `container` is
/// the file `source` is in. `into_webm` says whether the output is a WebM
/// file that keeps the track. `None` for a bake, which writes the composed
/// picture's. `None` too without the primaries or L6's luminances
pub(crate) fn level6_static_values(
    intents: &Intents,
    source: &VideoTrack,
    container: &ContainerInfo,
    into_webm: bool,
) -> Option<Hdr10Info> {
    let set = intents.video()?;
    let encode = set.encode?;
    let own_rpus = (set.dolby_vision.as_ref()).is_none_or(|dv| dv.source == RpuSource::Track);
    let carried = own_rpus && carries_rpu(source, Some(set), container, into_webm);
    if !carried || bakes_fel(encode, source, container) {
        return None;
    }

    let own = source.static_values();
    if own.and_then(whole_mastering_display).is_some() {
        return None;
    }

    let own = own.unwrap_or_default();
    let level6 = written_level6(set).or(source.rpu?.level6)?;
    let from_level6 = level6.static_values(source.mastering_primaries());
    // a light level of 0 is unknown
    let known = |light: Option<u32>| light.filter(|&light| light > 0);
    let values = Hdr10Info {
        max_cll: known(own.max_cll).or(from_level6.max_cll),
        max_fall: known(own.max_fall).or(from_level6.max_fall),
        ..from_level6
    };

    whole_mastering_display(values).map(|_| values)
}

/// Gives `video` the static HDR10 metadata of its bake, in the container's
/// record, in the first frame's static metadata and in its track header.
/// The header gets only the values it already holds. The first frame also
/// gets the chroma siting the source's container declares. The bake gives
/// its raw frames that siting. `written_level6` is the L6 the spec writes
/// into the track's RPUs. The steps after a bake describe the baked track
/// by `video`. Verify checks the output's track against it. Plan no bake
/// from it. Its HDR10 metadata already holds the L6 values, so its FEL no
/// longer reads as brighter
fn describe_as_baked(video: &mut VideoTrack, written_level6: Option<Level6>) {
    let hdr10 = baked_hdr10(video, written_level6);
    describe_static_values(video, hdr10);
    if let Some(header) = &mut video.header {
        // Matroska stores a luminance as a 32-bit float
        let stored = |nits: f64| f64::from(nits as f32);
        replace_if_set(&mut header.max_content_light, hdr10.max_cll.map(u64::from));
        replace_if_set(&mut header.max_frame_light, hdr10.max_fall.map(u64::from));
        replace_if_set(&mut header.min_luminance, hdr10.min_luminance.map(stored));
        replace_if_set(&mut header.max_luminance, hdr10.max_luminance.map(stored));
    }

    let siting = known_siting(video).map(str::to_owned);
    if let (Some(bitstream), Some(siting)) = (&mut video.bitstream, siting) {
        bitstream.chroma_location = Some(siting);
    }
}

/// Gives `video` the static HDR10 metadata `hdr10`, in the container's
/// record and in the first frame's static metadata
fn describe_static_values(video: &mut VideoTrack, hdr10: Hdr10Info) {
    video.hdr10 = Some(hdr10);
    if let Some(bitstream) = &mut video.bitstream {
        bitstream.hdr10 = Some(hdr10);
    }
}

/// Sets `field` to `value` when `field` holds a value
fn replace_if_set<T>(field: &mut Option<T>, value: Option<T>) {
    if field.is_some() {
        *field = value;
    }
}
