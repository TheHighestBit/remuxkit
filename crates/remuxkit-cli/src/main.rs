mod commands;
#[cfg(test)]
mod testutil;
mod theme;

use std::path::PathBuf;

use clap::Parser;
use remuxkit_core::tools::Tools;

#[derive(Parser)]
#[command(version, about = "A toolkit for working with video files")]
enum Cli {
    /// Inspect a media file and print its tracks
    Probe {
        /// The media file to inspect
        path: PathBuf,

        #[command(flatten)]
        tools: ToolArgs,

        /// When to color the output
        #[arg(long, value_enum, default_value_t = ColorMode::Auto)]
        color: ColorMode,

        /// Print the probe result as JSON
        #[arg(long)]
        json: bool,
    },

    /// Produce a new MKV from an existing one
    Remux {
        /// The media file to remux
        path: PathBuf,

        /// Where to write the new file
        #[arg(short, long)]
        output: PathBuf,

        #[command(flatten)]
        opts: RemuxOpts,

        #[command(flatten)]
        tools: ToolArgs,

        /// When to color the output
        #[arg(long, value_enum, default_value_t = ColorMode::Auto)]
        color: ColorMode,
    },
}

/// Explicit tool locations, overriding discovery
#[derive(clap::Args)]
struct ToolArgs {
    /// The ffprobe executable to use
    #[arg(long)]
    ffprobe: Option<PathBuf>,

    /// The mkvmerge executable to use
    #[arg(long)]
    mkvmerge: Option<PathBuf>,

    /// The mediainfo executable to use
    #[arg(long)]
    mediainfo: Option<PathBuf>,
}

impl ToolArgs {
    fn resolve(self) -> Tools {
        let mut tools = Tools::discover();
        if let Some(p) = self.ffprobe {
            tools.ffprobe = p;
        }
        if let Some(p) = self.mkvmerge {
            tools.mkvmerge = p;
        }
        if let Some(p) = self.mediainfo {
            tools.mediainfo = p;
        }

        tools
    }
}

/// The remux edits, mapped onto a `RemuxSpec` by the remux command
#[derive(clap::Args)]
struct RemuxOpts {
    /// Track ids to keep, in output order (default: all, source order)
    #[arg(long, value_delimiter = ',', value_name = "IDS")]
    keep: Option<Vec<u64>>,

    /// Make these tracks the default of their class, clearing the flag on
    /// the other kept tracks of the same class
    #[arg(long, value_delimiter = ',', value_name = "IDS")]
    default: Vec<u64>,

    /// Set the forced-display flag on these tracks
    #[arg(long, value_delimiter = ',', value_name = "IDS")]
    forced: Vec<u64>,

    /// Set a track's language (repeatable)
    #[arg(long = "language", value_parser = parse_id_value, value_name = "ID:LANG")]
    languages: Vec<(u64, String)>,

    /// Rename a track; an empty name removes it (repeatable)
    #[arg(long = "name", value_parser = parse_id_value, value_name = "ID:NAME")]
    names: Vec<(u64, String)>,

    /// Set the container title; an empty string removes it
    #[arg(long)]
    title: Option<String>,

    /// Drop all chapters
    #[arg(long)]
    no_chapters: bool,

    /// Drop all attachments
    #[arg(long)]
    no_attachments: bool,

    /// Replace the output file if it already exists
    #[arg(long)]
    overwrite: bool,
}

/// "3:eng" -> (3, "eng"); the value may be empty ("3:")
fn parse_id_value(s: &str) -> Result<(u64, String), String> {
    let (id, value) = s
        .split_once(':')
        .ok_or_else(|| format!("expected ID:VALUE, got `{s}`"))?;

    let id = id.parse().map_err(|_| format!("invalid track id `{id}`"))?;
    Ok((id, value.to_owned()))
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum ColorMode {
    Auto,
    Always,
    Never,
}

fn apply_color(color: ColorMode) {
    match color {
        ColorMode::Auto => {}
        ColorMode::Always => anstream::ColorChoice::Always.write_global(),
        ColorMode::Never => anstream::ColorChoice::Never.write_global(),
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    match Cli::parse() {
        Cli::Probe {
            path,
            tools,
            color,
            json,
        } => {
            apply_color(color);
            let tools = tools.resolve();
            tools.verify().await?;
            commands::probe::run(&tools, &path, json).await?;
        }
        Cli::Remux {
            path,
            output,
            opts,
            tools,
            color,
        } => {
            apply_color(color);
            let tools = tools.resolve();
            tools.verify().await?;
            commands::remux::run(&tools, path, output, &opts).await?;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_definition_is_consistent() {
        use clap::CommandFactory as _;
        Cli::command().debug_assert();
    }

    #[test]
    fn parses_id_values() {
        assert_eq!(parse_id_value("3:eng"), Ok((3, "eng".to_owned())));
        assert_eq!(parse_id_value("0:"), Ok((0, String::new())));
        assert_eq!(
            parse_id_value("2:Director's Commentary: Take 1"),
            Ok((2, "Director's Commentary: Take 1".to_owned())),
            "only the first colon splits"
        );
        assert!(parse_id_value("eng").is_err());
        assert!(parse_id_value("x:eng").is_err());
    }
}
