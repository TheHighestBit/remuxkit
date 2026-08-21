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
    ///
    /// Tracks are addressed by the `#N` ids shown by `probe`. Id lists are
    /// comma-separated (`--keep 0,1,4`); list flags may also be repeated.
    #[command(after_help = REMUX_EXAMPLES)]
    Remux {
        /// The media file to remux
        path: PathBuf,

        /// Where to write the new file
        #[arg(
            short,
            long,
            required_unless_present = "in_place",
            conflicts_with = "in_place"
        )]
        output: Option<PathBuf>,

        /// Boxed to keep the subcommand enum small
        #[command(flatten)]
        opts: Box<RemuxOpts>,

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

    /// The mkvpropedit executable to use
    #[arg(long)]
    mkvpropedit: Option<PathBuf>,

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
        if let Some(p) = self.mkvpropedit {
            tools.mkvpropedit = p;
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
    /// Comma-separated track ids to keep, in output order (default: all
    /// tracks, source order); e.g. `--keep 0,1,4`
    #[arg(long, value_delimiter = ',', value_name = "IDS")]
    keep: Option<Vec<u64>>,

    /// Comma-separated ids to make the default of their class; the flag
    /// is cleared on the other kept tracks of the same class
    #[arg(long, value_delimiter = ',', value_name = "IDS")]
    default: Vec<u64>,

    /// Comma-separated ids to set the forced-display flag on
    #[arg(long, value_delimiter = ',', value_name = "IDS")]
    forced: Vec<u64>,

    /// Comma-separated ids to set the SDH (hearing-impaired) flag on
    #[arg(
        long,
        visible_alias = "hearing-impaired",
        value_delimiter = ',',
        value_name = "IDS"
    )]
    sdh: Vec<u64>,

    /// Comma-separated ids to set the visual-impaired flag on
    #[arg(long, value_delimiter = ',', value_name = "IDS")]
    visual_impaired: Vec<u64>,

    /// Comma-separated ids to set the commentary flag on
    #[arg(long, value_delimiter = ',', value_name = "IDS")]
    commentary: Vec<u64>,

    /// Comma-separated ids to set the original-language flag on
    #[arg(long, value_delimiter = ',', value_name = "IDS")]
    original: Vec<u64>,

    /// Comma-separated ids to set the text-descriptions flag on
    #[arg(long, value_delimiter = ',', value_name = "IDS")]
    text_descriptions: Vec<u64>,

    /// Set a track's language, e.g. `--language 1:en` (repeatable)
    #[arg(long = "language", value_parser = parse_id_value, value_name = "ID:LANG")]
    languages: Vec<(u64, String)>,

    /// Rename a track, e.g. `--name "1:Main Audio"`; an empty name
    /// (`--name 1:`) removes it (repeatable)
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

    /// Apply the edits to the source file itself with mkvpropedit instead
    /// of writing a new file; metadata edits only (no drops or reorders)
    #[arg(long)]
    in_place: bool,

    /// Print the plan without running it
    #[arg(long)]
    dry_run: bool,
}

const REMUX_EXAMPLES: &str = "Examples:
  Keep video, the first audio track, and English subtitles; make that
  audio the default:
      remuxkit-cli remux in.mkv -o out.mkv --keep 0,1,4 --default 1

  Rename and re-tag a track (ids come from `remuxkit-cli probe in.mkv`):
      remuxkit-cli remux in.mkv -o out.mkv --language 1:en --name \"1:Main Audio\"

  Retitle the file and drop its attachments:
      remuxkit-cli remux in.mkv -o out.mkv --title \"The Green Mile (1999)\" --no-attachments

  Fix metadata on the file itself, instantly and without writing a copy:
      remuxkit-cli remux in.mkv --in-place --title \"Better Title\" --default 2";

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
    fn remux_takes_output_or_in_place_but_not_both() {
        let parse = |args: &[&str]| Cli::try_parse_from(["remuxkit-cli"].iter().chain(args));

        assert!(parse(&["remux", "in.mkv", "-o", "out.mkv"]).is_ok());
        assert!(parse(&["remux", "in.mkv", "--in-place"]).is_ok());
        assert!(
            parse(&["remux", "in.mkv"]).is_err(),
            "one of the two is required"
        );
        assert!(
            parse(&["remux", "in.mkv", "--in-place", "-o", "out.mkv"]).is_err(),
            "in place writes no output file"
        );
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
