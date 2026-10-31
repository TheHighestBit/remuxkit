use std::fs::File;

use remuxkit_ffmpeg::decode::{Codec, Container, Decoder, DecoderConfig, FrameLayout};

use super::frame_planes::TakenFrame;
use super::gpu_kernel::FailingStep;
use super::{
    ChromaSiting, FrameKernel, FrameMeasurement, HELD_FRAMES, MeasureFailure, MeasuredPicture,
    MeasuringLoop, PlaneLayout, measuring_gpu,
};
use crate::backends::ffmpeg::HardwareDecoder;
use crate::testing::{self, hardware_hevc_source, shared_vulkan_decoder};
use crate::tools::DecodeOn;

const NAME: &str = "video #0";

const PICTURE: MeasuredPicture = MeasuredPicture {
    full_range: false,
    siting: ChromaSiting::TopLeft,
};

/// The configuration of `hardware`'s decoder of an HEVC track in Matroska
fn decoder_config(hardware: &HardwareDecoder) -> DecoderConfig {
    DecoderConfig {
        container: Container::Matroska,
        codec: Codec::Hevc,
        hardware: Some(hardware.shim_device()),
        filters: None,
        frames_held: HELD_FRAMES,
    }
}

#[test]
fn frames_in_a_shared_devices_images_measure_as_frames_in_memory() {
    let Some((hardware, gpu)) = shared_vulkan_decoder() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.mkv");
    hardware_hevc_source(&testing::ffmpeg(), &input);
    let config = decoder_config(&hardware);

    let shared = gpu.shared_gpu().expect("the GPU shares its device");
    let (mut decoder, _) = shared
        .open_decoder(&config, File::open(&input).unwrap())
        .unwrap();
    let mut in_images = FrameMeasurement::new(NAME, PICTURE, Some(&gpu));
    while let Some(frame) = decoder.next_frame().unwrap() {
        // a GPU that cannot take the stream proves nothing here
        if decoder.stats().software_fallback {
            return;
        }
        assert_eq!(frame.layout(), FrameLayout::VulkanImage, "{}", gpu.name);
        in_images.add_image_frame(frame).unwrap();
    }
    let in_images = in_images.finish().unwrap();

    let own_gpu = measuring_gpu(Some(&hardware), &DecodeOn::Default).unwrap();
    let (mut decoder, _) = Decoder::open(&config, File::open(&input).unwrap()).unwrap();
    let mut in_memory = FrameMeasurement::new(NAME, PICTURE, Some(&own_gpu));
    while let Some(frame) = decoder.next_frame().unwrap() {
        assert_eq!(frame.layout(), FrameLayout::P010, "{}", gpu.name);
        in_memory.add_held_frame(Box::new(frame)).unwrap();
    }
    let in_memory = in_memory.finish().unwrap();

    assert_eq!(in_images.gpu_fallback, None);
    assert_eq!(in_memory.gpu_fallback, None);
    let frames: usize = in_images
        .scenes
        .iter()
        .map(|scene| scene.level1.frames)
        .sum();
    assert_eq!(frames, 48);
    assert_eq!(in_images.scenes, in_memory.scenes, "{}", gpu.name);
}

#[test]
fn a_gpu_that_fails_holding_frames_from_images_loses_them() {
    let Some((hardware, gpu)) = shared_vulkan_decoder() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.mkv");
    hardware_hevc_source(&testing::ffmpeg(), &input);
    let config = decoder_config(&hardware);
    let shared = gpu.shared_gpu().expect("the GPU shares its device");

    for fault in [FailingStep::Submit, FailingStep::Wait] {
        let (mut decoder, _) = shared
            .open_decoder(&config, File::open(&input).unwrap())
            .unwrap();
        let first = decoder.next_frame().unwrap().unwrap();
        // a GPU that cannot take the stream proves nothing here
        if first.layout() != FrameLayout::VulkanImage {
            return;
        }
        let size = (first.width(), first.height());
        let kernel_gpu = Some(gpu.kernel_gpu());
        let mut measuring =
            MeasuringLoop::new(size, PlaneLayout::P010, NAME, PICTURE, kernel_gpu).unwrap();
        measuring.add_frame(TakenFrame::InImage(first)).unwrap();
        let FrameKernel::Gpu(kernel) = &mut measuring.kernel else {
            panic!("the kernel did not start on {}", gpu.name);
        };
        kernel.fail_next(fault);

        let mut failed = None;
        while let Some(frame) = decoder.next_frame().unwrap() {
            if let Err(failure) = measuring.add_frame(TakenFrame::InImage(frame)) {
                failed = Some(failure);
                break;
            }
        }
        let failed = failed.unwrap_or_else(|| measuring.finish().map(|_| ()).unwrap_err());

        assert!(
            matches!(failed, MeasureFailure::GpuLost(_)),
            "{fault:?}: {failed:?}"
        );
    }
}
