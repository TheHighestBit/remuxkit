use remuxkit_core::tools::{DecodeGpu, Tools};

use crate::theme::{DIM, Theme};

/// Print what a measured or a baked track can decode on, one entry per
/// line
pub(crate) async fn run(tools: &Tools) {
    anstream::print!("{}", render(&tools.decode_gpus().await, &Theme::detect()));
}

/// A `Decode on` heading, then a line for the CPU and one for each GPU.
/// The entry that decodes by default ends in `default`. With no GPU
/// listed, a line for the system's decoder carries that mark
fn render(gpus: &[DecodeGpu], th: &Theme) -> String {
    let default = th.paint(DIM, "  default");
    let mut out = format!("{}  CPU\n", super::remux::label(th, "Decode on"));
    if gpus.is_empty() {
        out.push_str(&format!(
            "  {}{default}\n",
            th.paint(DIM, "the system's decoder")
        ));
        return out;
    }

    for gpu in gpus {
        let marked = if gpu.decodes_by_default {
            default.as_str()
        } else {
            ""
        };
        out.push_str(&format!("  {}{marked}\n", gpu.name));
    }

    // TODO: the `Encode on` entries, under a heading of their own
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_cpu_comes_first_and_the_default_is_marked() {
        let gpu = |name: &str, decodes_by_default| DecodeGpu {
            name: name.to_owned(),
            decodes_by_default,
        };
        let gpus = [gpu("Discrete GPU", true), gpu("Integrated GPU", false)];
        assert_eq!(
            render(&gpus, &Theme::plain()),
            "Decode on:\n  CPU\n  Discrete GPU  default\n  Integrated GPU\n"
        );
        assert_eq!(
            render(&[], &Theme::plain()),
            "Decode on:\n  CPU\n  the system's decoder  default\n"
        );
    }
}
