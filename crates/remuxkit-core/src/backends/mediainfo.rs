use std::path::Path;

use super::{TOOL_TIMEOUT, absolute_input, command, output_within};
use crate::tools::Tools;

/// `mediainfo --Output=JSON`, best-effort per file: `None` when MediaInfo
/// cannot read this particular input
pub(crate) async fn json(tools: &Tools, input: &Path) -> Option<Vec<u8>> {
    let mut cmd = command(&tools.mediainfo);
    cmd.arg("--Output=JSON").arg(absolute_input(input));
    let output = output_within(TOOL_TIMEOUT, &mut cmd).await.ok()?.ok()?;

    output.status.success().then_some(output.stdout)
}
