use std::io::Read;

use remuxkit_ffmpeg::decode::{DecodeError, DecodedFrame, Decoder, DecoderConfig, Opened};

use super::gpu_kernel::{GpuFailure, KernelDevice};
use crate::spec::VideoCodec;

/// macOS shares no device between a decoder and the GPU kernel.
/// VideoToolbox's frames reach Metal through memory
pub(crate) enum SharedGpu {}

impl SharedGpu {
    pub(crate) fn open(
        _adapter: &wgpu::Adapter,
        _codec: VideoCodec,
    ) -> Result<SharedGpu, GpuFailure> {
        Err(GpuFailure(
            "macOS shares no device with a decoder".to_owned(),
        ))
    }

    pub(crate) fn open_decoder(
        &self,
        _config: &DecoderConfig,
        _input: impl Read + Send + 'static,
    ) -> Result<(Decoder, Opened), DecodeError> {
        match *self {}
    }

    pub(super) fn kernel_device(&self) -> Result<KernelDevice, GpuFailure> {
        match *self {}
    }

    pub(super) fn plane_copier(
        &self,
        _planes: [&wgpu::Texture; 2],
    ) -> Result<PlaneCopier, GpuFailure> {
        match *self {}
    }
}

/// No copier exists without a shared device
pub(crate) enum PlaneCopier {}

impl PlaneCopier {
    pub(crate) fn copy(&mut self, _frame: &mut DecodedFrame) -> Result<(), GpuFailure> {
        match *self {}
    }

    pub(crate) fn ready_planes(&self, _encoder: &mut wgpu::CommandEncoder) {
        match *self {}
    }

    pub(crate) fn timed_out(&self) -> bool {
        match *self {}
    }
}

/// The GPU kernel drops a copier, or leaks it, on purpose. Clippy flags
/// both on a type without `Drop`
impl Drop for PlaneCopier {
    fn drop(&mut self) {
        match *self {}
    }
}
