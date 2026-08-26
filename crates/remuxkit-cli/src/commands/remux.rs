use std::path::PathBuf;
use std::slice::from_ref;

use anyhow::Context as _;
use remuxkit_core::job::{JobEvent, JobOutcome};
use remuxkit_core::probe::display::format_size;
use remuxkit_core::probe::{self, MediaInfo};
use remuxkit_core::remux::{
    Destination, Edit, Plan, RemuxSpec, TrackFlag, TrackRef, TrackSelection, Verification, plan,
};
use remuxkit_core::tools::Tools;

use crate::RemuxOpts;
use crate::theme::{DIM, Theme, WARN};

/// Probe, build the spec from the flags, and run the remux with a
/// `\r`-updating status line; Ctrl+C cancels
pub(crate) async fn run(
    tools: &Tools,
    path: PathBuf,
    output: Option<PathBuf>,
    opts: &RemuxOpts,
) -> anyhow::Result<()> {
    draw_status("Probing input…");
    let info = probe::probe_with(tools, &path)
        .await
        .with_context(|| format!("failed to probe {}", path.display()))?;

    let spec = build_spec(&info, path, output, opts)?;
    if opts.dry_run {
        clear_status();
        anstream::print!(
            "{}",
            render_plan(&plan(&spec, from_ref(&info)), &Theme::detect())
        );
        return Ok(());
    }
    execute(tools, &spec, &Theme::detect()).await
}

fn render_plan(plan: &Plan, th: &Theme) -> String {
    let mut out = String::new();

    if plan.changes.is_empty() {
        out.push_str("No changes: the output would match the source.\n");
    } else {
        out.push_str("Changes:\n");
        for c in &plan.changes {
            out.push_str(&format!("  {c}\n"));
        }
    }

    out.push_str("\nSteps:\n");
    for (i, step) in plan.steps.iter().enumerate() {
        let engine = th.paint(DIM, format!("({})", step.engine));
        out.push_str(&format!("  {}. {} {engine}\n", i + 1, step.title));
    }

    if let Some(input) = plan.estimate.input_bytes {
        let output = match plan.estimate.output_bytes {
            Some(b) => format_size(b),
            None => "?".to_owned(),
        };
        out.push_str(&format!("\nEstimate: {} → {output}", format_size(input)));
        if let Some(saves) = plan.estimate.saves().filter(|s| *s > 0) {
            out.push_str(&format!(" (saves {})", format_size(saves)));
        }
        out.push('\n');
    }

    if !plan.errors.is_empty() {
        out.push_str("\nCannot run:\n");
        for e in &plan.errors {
            out.push_str(&format!("{}\n", th.paint(WARN, format!("  ! {e}"))));
        }
    }

    out
}

/// Map the CLI flags onto a spec, starting from the identity remux
fn build_spec(
    info: &MediaInfo,
    input: PathBuf,
    output: Option<PathBuf>,
    opts: &RemuxOpts,
) -> anyhow::Result<RemuxSpec> {
    let destination = if opts.in_place {
        Destination::InPlace
    } else {
        Destination::NewFile {
            path: output.context("an output path is required unless --in-place")?,
            overwrite: opts.overwrite,
        }
    };
    let mut spec = RemuxSpec::keeping_all_to(info, input, destination);

    if let Some(keep) = &opts.keep {
        spec.select_tracks(
            &keep
                .iter()
                .copied()
                .map(TrackRef::input)
                .collect::<Vec<_>>(),
        )
        .map_err(|e| anyhow::anyhow!("--keep: {e}"))?;
    }

    for id in &opts.default {
        spec.make_default(TrackRef::input(*id))
            .map_err(|e| anyhow::anyhow!("--default: {e}"))?;
    }

    for (ids, flag, option) in [
        (&opts.forced, TrackFlag::Forced, "--forced"),
        (&opts.sdh, TrackFlag::HearingImpaired, "--sdh"),
        (
            &opts.visual_impaired,
            TrackFlag::VisualImpaired,
            "--visual-impaired",
        ),
        (&opts.commentary, TrackFlag::Commentary, "--commentary"),
        (&opts.original, TrackFlag::Original, "--original"),
        (
            &opts.text_descriptions,
            TrackFlag::TextDescriptions,
            "--text-descriptions",
        ),
    ] {
        for id in ids {
            *kept(&mut spec, *id, option)?.flag_mut(flag) = Some(true);
        }
    }

    for (id, language) in &opts.languages {
        anyhow::ensure!(
            !language.is_empty(),
            "--language: empty language for track {id}"
        );

        kept(&mut spec, *id, "--language")?.language = Some(language.clone());
    }

    for (id, name) in &opts.names {
        kept(&mut spec, *id, "--name")?.name = if name.is_empty() {
            Edit::Clear
        } else {
            Edit::Set(name.clone())
        };
    }

    spec.title = match &opts.title {
        None => Edit::Keep,
        Some(t) if t.is_empty() => Edit::Clear,
        Some(t) => Edit::Set(t.clone()),
    };
    spec.keep_chapters = !opts.no_chapters;
    spec.keep_attachments = !opts.no_attachments;

    Ok(spec)
}

/// Helper to get a mutable reference to a kept track, or return an error if the
/// track is not among the kept ones
fn kept<'a>(
    spec: &'a mut RemuxSpec,
    id: u64,
    flag: &str,
) -> anyhow::Result<&'a mut TrackSelection> {
    spec.track_mut(TrackRef::input(id))
        .with_context(|| format!("{flag}: track {id} is not among the kept tracks"))
}

/// Run the remux and display progress, warnings, and verification results
async fn execute(tools: &Tools, spec: &RemuxSpec, th: &Theme) -> anyhow::Result<()> {
    // the driver's first phase re-probes the input for the staleness check
    draw_status("Validating input…");
    let mut running = remuxkit_core::remux::run(tools, spec);

    // one long-lived listener for the whole run
    let mut interrupt = std::pin::pin!(tokio::signal::ctrl_c());
    let mut cancelling = false;
    loop {
        tokio::select! {
            event = running.events.recv() => match event {
                Some(JobEvent::Progress(p)) => draw_progress(p),
                Some(JobEvent::Warning(w)) => {
                    clear_status();
                    anstream::println!("{}", th.paint(WARN, format!("! {w}")));
                }
                // error messages resurface in the final job error
                Some(JobEvent::Error(_)) => {}
                None => break,
            },
            _ = &mut interrupt, if !cancelling => {
                cancelling = true;
                running.cancel();
                clear_status();
                if spec.in_place() {
                    // the driver never kills mkvpropedit; a cancel only
                    // takes effect if the edit has not started yet
                    anstream::println!("cancelling; a started edit still finishes…");
                } else {
                    anstream::println!("cancelling…");
                }
            }
        }
    }

    let failed = if spec.in_place() {
        "in-place edit failed"
    } else {
        "remux failed"
    };

    let report = if cancelling {
        let result = running.wait().await;
        clear_status();
        result.context(failed)?
    } else {
        draw_status("Verifying output…");
        tokio::select! {
            result = running.wait() => {
                clear_status();
                result.context(failed)?
            }
            _ = &mut interrupt => {
                clear_status();
                if spec.target().exists() {
                    anstream::println!("The remux itself is complete; only verification was skipped.");
                    anyhow::bail!("interrupted while verifying the output");
                }

                anyhow::bail!("interrupted while finalizing the output");
            }
        }
    };

    let done = if spec.in_place() {
        "Edited in place"
    } else {
        "Remux complete"
    };
    match report.outcome {
        JobOutcome::Success => anstream::println!("{done}."),
        JobOutcome::SuccessWithWarnings => {
            anstream::println!("{}", th.paint(WARN, format!("{done}, with warnings.")));
        }
    }

    match report.verification {
        Verification::Clean => {
            anstream::println!("{}", th.paint(DIM, "Output verified against the spec."));
        }
        Verification::Diverged(divergences) => {
            anstream::println!("{}", th.paint(WARN, "! the output diverges from the spec:"));
            for d in divergences {
                anstream::println!("{}", th.paint(WARN, format!("  ! {d}")));
            }
        }
        Verification::Failed(e) => {
            anstream::println!(
                "{}",
                th.paint(WARN, format!("! could not verify the output: {e}"))
            );
        }
    }

    Ok(())
}

fn draw_progress(fraction: f32) {
    let percent = (fraction * 100.0).round() as u32;
    draw_status(&format!("Remuxing… {percent:>3}%"));
}

/// Width every transient line is padded to, so a shorter one fully
/// overwrites a longer one
const STATUS_WIDTH: usize = 24;

/// The `\r`-rewriting only makes sense on a terminal; piped output would
/// just collect control-character garbage
fn status_enabled() -> bool {
    use std::io::IsTerminal as _;
    std::io::stdout().is_terminal()
}

fn draw_status(text: &str) {
    if !status_enabled() {
        return;
    }
    anstream::print!("\r{text:<STATUS_WIDTH$}");
    let _ = std::io::Write::flush(&mut anstream::stdout());
}

fn clear_status() {
    if !status_enabled() {
        return;
    }
    anstream::print!("\r{:STATUS_WIDTH$}\r", "");
    let _ = std::io::Write::flush(&mut anstream::stdout());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::fixture;

    fn remux_opts() -> RemuxOpts {
        RemuxOpts {
            keep: None,
            default: Vec::new(),
            forced: Vec::new(),
            sdh: Vec::new(),
            visual_impaired: Vec::new(),
            commentary: Vec::new(),
            original: Vec::new(),
            text_descriptions: Vec::new(),
            languages: Vec::new(),
            names: Vec::new(),
            title: None,
            no_chapters: false,
            no_attachments: false,
            overwrite: false,
            in_place: false,
            dry_run: false,
        }
    }

    #[test]
    fn builds_spec_from_flags() {
        let info = fixture("green-mile");
        let mut opts = remux_opts();
        opts.keep = Some(vec![0, 1, 2, 4]);
        opts.default = vec![1];
        opts.forced = vec![4];
        opts.languages = vec![(4, "en".to_owned())];
        opts.names = vec![(2, String::new())];
        opts.title = Some(String::new());
        opts.no_attachments = true;

        let spec = build_spec(&info, "in.mkv".into(), Some("out.mkv".into()), &opts).unwrap();

        let ids: Vec<u64> = spec.tracks.iter().map(|t| t.id).collect();
        assert_eq!(ids, [0, 1, 2, 4]);

        // --default is exclusive within the class: the other kept audio
        // track is explicitly demoted, everything else is left alone
        let defaults: Vec<Option<bool>> = spec.tracks.iter().map(|t| t.default).collect();
        assert_eq!(defaults, [None, Some(true), Some(false), None]);

        assert_eq!(spec.tracks[3].forced, Some(true));
        assert_eq!(spec.tracks[3].language.as_deref(), Some("en"));
        assert_eq!(spec.tracks[2].name, Edit::Clear);
        assert_eq!(spec.title, Edit::Clear);
        assert!(spec.keep_chapters);
        assert!(!spec.keep_attachments);

        assert_eq!(spec.validate(from_ref(&info)), Ok(()));
    }

    #[test]
    fn keep_order_is_output_order() {
        let info = fixture("green-mile");
        let mut opts = remux_opts();
        opts.keep = Some(vec![1, 0]);

        let spec = build_spec(&info, "in.mkv".into(), Some("out.mkv".into()), &opts).unwrap();
        let ids: Vec<u64> = spec.tracks.iter().map(|t| t.id).collect();
        assert_eq!(ids, [1, 0]);
    }

    #[test]
    fn dry_run_renders_the_curated_plan() {
        let info = fixture("green-mile");
        let mut opts = remux_opts();
        opts.keep = Some(vec![0, 1, 2, 4]);
        opts.default = vec![1, 4];
        opts.languages = vec![(4, "en".to_owned())];
        opts.title = Some("The Green Mile (1999)".to_owned());
        opts.no_attachments = true;

        let spec = build_spec(&info, "in.mkv".into(), Some("out.mkv".into()), &opts).unwrap();
        let rendered = render_plan(&plan(&spec, from_ref(&info)), &Theme::plain());
        insta::assert_snapshot!("dry-run-green-mile", rendered);
    }

    #[test]
    fn dry_run_reports_blockers() {
        let info = fixture("green-mile");
        let spec =
            build_spec(&info, "in.mkv".into(), Some("in.mkv".into()), &remux_opts()).unwrap();

        let out = render_plan(&plan(&spec, from_ref(&info)), &Theme::plain());
        assert!(out.starts_with("No changes"), "got: {out}");
        assert!(out.contains("Cannot run:\n  ! "), "got: {out}");
    }

    #[test]
    fn in_place_spec_targets_the_input() {
        let info = fixture("green-mile");
        let mut opts = remux_opts();
        opts.in_place = true;
        opts.title = Some("A Different Title".to_owned());

        let spec = build_spec(&info, "in.mkv".into(), None, &opts).unwrap();
        assert!(spec.in_place());
        assert_eq!(spec.destination, Destination::InPlace);
        assert_eq!(spec.target(), std::path::Path::new("in.mkv"));
        assert_eq!(spec.validate(from_ref(&info)), Ok(()));
    }

    #[test]
    fn dry_run_renders_the_in_place_plan() {
        let info = fixture("green-mile");
        let mut opts = remux_opts();
        opts.in_place = true;
        opts.title = Some("A Different Title".to_owned());
        opts.default = vec![2];
        opts.names = vec![(2, "Kommentar".to_owned())];

        let spec = build_spec(&info, "in.mkv".into(), None, &opts).unwrap();
        let rendered = render_plan(&plan(&spec, from_ref(&info)), &Theme::plain());
        insta::assert_snapshot!("dry-run-green-mile-in-place", rendered);
    }

    #[test]
    fn dry_run_reports_in_place_blockers() {
        let info = fixture("green-mile");
        let mut opts = remux_opts();
        opts.in_place = true;
        opts.keep = Some(vec![0, 1]);

        let spec = build_spec(&info, "in.mkv".into(), None, &opts).unwrap();
        let out = render_plan(&plan(&spec, from_ref(&info)), &Theme::plain());
        assert!(out.contains("needs a full remux"), "got: {out}");
        assert!(
            !out.contains("Estimate"),
            "no size estimate without a new file, got: {out}"
        );
    }

    #[test]
    fn build_spec_rejects_unknown_ids() {
        let info = fixture("green-mile");

        let mut opts = remux_opts();
        opts.keep = Some(vec![0, 99]);
        let err = build_spec(&info, "in.mkv".into(), Some("out.mkv".into()), &opts).unwrap_err();
        assert!(err.to_string().contains("--keep: track 99"), "got: {err}");

        // edits must address kept tracks, not merely existing ones
        let mut opts = remux_opts();
        opts.keep = Some(vec![0, 1]);
        opts.default = vec![2];
        let err = build_spec(&info, "in.mkv".into(), Some("out.mkv".into()), &opts).unwrap_err();
        assert!(err.to_string().contains("--default: track 2"), "got: {err}");
    }
}
