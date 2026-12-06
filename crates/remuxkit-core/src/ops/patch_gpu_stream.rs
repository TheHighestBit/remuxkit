use super::Step;
use super::graph::Node;
use crate::dovi::GpuStreamPass;

/// The node of `pass`: it reads the encode, and writes the stream
pub(super) fn patching(pass: GpuStreamPass) -> Node {
    Node {
        reads: vec![pass.encoded.0.clone()],
        writes: vec![pass.output.clone()],
        step: Step::PatchGpuStream(Box::new(pass)),
        rewrites: None,
    }
}
