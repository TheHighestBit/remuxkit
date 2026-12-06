use std::path::{Path, PathBuf};

use dolby_vision::rpu::dovi_rpu::DoviRpu;
use dolby_vision::rpu::rpu_data_nlq::RpuDataNlq;
use hevc_parser::hevc::{NAL_PPS, NAL_SPS, NAL_UNSPEC63, NAL_VPS};
use muxkit::SourceTrack;

use super::mapping::tests::{fraction, identity, mapping, polynomial};
use super::*;
use crate::dovi::{EL_WRAPPER, Source, is_irap, nal_type};
use crate::spec::VideoCodec;
use crate::testing::{
    self, Mp4File, Mp4Sample, Mp4Track, Nal, NalBuf, Unit, dolby_vision_box, hevc_frame, hvcc,
    lossless_hevc_with_options, matroska_hevc_timed, mp4_box, rpu_nal, visual_entry,
};

/// The BL's width and height
pub(super) const BL_SIZE: (usize, usize) = (128, 64);

/// How many frames the source holds
pub(crate) const FRAMES: usize = 12;

/// x265's options for both layers. Their B-frames follow a fixed pattern,
/// so both layers hold their frames in one order
const X265_OPTIONS: &str = "bframes=2:b-adapt=0:keyint=6:min-keyint=6:scenecut=0:open-gop=0:\
                            repeat-headers=1";

/// The nanoseconds of a millisecond. `matroska_hevc_timed` writes times
/// in milliseconds
pub(super) const NANOS_PER_MILLI: u64 = 1_000_000;

/// How long the last sample of an MP4 copy of a `DualLayerSource` lasts, in
/// milliseconds: a frame at 24 a second, rounded down
const LAST_SAMPLE_MILLIS: u64 = 41;

/// Where an MP4 copy of a `DualLayerSource` keeps the EL's VPS, SPS and PPS
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ElParameterSets {
    /// In each IRAP's EL, as the Matroska source has them
    InSamples,
    /// In the sample entry's `hvcE`, out of the samples
    InHvce,
    /// Nowhere: out of the samples, and no `hvcE`
    Missing,
}

/// A profile 7 Matroska source of `FRAMES` frames, and what it was made of
pub(crate) struct DualLayerSource {
    pub(crate) path: PathBuf,
    /// The BL's width and height. The EL's are half of them
    bl_size: (usize, usize),
    /// The BL's frames in display order, yuv420p10le
    bl_frames: Vec<Vec<u8>>,
    /// The EL's frames in display order, yuv420p10le
    el_frames: Vec<Vec<u8>>,
    /// The frames' times in display order, in nanoseconds
    pub(super) times: Vec<u64>,
}

impl DualLayerSource {
    /// Writes the source into `dir`, with a BL of `BL_SIZE`
    pub(crate) fn write(ffmpeg: &ToolProgram, dir: &Path) -> DualLayerSource {
        DualLayerSource::write_sized(ffmpeg, dir, BL_SIZE)
    }

    /// Writes the source into `dir`, with a BL of `bl_size`. Each layer is
    /// a lossless x265 encode whose GOP shows its frames out of decode
    /// order. Each block holds the BL's units, then the RPU of the frame's
    /// place in display order, then the EL's units
    pub(crate) fn write_sized(
        ffmpeg: &ToolProgram,
        dir: &Path,
        bl_size: (usize, usize),
    ) -> DualLayerSource {
        let el_size = (bl_size.0 / 2, bl_size.1 / 2);
        let bl_frames: Vec<Vec<u8>> = (0..FRAMES)
            .map(|index| {
                patterned_frame(bl_size, |plane, x, y| {
                    64 + ((x * 7 + y * 13 + index * 31 + plane * 100) % 860) as u16
                })
            })
            .collect();
        let el_frames: Vec<Vec<u8>> = (0..FRAMES)
            .map(|index| {
                patterned_frame(el_size, |plane, x, y| {
                    508 + ((x + 2 * y + index + plane) % 9) as u16
                })
            })
            .collect();
        let (bl_path, el_path) = (dir.join("bl.mkv"), dir.join("el.mkv"));
        let encode = |frames: &[Vec<u8>], size, to: &Path| {
            lossless_hevc_with_options(ffmpeg, frames, size, "matroska", X265_OPTIONS, to);
        };
        encode(&bl_frames, bl_size, &bl_path);
        encode(&el_frames, el_size, &el_path);

        let (bl_blocks, el_blocks) = (blocks(&bl_path), blocks(&el_path));
        let decode_order: Vec<u64> = bl_blocks.iter().map(|(time, _)| *time).collect();
        let mut times = decode_order.clone();
        times.sort_unstable();
        assert_ne!(decode_order, times, "the GOP reorders no frame");
        let shown_at = |time: u64| times.binary_search(&time).unwrap();
        let units: Vec<(u64, Vec<NalBuf>)> = (bl_blocks.into_iter().zip(el_blocks))
            .map(|((time, bl), (el_time, el))| {
                assert_eq!(time, el_time, "the layers' GOPs differ");
                let rpu = rpu_shown_at(shown_at(time));
                let rpu = rpu.write_hevc_unspec62_nalu().unwrap();
                let el = el.into_iter().map(|nal| [&EL_WRAPPER[..], &nal].concat());
                (time, bl.into_iter().chain([rpu]).chain(el).collect())
            })
            .collect();
        let path = dir.join("dual.mkv");
        write_blocks(&units, &path);

        DualLayerSource {
            path,
            bl_size,
            bl_frames,
            el_frames,
            times: times.iter().map(|time| time * NANOS_PER_MILLI).collect(),
        }
    }

    /// Writes the source again to `path` without the EL's units in its
    /// last block. The EL then holds a frame fewer than the BL
    pub(super) fn write_without_last_el(&self, path: &Path) {
        let mut units = blocks(&self.path);
        let (_, last) = units.last_mut().expect("the source holds frames");
        last.retain(|nal| !nal.starts_with(&EL_WRAPPER));
        write_blocks(&units, path);
    }

    /// The track as a decode reads it
    pub(super) fn track(&self) -> DecodedTrack<'_> {
        DecodedTrack {
            input: &self.path,
            format: StreamFormat::Matroska,
            codec: VideoCodec::Hevc,
            track: None,
            name: "video #0",
            uncropped: true,
            size: None,
        }
    }

    /// Each block of the source: its time in milliseconds and its units
    pub(crate) fn blocks(&self) -> Vec<(u64, Vec<NalBuf>)> {
        blocks(&self.path)
    }

    /// Writes the source again as the MP4 file `name` in `dir`, and returns
    /// its path. Each block is a sample of its units, timed in a timescale
    /// of 1000 as the block is. The earliest time is the first sample's
    /// decode time, and each later sample decodes at the next time in
    /// order. The sample entry holds the source's `hvcC` and a `dvcC` of
    /// profile 7. The EL's VPS, SPS and PPS go where `el_sets` says. An
    /// `hvcE` holds those of the first block
    pub(crate) fn write_mp4(&self, dir: &Path, name: &str, el_sets: ElParameterSets) -> PathBuf {
        let file = muxkit::MatroskaFile::open(std::fs::File::open(&self.path).unwrap()).unwrap();
        let entry = SourceTrack::from_entry(file.tracks()[0].data()).unwrap();
        let blocks = self.blocks();
        let mut decode_times: Vec<u64> = blocks.iter().map(|(time, _)| *time).collect();
        decode_times.sort_unstable();
        let in_samples = el_sets == ElParameterSets::InSamples;
        let samples: Vec<Mp4Sample> = (blocks.iter().enumerate())
            .map(|(n, (time, nals))| {
                let kept: Vec<Nal> = (nals.iter())
                    .filter(|nal| in_samples || !wraps_el_parameter_set(nal))
                    .map(Vec::as_slice)
                    .collect();
                let decoded_at = decode_times[n];
                let next = decode_times.get(n + 1).copied();
                let next = next.unwrap_or(decoded_at + LAST_SAMPLE_MILLIS);
                Mp4Sample {
                    composition_offset: (*time as i64 - decoded_at as i64) as i32,
                    sync: is_irap(&kept),
                    ..Mp4Sample::new(&hevc_frame(&kept), (next - decoded_at) as u32)
                }
            })
            .collect();

        let mut boxes = vec![
            mp4_box(b"hvcC", entry.codec_private.as_deref().unwrap()),
            dolby_vision_box(b"dvcC", 7, 6, true, 6),
        ];
        if el_sets == ElParameterSets::InHvce {
            let first_sets: Vec<Nal> = (blocks[0].1.iter())
                .filter(|nal| wraps_el_parameter_set(nal))
                .map(|nal| &nal[EL_WRAPPER.len()..])
                .collect();
            boxes.push(mp4_box(b"hvcE", &hvcc(&first_sets)));
        }
        let (width, height) = self.bl_size;
        let sample_entry = visual_entry(b"hev1", width as u16, height as u16, &boxes);
        let mut track = Mp4Track::new(1, b"vide", sample_entry, 1000, samples);
        track.ctts_version = 1;
        let path = dir.join(name);
        std::fs::write(&path, Mp4File::new(vec![track]).bytes()).unwrap();

        path
    }

    /// The source's frames composed one by one, in display order
    pub(super) fn composed_frames(&self) -> Vec<Vec<u8>> {
        let composer = Composer::new(self.bl_size.0, self.bl_size.1).unwrap();
        let layers = self.bl_frames.iter().zip(&self.el_frames);

        (layers.enumerate())
            .map(|(index, (bl, el))| {
                let rpu = rpu_shown_at(index);
                let rpu_mapping = rpu.rpu_data_mapping.as_ref().unwrap();
                let el: Vec<u16> = little_endian_samples(el).collect();
                let mut composed = vec![0; composer.frame_len()];
                composer
                    .compose(&rpu.header, rpu_mapping, bl, Some(&el), &mut composed)
                    .unwrap();
                composed
            })
            .collect()
    }
}

/// A yuv420p10le frame of `width` by `height`. Each sample is `sample` of
/// its plane, column and row
fn patterned_frame(
    (width, height): (usize, usize),
    sample: impl Fn(usize, usize, usize) -> u16,
) -> Vec<u8> {
    let plane = |index: usize, width: usize, height: usize| {
        (0..height).flat_map(move |y| (0..width).map(move |x| (index, x, y)))
    };
    let (chroma_width, chroma_height) = (width / 2, height / 2);
    let samples = plane(0, width, height)
        .chain(plane(1, chroma_width, chroma_height))
        .chain(plane(2, chroma_width, chroma_height));

    samples
        .flat_map(|(index, x, y)| sample(index, x, y).to_le_bytes())
        .collect()
}

/// Whether `nal` wraps a VPS, an SPS or a PPS of the enhancement layer
pub(crate) fn wraps_el_parameter_set(nal: Nal) -> bool {
    match nal {
        [_, _, wrapped @ ..] => {
            nal_type(nal) == Some(NAL_UNSPEC63)
                && matches!(nal_type(wrapped), Some(NAL_VPS | NAL_SPS | NAL_PPS))
        }
        _ => false,
    }
}

/// Writes a Matroska file of `blocks` to `path`. Each block is its time in
/// milliseconds and its units. The first block's parameter sets go into
/// the track's codec private data
fn write_blocks(blocks: &[(u64, Vec<NalBuf>)], path: &Path) {
    let parameter_sets: Vec<Nal> = (blocks[0].1.iter())
        .filter(|nal| matches!(nal[0] >> 1, NAL_VPS | NAL_SPS | NAL_PPS))
        .map(Vec::as_slice)
        .collect();
    let block_nals: Vec<Vec<Nal>> = (blocks.iter())
        .map(|(_, nals)| nals.iter().map(Vec::as_slice).collect())
        .collect();
    let timed: Vec<(i16, Unit)> = (blocks.iter().zip(&block_nals))
        .map(|((time, _), nals)| (*time as i16, nals.as_slice()))
        .collect();
    std::fs::write(path, matroska_hevc_timed(&parameter_sets, &timed)).unwrap();
}

/// Each block of the Matroska file `path`: its time and its units
fn blocks(path: &Path) -> Vec<(u64, Vec<NalBuf>)> {
    let mut source = Source::open(path, None).unwrap();
    let mut blocks = Vec::new();
    while let Some(block) = source.next().unwrap() {
        let nals = block.nals.iter().map(|nal| nal.to_vec()).collect();
        blocks.push((block.timestamp, nals));
    }

    blocks
}

/// The RPU of the frame shown at `index`. Its luma mapping adds `index` to
/// each composed luma sample. Its residual has a dead zone around 512
fn rpu_shown_at(index: usize) -> DoviRpu {
    let mut rpu = DoviRpu::parse_unspec62_nalu(&rpu_nal("transformers")).unwrap();
    rpu.header.disable_residual_flag = false;
    rpu.header.el_spatial_resampling_filter_flag = true;
    rpu.header.use_prev_vdr_rpu_flag = false;
    rpu.header.coefficient_log2_denom = 23;
    // 16 times `index` in 16 bits, which composes as `index` in 12
    let offset = (0, fraction(12) * index as u64);
    let luma = polynomial(&[0, 1023], &[&[offset, (1, 0)]]);
    let template = rpu.rpu_data_mapping.take().unwrap();
    rpu.rpu_data_mapping = Some(RpuDataMapping {
        curves: mapping([luma, identity(), identity()]).curves,
        nlq: Some(RpuDataNlq {
            nlq_offset: [512; 3],
            linear_deadzone_slope: [fraction(10); 3],
            vdr_in_max_int: [1; 3],
            ..RpuDataNlq::default()
        }),
        ..template
    });
    rpu.modified = true;

    rpu
}

#[test]
fn a_dual_layer_track_composes_in_display_order() {
    let ffmpeg = testing::ffmpeg();
    let dir = tempfile::tempdir().unwrap();
    let source = DualLayerSource::write(&ffmpeg, dir.path());

    let mut composed = Vec::new();
    let mut keep = |time, frame: &[u8]| {
        composed.push((time, frame.to_vec()));
        Ok(())
    };
    let not_cancelled = AtomicBool::new(false);
    let track = source.track();
    let counted = compose_track(
        &ffmpeg,
        &track,
        0,
        BL_SIZE,
        None,
        &not_cancelled,
        &|_| {},
        &mut keep,
    )
    .unwrap();
    let expected_count = ComposedTrack {
        frames: FRAMES as u64,
        leading: 0,
        concealed: Vec::new(),
        software_fallback: false,
        read_warnings: Vec::new(),
    };
    assert_eq!(counted, expected_count);

    let expected = source.times.iter().zip(source.composed_frames());
    for (index, ((time, frame), (expected_time, expected))) in
        composed.iter().zip(expected).enumerate()
    {
        assert_eq!(time, expected_time, "the time of frame {index}");
        assert!(frame == &expected, "frame {index}");
    }
}

/// A source that ends inside its last block composes the frames ahead of
/// that block, and warns of the end of the file. matroska-demuxer failed
/// the bake [measured]
#[test]
fn a_dual_layer_track_cut_inside_its_last_block_composes_the_frames_ahead_of_it() {
    let ffmpeg = testing::ffmpeg();
    let dir = tempfile::tempdir().unwrap();
    let source = DualLayerSource::write(&ffmpeg, dir.path());
    let whole = std::fs::read(&source.path).unwrap();
    std::fs::write(&source.path, &whole[..whole.len() - 2]).unwrap();

    let not_cancelled = AtomicBool::new(false);
    let counted = compose_track(
        &ffmpeg,
        &source.track(),
        0,
        BL_SIZE,
        None,
        &not_cancelled,
        &|_| {},
        &mut |_, _| Ok(()),
    )
    .unwrap();
    assert_eq!(counted.frames, FRAMES as u64 - 1);
    assert_eq!(
        counted.read_warnings.len(),
        1,
        "{:?}",
        counted.read_warnings
    );
}

/// The track of `mp4`, an MP4 copy of a `DualLayerSource`, as a decode
/// reads it
fn mp4_track(mp4: &Path) -> DecodedTrack<'_> {
    DecodedTrack {
        input: mp4,
        format: StreamFormat::Mp4,
        codec: VideoCodec::Hevc,
        track: None,
        name: "video #0",
        uncropped: true,
        size: None,
    }
}

/// Each frame `compose_track` composes of `track`, a `DualLayerSource` of
/// `BL_SIZE`, with its time
fn composed_frames_of(
    ffmpeg: &ToolProgram,
    track: &DecodedTrack,
) -> Result<Vec<(u64, Vec<u8>)>, DecodeFailure> {
    let mut composed = Vec::new();
    let mut keep = |time, frame: &[u8]| {
        composed.push((time, frame.to_vec()));
        Ok(())
    };
    let not_cancelled = AtomicBool::new(false);
    compose_track(
        ffmpeg,
        track,
        0,
        BL_SIZE,
        None,
        &not_cancelled,
        &|_| {},
        &mut keep,
    )?;

    Ok(composed)
}

/// The EL's frames of `track` as ffmpeg decodes the units the EL reader
/// unwraps, in display order
fn decoded_el_frames(ffmpeg: &ToolProgram, track: &DecodedTrack) -> Vec<Vec<u8>> {
    let (sender, units) = mpsc::sync_channel(FRAMES);
    read_el_and_rpus(track, 0, &sender, &RpusByTime::default()).unwrap();
    drop(sender);

    let mut frames = Vec::new();
    let mut keep = |_: (usize, usize), frame: &[u8]| {
        frames.push(frame.to_vec());
        Ok(())
    };
    let not_cancelled = AtomicBool::new(false);
    raw_frames::decode_sent_stream(ffmpeg, "the EL", units, None, &not_cancelled, &mut keep)
        .unwrap();

    frames
}

/// The EL of an MP4 copy whose samples lack the EL's parameter sets takes
/// them from its `hvcE`. It decodes as the copy that keeps them in its
/// samples, into the EL's own frames
#[test]
fn the_el_of_an_mp4_takes_the_parameter_sets_its_hvce_holds() {
    let ffmpeg = testing::ffmpeg();
    let dir = tempfile::tempdir().unwrap();
    let source = DualLayerSource::write(&ffmpeg, dir.path());
    let in_samples = source.write_mp4(dir.path(), "in-samples.mp4", ElParameterSets::InSamples);
    let in_hvce = source.write_mp4(dir.path(), "in-hvce.mp4", ElParameterSets::InHvce);

    let from_samples = decoded_el_frames(&ffmpeg, &mp4_track(&in_samples));
    assert!(
        from_samples == source.el_frames,
        "the EL decodes into its own frames"
    );
    let from_hvce = decoded_el_frames(&ffmpeg, &mp4_track(&in_hvce));
    assert!(from_hvce == from_samples, "the hvcE's sets decode the EL");
}

/// An MP4 copy of the layers, the EL's parameter sets in its samples or in
/// its `hvcE`, composes into the Matroska source's frames at the source's
/// times. Without the sets, the EL does not decode and nothing is composed
#[test]
fn an_mp4_copy_of_the_layers_composes_as_the_matroska_source() {
    let ffmpeg = testing::ffmpeg();
    let dir = tempfile::tempdir().unwrap();
    let source = DualLayerSource::write(&ffmpeg, dir.path());
    let from_matroska = composed_frames_of(&ffmpeg, &source.track()).unwrap();
    assert_eq!(from_matroska.len(), FRAMES);

    for (name, el_sets) in [
        ("in-samples.mp4", ElParameterSets::InSamples),
        ("in-hvce.mp4", ElParameterSets::InHvce),
    ] {
        let mp4 = source.write_mp4(dir.path(), name, el_sets);
        let from_mp4 = composed_frames_of(&ffmpeg, &mp4_track(&mp4)).unwrap();
        let times = |frames: &[(u64, Vec<u8>)]| -> Vec<u64> {
            frames.iter().map(|(time, _)| *time).collect()
        };
        assert_eq!(times(&from_mp4), times(&from_matroska), "{el_sets:?}");
        assert!(from_mp4 == from_matroska, "{el_sets:?}");
    }

    let mp4 = source.write_mp4(dir.path(), "missing.mp4", ElParameterSets::Missing);
    assert!(composed_frames_of(&ffmpeg, &mp4_track(&mp4)).is_err());
}
