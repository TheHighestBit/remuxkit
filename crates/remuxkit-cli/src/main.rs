mod commands;
#[cfg(test)]
mod testutil;
mod theme;

use std::path::PathBuf;

use clap::Parser;
use remuxkit_core::remux::TrackRef;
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

    /// Produce a new MKV from an existing one, or from bare streams
    ///
    /// Tracks are addressed by the `#N` ids shown by `probe`; an added
    /// file's tracks carry its letter, `A0` being the first `--add`'s
    /// track 0 and `B0` the second's. Attachments have ids of their own,
    /// listed by `probe` after the tracks. Id lists are comma-separated
    /// (`--keep 0,1,A0`); list flags may also be repeated.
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

    /// The mkvextract executable to use
    #[arg(long)]
    mkvextract: Option<PathBuf>,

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
        if let Some(p) = self.mkvextract {
            tools.mkvextract = p;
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
    /// Borrow every track of another file, after the input's (repeatable);
    /// its tracks are `A0`, `A1`… for the first `--add`, `B0`… for the second
    #[arg(long, value_name = "FILE", conflicts_with = "in_place")]
    add: Vec<PathBuf>,

    /// Comma-separated track ids to keep, in output order (default: all
    /// tracks, source order, added files last); e.g. `--keep 0,1,4,A0`
    #[arg(long, value_delimiter = ',', value_name = "IDS")]
    keep: Option<Vec<TrackRef>>,

    /// Comma-separated ids to make the default of their class; the flag
    /// is cleared on the other kept tracks of the same class
    #[arg(long, value_delimiter = ',', value_name = "IDS")]
    default: Vec<TrackRef>,

    /// Comma-separated ids to set the forced-display flag on
    #[arg(long, value_delimiter = ',', value_name = "IDS")]
    forced: Vec<TrackRef>,

    /// Comma-separated ids to set the SDH (hearing-impaired) flag on
    #[arg(
        long,
        visible_alias = "hearing-impaired",
        value_delimiter = ',',
        value_name = "IDS"
    )]
    sdh: Vec<TrackRef>,

    /// Comma-separated ids to set the visual-impaired flag on
    #[arg(long, value_delimiter = ',', value_name = "IDS")]
    visual_impaired: Vec<TrackRef>,

    /// Comma-separated ids to set the commentary flag on
    #[arg(long, value_delimiter = ',', value_name = "IDS")]
    commentary: Vec<TrackRef>,

    /// Comma-separated ids to set the original-language flag on
    #[arg(long, value_delimiter = ',', value_name = "IDS")]
    original: Vec<TrackRef>,

    /// Comma-separated ids to set the text-descriptions flag on
    #[arg(long, value_delimiter = ',', value_name = "IDS")]
    text_descriptions: Vec<TrackRef>,

    /// Set a track's language, e.g. `--language 1:en`, or `A0:en` for an
    /// added file's track (repeatable)
    #[arg(long = "language", value_parser = parse_ref_value, value_name = "ID:LANG")]
    languages: Vec<(TrackRef, String)>,

    /// Rename a track, e.g. `--name "1:Main Audio"` or `--name A0:English`;
    /// an empty name (`--name 1:`) removes it (repeatable)
    #[arg(long = "name", value_parser = parse_ref_value, value_name = "ID:NAME")]
    names: Vec<(TrackRef, String)>,

    /// Set the container title; an empty string removes it
    #[arg(long)]
    title: Option<String>,

    /// Drop all chapters
    #[arg(long)]
    no_chapters: bool,

    /// Drop all attachments
    #[arg(long)]
    no_attachments: bool,

    /// Comma-separated attachment ids to drop, as `probe` lists them
    /// after the tracks; e.g. `--drop-attachment 1`
    #[arg(long = "drop-attachment", value_delimiter = ',', value_name = "IDS")]
    drop_attachments: Vec<u64>,

    /// Attach a file under its own name, fonts mostly (repeatable)
    #[arg(long, value_name = "FILE")]
    attach: Vec<PathBuf>,

    /// Attach a JPEG or PNG as cover art, stored as `cover.*` or
    /// `cover_land.*` by its orientation so players show it (repeatable)
    #[arg(long, value_name = "FILE")]
    cover: Vec<PathBuf>,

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

  Add a subtitle file, tagged English and made the default of its class:
      remuxkit-cli remux in.mkv -o out.mkv --add subs.srt --language A0:en --default A0

  Build a container from bare streams:
      remuxkit-cli remux video.hevc -o out.mkv --add audio.ac3 --add subs.srt

  Fix metadata on the file itself, instantly and without writing a copy:
      remuxkit-cli remux in.mkv --in-place --title \"Better Title\" --default 2

  Swap the cover art the same way (attachment ids come from `probe` too):
      remuxkit-cli remux in.mkv --in-place --drop-attachment 1 --cover art.png";

/// "3:eng" -> (3, "eng"), "A0:en" -> (A0, "en"); the value may be empty
/// ("3:") and may itself contain colons
fn parse_ref_value(s: &str) -> Result<(TrackRef, String), String> {
    let (id, value) = s
        .split_once(':')
        .ok_or_else(|| format!("expected ID:VALUE, got `{s}`"))?;

    let id = id.parse::<TrackRef>().map_err(|e| e.to_string())?;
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

        let added = ["remux", "in.mkv", "--add", "a.srt", "--keep", "0,A0"];
        assert!(parse(&[&added[..], &["-o", "out.mkv"]].concat()).is_ok());
        assert!(
            parse(&[&added[..], &["--in-place"]].concat()).is_err(),
            "an added file needs a remux"
        );
    }

    #[test]
    fn attachment_flags_parse_and_apply_in_place() {
        let parse = |args: &[&str]| Cli::try_parse_from(["remuxkit-cli"].iter().chain(args));

        let Ok(Cli::Remux { opts, .. }) = parse(&[
            "remux",
            "in.mkv",
            "-o",
            "out.mkv",
            "--drop-attachment",
            "1,2",
            "--attach",
            "a.ttf",
            "--attach",
            "b.ttf",
            "--cover",
            "c.png",
        ]) else {
            panic!("the attachment flags parse");
        };
        assert_eq!(opts.drop_attachments, [1, 2]);
        assert_eq!(opts.attach, [PathBuf::from("a.ttf"), "b.ttf".into()]);
        assert_eq!(opts.cover, [PathBuf::from("c.png")]);

        assert!(
            parse(&[
                "remux",
                "in.mkv",
                "--in-place",
                "--drop-attachment",
                "1",
                "--cover",
                "c.png"
            ])
            .is_ok(),
            "attachment edits apply in place"
        );
    }

    #[test]
    fn parses_ref_values() {
        let input = |id| TrackRef::input(id);
        assert_eq!(parse_ref_value("3:eng"), Ok((input(3), "eng".to_owned())));
        assert_eq!(parse_ref_value("0:"), Ok((input(0), String::new())));
        assert_eq!(
            parse_ref_value("A0:en"),
            Ok((TrackRef { source: 1, id: 0 }, "en".to_owned()))
        );
        assert_eq!(
            parse_ref_value("2:Director's Commentary: Take 1"),
            Ok((input(2), "Director's Commentary: Take 1".to_owned())),
            "only the first colon splits"
        );
        assert!(parse_ref_value("eng").is_err());
        assert!(parse_ref_value("x:eng").is_err());
    }
}
