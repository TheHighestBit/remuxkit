use remuxkit_core::tools::{DecodeGpu, Tools};

use crate::theme::{DIM, Theme};

/// Print the GPUs a measured track can decode on, one per line
pub(crate) async fn run(tools: &Tools) {
    anstream::print!("{}", render(&tools.decode_gpus().await, &Theme::detect()));
}

fn render(gpus: &[DecodeGpu], th: &Theme) -> String {
    if gpus.is_empty() {
        return format!(
            "{}\n",
            th.paint(DIM, "no GPU to pick: the system picks one")
        );
    }

    gpus.iter()
        .map(|gpu| {
            let default = if gpu.decodes_by_default {
                th.paint(DIM, "  default")
            } else {
                String::new()
            };
            format!("{}{default}\n", gpu.name)
        })
        .collect()
}
