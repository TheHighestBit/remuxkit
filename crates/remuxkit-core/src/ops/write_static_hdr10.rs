use super::Step;
use super::graph::Node;
use crate::dovi::StaticHdr10Pass;

/// How a job names what writes the static HDR10 values
pub(super) const ENGINE: &str = "remuxkit";

/// The node of `pass`: it reads the encode, and writes the stream and the
/// file of its frames' times
pub(super) fn writing(pass: StaticHdr10Pass) -> Node {
    let reads = vec![pass.encoded.0.clone()];
    let writes = [Some(&pass.output), pass.timestamps.as_ref()];

    Node {
        reads,
        writes: writes.into_iter().flatten().cloned().collect(),
        step: Step::WriteStaticHdr10(Box::new(pass)),
        rewrites: None,
    }
}
