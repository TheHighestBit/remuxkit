use std::io::IsTerminal as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use indicatif::ProgressBar;
use remuxkit_core::cover::{cover_name, cover_slot};
use remuxkit_core::error::Error;
use remuxkit_core::job::{self, JobError, JobEvent, JobOutcome, JobReport, Verification};
use remuxkit_core::ops::{TriedTrack, try_parameters};
use remuxkit_core::plan::{JobSteps, Plan, PlanContext, StepInfo, StepState, plan};
use remuxkit_core::probe::display::{format_duration, format_size};
use remuxkit_core::probe::{self, MediaInfo, SourceChapters};
use remuxkit_core::spec::{
    AttachmentSelection, ChapterPlan, ChapterRow, Destination, Edit, ExtractRef, MOST_MARKS,
    RemuxSpec, SpecError, TrackFlag, TrackRef, TrackSelection, attachment_name, clear_names,
    marks_every, name_by_number, read_chapter_files, read_hdr_metadata_files, same_path,
};
use remuxkit_core::tools::Tools;
use remuxkit_core::warnings::Warning;

use crate::theme::{DIM, Theme, WARN};
use crate::{NewChapterNames, RemuxOpts, Reported, flag_option, progress};

/// Probe, detect the crops `--crop ID:detect` asks for, build the spec
/// from the CLI options, and run the remux with a `\r`-updating status
/// line; Ctrl+C cancels
pub(crate) async fn run(
    tools: &Tools,
    path: PathBuf,
    output: Option<PathBuf>,
    mut opts: RemuxOpts,
) -> anyhow::Result<()> {
    let adds = added_files(&path, &opts.add)?;
    super::transform::read_saved_sets(&mut opts.encode)?;
    let probing = progress::spinner("Probing input…");
    let mut probes = vec![probe::probe_with(tools, &path).await?];
    if !adds.is_empty() {
        probing.set_message("Probing added files…");
    }
    for extra in &adds {
        let probe = probe::probe_with(tools, extra).await?;
        // ffprobe reads a picture as a one-frame video
        let format = probe.container.format.as_deref().unwrap_or_default();
        anyhow::ensure!(
            format != "image2" && !format.ends_with("_pipe"),
            "--add: `{}` is a picture; --cover or --attach stores it as an attachment",
            extra.display()
        );
        probes.push(probe);
    }
    probing.finish_and_clear();

    // a `.webm` name gets a WebM file
    let matroska = ["mkv", "mka", "mks", "mk3d", "webm"];
    let named = output
        .as_deref()
        .and_then(Path::extension)
        .map(|ext| ext.to_string_lossy().to_lowercase())
        .filter(|ext| !ext.is_empty());
    if let Some(ext) = named.filter(|ext| !matroska.contains(&ext.as_str())) {
        let th = Theme::detect();
        let line = format!("! the output is a Matroska file, though `.{ext}` names another format");
        anstream::println!("{}", th.paint(WARN, line));
    }

    let paths: Vec<PathBuf> = [path.clone()].into_iter().chain(adds).collect();
    super::transform::detect_crops(tools, &probes, &paths, &mut opts.encode).await?;
    let spec = build_spec(&probes, path, output, &opts)?;
    finish(tools, spec, probes, opts.dry_run).await
}

/// Print the plan, or run it. `sources` holds one probe per source, the
/// input's first. The encoder of each `--encoder-params` and of each
/// `--encoder-set` is tried with its parameters first, once validate has
/// nothing against the job. What the encoder says of parameters it takes
/// is printed with the warnings. Parameters it refuses stop the job
pub(super) async fn finish(
    tools: &Tools,
    mut spec: RemuxSpec,
    sources: Vec<MediaInfo>,
    dry_run: bool,
) -> anyhow::Result<()> {
    let files = read_hdr_metadata_files(&spec);
    // a target names the profile the track comes out as. An RPU file's
    // first RPU says which profile that is
    super::transform::resolve_named_targets(&mut spec, &sources, &files);
    let spec = &spec;
    let context = PlanContext {
        chapter_files: read_chapter_files(spec),
        files,
        sources,
    };
    let plan = plan(spec, &context);
    let th = Theme::detect();
    let tried = match plan.errors.is_empty() {
        true => {
            let trying = progress::spinner("Trying the encoder's parameters…");
            let tried = try_parameters(tools, spec, &context).await;
            trying.finish_and_clear();

            tried
        }
        false => Ok(Vec::new()),
    };
    if dry_run {
        // the plan is printed ahead of the error of a trial that could
        // not run
        let trials = tried.as_deref().unwrap_or_default();
        anstream::print!("{}", render_plan(spec, &plan, trials, &th));
        return match blockers(&plan, &tried?).is_empty() {
            true => Ok(()),
            false => Err(Reported.into()),
        };
    }

    let tried = tried?;
    let blockers = blockers(&plan, &tried);
    if !blockers.is_empty() {
        let mut lines: Vec<String> = blockers.iter().map(|b| format!("  ! {b}")).collect();
        lines.extend(hint(spec, &plan.errors).map(|h| format!("  {h}")));
        anyhow::bail!("cannot run:\n{}", lines.join("\n"));
    }

    let said = tried.iter().flat_map(TriedTrack::notes);
    let warnings = (plan.warnings.iter().map(ToString::to_string)).chain(said);
    for warning in warnings {
        anstream::println!("{}", th.paint(WARN, format!("! {warning}")));
    }

    execute(tools, spec, &context.sources[0], &plan, &th).await
}

/// What keeps a job from starting: the errors of its `plan`, then the
/// refusal of each encoder that was tried with its line
fn blockers(plan: &Plan, tried: &[TriedTrack]) -> Vec<String> {
    let refused = tried.iter().filter_map(TriedTrack::refusal);

    (plan.errors.iter().map(ToString::to_string))
        .chain(refused.map(|refused| refused.to_string()))
        .collect()
}

/// The plan of `spec` as a dry run prints it. `tried` holds the trial of
/// each encode whose parameters a line gives. What an encoder said of its
/// line follows the plan's warnings, and a refusal the plan's blockers
pub(super) fn render_plan(
    spec: &RemuxSpec,
    plan: &Plan,
    tried: &[TriedTrack],
    th: &Theme,
) -> String {
    let mut out = String::new();

    // the letters the change lines address an added file's tracks by
    if !spec.extras.is_empty() {
        out.push_str(&label(th, "Sources"));
        for (source, path) in spec.sources().enumerate() {
            let label = match source {
                0 => String::new(),
                n => format!("{}. ", TrackRef::source_label(n)),
            };
            out.push_str(&format!("  {label}{}\n", path.display()));
        }
        out.push('\n');
    }

    let leaves_out = (plan.warnings.iter()).any(|w| matches!(w, Warning::Mp4TrackLeftOut { .. }));
    if plan.changes.is_empty() && leaves_out {
        out.push_str("No changes but the tracks left out.\n");
    } else if plan.changes.is_empty() {
        out.push_str("No changes: the output would match the source.\n");
    } else {
        out.push_str(&label(th, "Changes"));
        for c in &plan.changes {
            out.push_str(&format!("  {}\n", th.render(&c.spans())));
        }
    }

    let said = tried.iter().flat_map(TriedTrack::notes);
    let warnings: Vec<String> = (plan.warnings.iter().map(ToString::to_string))
        .chain(said)
        .collect();
    if !warnings.is_empty() {
        out.push('\n');
        out.push_str(&label(th, "Warnings"));
        for w in &warnings {
            out.push_str(&format!("{}\n", th.paint(WARN, format!("  ! {w}"))));
        }
    }

    // a job that validate refuses for what writes it has no steps
    if !plan.steps.is_empty() {
        out.push('\n');
        out.push_str(&label(th, "Steps"));
    }

    for (i, step) in plan.steps.iter().enumerate() {
        out.push_str(&format!("  {}. {}\n", i + 1, step.title));
    }

    if let Some(input) = plan.estimate.input_bytes {
        let output = match plan.estimate.output_bytes {
            Some(b) => format_size(b),
            None => "?".to_owned(),
        };
        out.push_str(&format!(
            "\n{} {} → {output}",
            th.paint(DIM, "Estimate:"),
            format_size(input)
        ));
        if let Some(saves) = plan.estimate.saves().filter(|s| *s > 0) {
            out.push_str(&format!(" (saves {})", format_size(saves)));
        }
        out.push('\n');
    }

    let blockers = blockers(plan, tried);
    if !blockers.is_empty() {
        out.push('\n');
        out.push_str(&label(th, "Cannot run"));
        for blocker in &blockers {
            out.push_str(&format!("{}\n", th.paint(WARN, format!("  ! {blocker}"))));
        }
        if let Some(h) = hint(spec, &plan.errors) {
            out.push_str(&format!("{}\n", th.paint(DIM, format!("  {h}"))));
        }
    }

    out
}

/// What a blocker leaves unsaid
fn hint(spec: &RemuxSpec, errors: &[SpecError]) -> Option<&'static str> {
    let exists =
        |e: &SpecError| matches!(e, SpecError::OutputExists | SpecError::ExtractExists { .. });

    if errors.contains(&SpecError::InPlaceNothingToDo) && !spec.extracts.is_empty() {
        Some("the extractions alone are the `extract` command")
    } else if errors.iter().any(exists) {
        Some("--overwrite replaces what exists")
    } else {
        None
    }
}

/// A section label
pub(super) fn label(th: &Theme, name: &str) -> String {
    format!("{}\n", th.paint(DIM, format!("{name}:")))
}

/// The list of chapters `--generate-chapters` and `--chapter-names` make
/// for the output of a job over `input`. `None` where neither is given.
/// The marks go by the length the input states. New names go to the marks,
/// and without marks to the input's own list, whose chapters keep their
/// UIDs
fn listed_chapters(opts: &RemuxOpts, input: &MediaInfo) -> anyhow::Result<Option<Vec<ChapterRow>>> {
    let marks = match opts.generate_chapters {
        None => None,
        Some(minutes) => {
            let secs = input.container.duration_secs;
            let length = secs.and_then(|secs| Duration::try_from_secs_f64(secs).ok());
            let Some((secs, length)) = secs.zip(length) else {
                anyhow::bail!("--generate-chapters: the input does not say how long it is");
            };
            let Some(marks) = marks_every(minutes, length) else {
                anyhow::bail!(
                    "--generate-chapters: the input says it is {} long, which makes more than \
                     {MOST_MARKS} chapters",
                    format_duration(secs)
                );
            };

            Some(marks)
        }
    };
    let Some(names) = opts.chapter_names else {
        return Ok(marks);
    };
    let mut rows = match (marks, &input.chapters) {
        (Some(marks), _) => marks,
        (None, SourceChapters::None) => {
            anyhow::bail!("--chapter-names: the input has no chapters")
        }
        (None, chapters) => match chapters.rows() {
            Some(rows) => rows,
            None => anyhow::bail!(
                "--chapter-names: the input's chapters are more than a list of times and names, \
                 and such chapters are kept or dropped whole"
            ),
        },
    };
    match names {
        NewChapterNames::Numbered => name_by_number(&mut rows),
        NewChapterNames::None => clear_names(&mut rows),
    }

    Ok(Some(rows))
}

/// Map the CLI options onto a spec, starting from the identity remux of
/// the input and every added file. `probes` holds one probe per file,
/// the input's first
fn build_spec(
    probes: &[MediaInfo],
    input: PathBuf,
    output: Option<PathBuf>,
    opts: &RemuxOpts,
) -> anyhow::Result<RemuxSpec> {
    let destination = if opts.in_place {
        Destination::InPlace
    } else {
        Destination::NewFile {
            path: output.context("an output path is required unless --in-place")?,
        }
    };
    let mut spec = RemuxSpec::keeping_all_to(&probes[0], input, destination);
    spec.overwrite = opts.overwrite;
    for (path, info) in added_files(&spec.input, &opts.add)?
        .into_iter()
        .zip(&probes[1..])
    {
        if spec.add_extra(path.clone(), info).is_none() {
            anyhow::bail!(
                "`{}` has no video, audio or subtitle track to add",
                path.display()
            );
        }
    }

    // an in-place edit keeps the container's tracks, so a derived track
    // can only be extracted
    if !opts.in_place {
        let named_tracks = opts.named_tracks();
        super::transform::keep_derived_tracks(&mut spec, probes, &opts.encode, &named_tracks)?;
    }

    if let Some(keep) = &opts.keep {
        for track in keep {
            anyhow::ensure!(
                track.source < probes.len(),
                "--keep: track {track}: there is no --add file {}",
                TrackRef::source_label(track.source)
            );
        }

        spec.select_tracks(keep)
            .map_err(|e| anyhow::anyhow!("--keep: {e}"))?;
    }
    // a borrowed default yields to what --keep left of the input's
    // can still be overriden by --default
    spec.yield_borrowed_defaults(probes);

    for (i, track) in opts.default.iter().enumerate() {
        let kind = kept(&mut spec, probes, *track, "--default")?.kind;
        // a later id would take the flag from an earlier one
        anyhow::ensure!(
            !opts.default[..i].contains(track),
            "--default: track {track} is listed twice"
        );
        let earlier = opts.default[..i]
            .iter()
            .find(|t| spec.track(**t).is_some_and(|t| t.kind == kind));
        if let Some(earlier) = earlier {
            anyhow::bail!(
                "--default: tracks {earlier} and {track} are both {kind}; a class has one default"
            );
        }

        spec.make_default(*track)
            .map_err(|e| anyhow::anyhow!("--default: {e}"))?;
    }

    for (flag, set, cleared) in opts.flag_lists() {
        if let Some(track) = cleared.iter().find(|track| set.contains(track)) {
            let (setting, clearing) = (flag_option(flag, true), flag_option(flag, false));
            anyhow::bail!("{clearing}: track {track} is also in {setting}");
        }

        for (tracks, value) in [(set, true), (cleared, false)] {
            // --default went through make_default above
            if (flag, value) == (TrackFlag::Default, true) {
                continue;
            }

            for track in tracks {
                let cli_option = flag_option(flag, value);
                *kept(&mut spec, probes, *track, cli_option)?.flag_mut(flag) = Some(value);
            }
        }
    }

    super::transform::twice("--language", opts.languages.iter().map(|(t, _)| *t))?;
    super::transform::twice("--name", opts.names.iter().map(|(t, _)| *t))?;
    for (track, language) in &opts.languages {
        anyhow::ensure!(
            !language.is_empty(),
            "--language: empty language for track {track}"
        );

        kept(&mut spec, probes, *track, "--language")?.language = Some(language.clone());
    }

    for (track, name) in &opts.names {
        kept(&mut spec, probes, *track, "--name")?.name = if name.is_empty() {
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
    if opts.no_chapters {
        spec.chapters = ChapterPlan::Drop;
    }

    if let Some(file) = &opts.chapters {
        spec.chapters = ChapterPlan::File(file.clone());
    }

    if let Some(rows) = listed_chapters(opts, &probes[0])? {
        spec.chapters = ChapterPlan::List(rows);
    }

    for id in &opts.drop_attachments {
        anyhow::ensure!(
            probes[0].attachments.iter().any(|a| a.id == *id),
            "--drop-attachment: attachment {id} does not exist in the input"
        );

        spec.attachments
            .retain(|a| !matches!(a, AttachmentSelection::Keep(k) if k == id));
    }
    if opts.no_attachments {
        spec.attachments.clear();
    }

    for path in unique_files(&opts.attach) {
        spec.attachments
            .push(AttachmentSelection::Attach { path, name: None });
    }
    for path in unique_files(&opts.cover) {
        let name = cover_name(&path).context("--cover")?;
        let slot = cover_slot(&name);
        anyhow::ensure!(
            !spec
                .attached_files()
                .any(|(p, n)| cover_slot(&attachment_name(p, n)) == slot),
            "--cover: `{}` would be a second {name}; one cover per orientation",
            path.display()
        );
        let kept_cover = probes[0].attachments.iter().find(|a| {
            let kept = spec.attachments.contains(&AttachmentSelection::Keep(a.id));
            kept && a.filename.as_deref().and_then(cover_slot) == slot
        });
        if let Some(a) = kept_cover {
            anyhow::bail!(
                "--cover: the input keeps its own cover as attachment {} `{}`; --drop-attachment {} makes way for `{}`",
                a.id,
                a.filename.as_deref().unwrap_or_default(),
                a.id,
                path.display()
            );
        }

        spec.attachments.push(AttachmentSelection::Attach {
            path,
            name: Some(name),
        });
    }

    // the transforms name the metadata files they read, so extraction
    // names don't clash with them
    super::transform::add_video_transforms(&mut spec, probes, &opts.dolby_vision, &opts.encode)?;
    super::transform::add_audio_encodes(&mut spec, &opts.encode)?;
    super::transform::add_syncs(&mut spec, probes, &opts.sync)?;
    let chapters = opts.extract_chapters.iter();
    let chapters = chapters.map(|path| (ExtractRef::Chapters, path.clone()));
    let chapters: Vec<_> = chapters.collect();
    let items = [
        ("--extract", &opts.extract),
        ("--extract-attachment", &opts.extract_attachments),
        ("--extract-rpu", &opts.extract_rpus),
        ("--extract-hdr10plus", &opts.extract_hdr10plus),
        ("--extract-chapters", &chapters),
    ];
    for (cli_option, items) in items {
        super::extract::add_extractions(&mut spec, probes, items, opts.extract_dir.as_deref())
            .map_err(|e| anyhow::anyhow!("{cli_option}: {e}"))?;
    }

    Ok(spec)
}

/// The `--add` list as the job will read it: the same file twice is one
/// source, and the input cannot borrow from itself
fn added_files(input: &Path, add: &[PathBuf]) -> anyhow::Result<Vec<PathBuf>> {
    for path in add {
        anyhow::ensure!(
            !same_path(input, path),
            "--add: `{}` is the input; its tracks are already kept",
            path.display()
        );
    }

    Ok(unique_files(add))
}

/// A file list with the same file named twice folded to one
fn unique_files(paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = Vec::new();
    for path in paths {
        if !files.iter().any(|p| same_path(p, path)) {
            files.push(path.clone());
        }
    }

    files
}

/// The kept track `track`, or an error that says why it is not kept
fn kept<'a>(
    spec: &'a mut RemuxSpec,
    probes: &[MediaInfo],
    track: TrackRef,
    cli_option: &str,
) -> anyhow::Result<&'a mut TrackSelection> {
    if spec.track(track).is_none() {
        let letter = TrackRef::source_label(track.source);
        let probe = probes.get(track.source);
        anyhow::ensure!(
            probe.is_some(),
            "{cli_option}: track {track}: there is no --add file {letter}"
        );
        anyhow::ensure!(
            track.is_derived() || probe.and_then(|p| p.track(track.id)).is_some(),
            "{cli_option}: track {track} does not exist"
        );
    }

    spec.track_mut(track)
        .with_context(|| format!("{cli_option}: track {track} is not among the kept tracks"))
}

/// Run the plan with a bar per step, then print the report
async fn execute(
    tools: &Tools,
    spec: &RemuxSpec,
    input: &MediaInfo,
    plan: &Plan,
    th: &Theme,
) -> anyhow::Result<()> {
    let (noun, failed, done) = match spec.destination {
        Destination::NewFile { .. } => ("remux", "remux failed", "Remux complete"),
        Destination::InPlace => ("edit", "in-place edit failed", "Edited in place"),
        Destination::Untouched => ("extraction", "extraction failed", "Extraction complete"),
    };
    // what verify looks at
    let (what, diverge, verify_line) = if spec.destination.writes_container() {
        ("output", "diverges", "Verifying output…")
    } else {
        ("extractions", "diverge", "Verifying extractions…")
    };

    // the driver's first phase re-probes the input for the staleness check
    let mut status = progress::spinner("Validating input…");
    let mut step: Option<ProgressBar> = None;
    let mut steps = JobSteps::new(plan.steps.clone());
    let started = Instant::now();
    let mut running = job::run(tools, spec);

    // a Ctrl+C with no listener ends the process on Windows, before any
    // cleanup, so a listener stays armed for the whole run
    let mut interrupt = Box::pin(tokio::signal::ctrl_c());
    let mut listening = true;
    let mut cancelling = false;
    loop {
        tokio::select! {
            event = running.events.recv() => match event.inspect(|e| steps.event(e, Instant::now())) {
                Some(JobEvent::Step(i)) => {
                    status.finish_and_clear();
                    if let Some(bar) = step.take() {
                        progress::done(&bar);
                    }
                    let verb = plan.steps.get(i).map_or_else(|| "Working".to_owned(), step_verb);
                    step = Some(progress::bar(verb));
                }
                Some(JobEvent::Progress(p)) => {
                    if let Some(bar) = &step {
                        progress::set(bar, p);
                    }
                }
                Some(JobEvent::Decoder(decoder)) => {
                    let line = th.paint(DIM, format!("  decoding: {decoder}"));
                    step.as_ref().unwrap_or(&status).suspend(|| anstream::println!("{line}"));
                }
                Some(JobEvent::MeasuringDevice(device)) => {
                    let line = th.paint(DIM, format!("  measuring: {device}"));
                    step.as_ref().unwrap_or(&status).suspend(|| anstream::println!("{line}"));
                }
                Some(JobEvent::Encoder(encoder)) => {
                    let line = th.paint(DIM, format!("  encoding: {encoder}"));
                    step.as_ref().unwrap_or(&status).suspend(|| anstream::println!("{line}"));
                }
                Some(JobEvent::Warning(w)) => {
                    let line = th.paint(WARN, format!("! {w}"));
                    step.as_ref().unwrap_or(&status).suspend(|| anstream::println!("{line}"));
                }
                // error messages resurface in the final job error
                Some(JobEvent::Error(_)) => {}
                Some(JobEvent::Verifying) => {
                    if let Some(bar) = step.take() {
                        progress::done(&bar);
                    }
                    status = progress::spinner(verify_line);
                }
                None => break,
            },
            pressed = &mut interrupt, if listening => {
                // a listener that cannot be set up stays down
                if pressed.is_err() {
                    listening = false;
                    continue;
                }

                interrupt.set(tokio::signal::ctrl_c());
                if cancelling {
                    let line = "still cancelling…";
                    step.as_ref().unwrap_or(&status).suspend(|| anstream::println!("{line}"));
                    continue;
                }

                if steps.verifying() {
                    status.finish_and_clear();
                    anstream::println!("The {noun} itself is complete; only verification was skipped.");
                    anyhow::bail!("interrupted while verifying the {what}");
                }

                cancelling = true;
                running.cancel();
                // the driver never stops an edit in place: while that step
                // runs a cancel only takes effect once it is done
                let killable = steps.running().is_none_or(|(_, s)| s.interruptible);
                let line = if killable {
                    "cancelling…"
                } else {
                    "cancelling; a started edit still finishes…"
                };
                step.as_ref().unwrap_or(&status).suspend(|| anstream::println!("{line}"));
            }
        }
    }

    // the stream ends with the driver, so the result is already in
    status.finish_and_clear();
    let result = running.wait().await;
    if let Some(bar) = step.take() {
        if result.is_ok() {
            progress::done(&bar);
        } else {
            progress::stop(&bar);
        }
    }

    steps.end(result.as_ref(), Instant::now());
    let took = started.elapsed();
    // the report goes below the bars, which stay on a terminal
    let cancelled = matches!(result, Err(Error::Job(JobError::Cancelled)));
    if !cancelled && std::io::stderr().is_terminal() {
        anstream::println!();
    }
    let report = match result {
        Ok(report) => report,
        // a cancel was asked for, so it gets no report
        Err(e) if cancelled => return Err(e).context(failed),
        // the error follows the steps
        Err(e) => {
            anstream::print!("{}", render_steps(&steps, None, th));
            return Err(e).context(failed);
        }
    };

    anstream::print!("{}", render_result(done, spec, input, &report, took, th));
    anstream::println!();
    anstream::print!("{}", render_steps(&steps, Some(&report.verification), th));
    match report.verification {
        Verification::Clean => Ok(()),
        Verification::Diverged(divergences) => {
            anstream::println!();
            anstream::println!(
                "{}",
                th.paint(WARN, format!("! the {what} {diverge} from the spec:"))
            );
            for d in divergences {
                anstream::println!("{}", th.paint(WARN, format!("  ! {d}")));
            }

            Err(Reported.into())
        }
        Verification::Failed(e) => {
            anstream::println!(
                "{}",
                th.paint(WARN, format!("! could not verify the {what}: {e}"))
            );

            Err(Reported.into())
        }
    }
}

/// The bar's verb while a step runs
fn step_verb(step: &StepInfo) -> String {
    let mut letters = step.verb.chars();
    let first = letters.next().map(|c| c.to_ascii_uppercase());

    first.into_iter().chain(letters).collect()
}

/// Final job report
fn render_result(
    done: &str,
    spec: &RemuxSpec,
    input: &MediaInfo,
    report: &JobReport,
    took: Duration,
    th: &Theme,
) -> String {
    let mut out = match report.outcome {
        JobOutcome::Success => format!("{done}.\n"),
        JobOutcome::SuccessWithWarnings => {
            format!("{}\n", th.paint(WARN, format!("{done}, with warnings.")))
        }
    };
    if spec.destination.writes_container() {
        let size = report.output.as_ref().and_then(|o| o.container.size_bytes);
        let mut line = spec.target().display().to_string();
        if let Some(size) = size {
            line.push_str(&format!(" · {}", format_size(size)));
        }
        // an edit in place has no other file to compare with
        let saved = match (input.container.size_bytes, size) {
            (Some(input), Some(output)) if input > output && !spec.in_place() => {
                Some(input - output)
            }
            _ => None,
        };
        if let Some(saved) = saved {
            line.push_str(&format!(", saved {}", format_size(saved)));
        }

        out.push_str(&format!("  {line}\n"));
    }

    let landed: Vec<u64> = report.extracted.iter().filter_map(|e| e.size).collect();
    if !landed.is_empty() {
        let files = match landed.len() {
            1 => "1 file".to_owned(),
            n => format!("{n} files"),
        };
        let size = format_size(landed.iter().sum::<u64>());
        out.push_str(&format!("  extracted {files} · {size}\n"));
    }
    out.push_str(&format!("  took {}\n", format_duration(took.as_secs_f64())));

    out
}

/// Every step and the verify. `verification` is what the verify found,
/// once it has run
fn render_steps(steps: &JobSteps, verification: Option<&Verification>, th: &Theme) -> String {
    let describe = |state: StepState, took: Option<Duration>, done: String| {
        let took = took.map(|d| format_duration(d.as_secs_f64()));
        match (state, took) {
            (StepState::Done, Some(took)) => format!("{done} in {took}"),
            (StepState::Done, None) => done,
            (StepState::Failed, Some(took)) => th.paint(WARN, format!("failed after {took}")),
            (StepState::Failed, None) => th.paint(WARN, "failed"),
            (StepState::Running, _) => "running".to_owned(),
            (StepState::Pending, _) => th.paint(DIM, "not run"),
        }
    };
    let mut out = label(th, "Steps");
    for (i, s) in steps.steps().iter().enumerate() {
        let measured_on = (steps.measuring_device(i)).map(|device| format!("measured on {device}"));
        let coders: String = [steps.decoder(i), measured_on.as_deref(), steps.encoder(i)]
            .into_iter()
            .flatten()
            .map(|coder| th.paint(DIM, format!(" · {coder}")))
            .collect();
        let state = describe(steps.state(i), steps.took(i), "done".to_owned());
        out.push_str(&format!("  {}. {}{coders} · {state}\n", i + 1, s.title));
    }
    let found = match verification {
        Some(Verification::Clean) => "clean".to_owned(),
        Some(Verification::Diverged(d)) => th.paint(
            WARN,
            match d.len() {
                1 => "1 divergence".to_owned(),
                n => format!("{n} divergences"),
            },
        ),
        // a failed verify reads as failed, one that never ran as not run
        Some(Verification::Failed(_)) | None => "done".to_owned(),
    };
    let verify = describe(steps.verify_state(), steps.verify_took(), found);
    out.push_str(&format!("  verify · {verify}\n"));

    out
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;
    use std::slice::from_ref;

    use super::*;
    use crate::commands::transform::{detect_crops, resolve_named_targets};
    use crate::theme::Theme;
    use crate::{Crop, parse_dolby_vision};
    use remuxkit_core::encoder_parameters::{SavedSet, SavedSets, read_line, table_of};
    use remuxkit_core::ops::ParameterTrial;
    use remuxkit_core::plan::plan;
    use remuxkit_core::probe::{
        CodedHeaders, DvProfile, HdrFormat, HdrMetadataFile, Mp4Answer, Mp4Facts, Mp4Refusal,
        SourceChapter, Track, TrackKind, Uncarried,
    };
    use remuxkit_core::spec::{
        ActiveArea, AudioCodec, AudioEncode, AudioIntents, DolbyVision, Downmix, DvTarget, Encode,
        EncoderParameters, EncoderSettings, ExtractRef, Extraction, FelUse, Hdr10Plus, Intents,
        KeptRpus, NvencPreset, PeakSource, PictureCrop, Preset, RpuSource, ScaleToFit, TrackSync,
        TrackTransform, VideoCodec, VideoEncode, VideoEncoder, VideoIntents, X265Preset,
    };
    use remuxkit_core::testing::{
        dev_tools, fixture, green_mile_in_av1, green_mile_in_ivf, green_mile_in_p10_0, info,
        jpeg_file, letterboxed_file, mp4_extraction_facts, plan_context, png_file, subtitle, video,
        x265_encode,
    };

    fn remux_opts() -> RemuxOpts {
        RemuxOpts {
            add: Vec::new(),
            keep: None,
            default: Vec::new(),
            no_default: Vec::new(),
            forced: Vec::new(),
            no_forced: Vec::new(),
            sdh: Vec::new(),
            no_sdh: Vec::new(),
            visual_impaired: Vec::new(),
            no_visual_impaired: Vec::new(),
            commentary: Vec::new(),
            no_commentary: Vec::new(),
            original: Vec::new(),
            no_original: Vec::new(),
            text_descriptions: Vec::new(),
            no_text_descriptions: Vec::new(),
            languages: Vec::new(),
            names: Vec::new(),
            title: None,
            no_chapters: false,
            chapters: None,
            generate_chapters: None,
            chapter_names: None,
            no_attachments: false,
            drop_attachments: Vec::new(),
            attach: Vec::new(),
            cover: Vec::new(),
            dolby_vision: crate::DolbyVisionOpts::default(),
            encode: crate::EncodeOpts::default(),
            sync: Vec::new(),
            extract: Vec::new(),
            extract_attachments: Vec::new(),
            extract_rpus: Vec::new(),
            extract_hdr10plus: Vec::new(),
            extract_chapters: None,
            extract_dir: None,
            overwrite: false,
            in_place: false,
            dry_run: false,
        }
    }

    /// A probe of a file that states `secs` as its length and holds
    /// `chapters`
    fn file_with(secs: Option<f64>, chapters: SourceChapters) -> MediaInfo {
        let mut probe = info(vec![video(0)]);
        probe.container.duration_secs = secs;
        probe.chapters = chapters;

        probe
    }

    /// The list of chapters in the spec that `opts` build over `probe`
    fn rows_built(probe: &MediaInfo, opts: &RemuxOpts) -> anyhow::Result<Vec<ChapterRow>> {
        let output = Some("out.mkv".into());
        let spec = build_spec(from_ref(probe), "in.mkv".into(), output, opts)?;
        let ChapterPlan::List(rows) = spec.chapters else {
            panic!("no list of chapters: {:?}", spec.chapters);
        };

        Ok(rows)
    }

    /// Two chapters with names of their own, 90 seconds apart
    fn two_named_chapters() -> SourceChapters {
        let chapter = |uid, secs: u64, name: &str| SourceChapter {
            uid: Some(uid),
            nanos: secs * 1_000_000_000,
            name: name.to_owned(),
        };

        SourceChapters::Plain(vec![chapter(5, 0, "Opening"), chapter(6, 90, "End")])
    }

    /// The marks are the output's whole list, so the input's own chapters
    /// go. The marks go by the input's length, and a file that states none
    /// gets no marks
    #[test]
    fn generated_chapters_take_the_place_of_the_inputs() {
        let twenty_five_minutes = file_with(Some(1500.0), two_named_chapters());
        let mut opts = remux_opts();
        opts.generate_chapters = NonZeroU32::new(10);

        let rows = rows_built(&twenty_five_minutes, &opts).unwrap();

        let marks: Vec<_> = rows
            .iter()
            .map(|row| (row.uid, row.start.as_secs()))
            .collect();
        assert_eq!(marks, [(None, 0), (None, 600), (None, 1200)]);
        assert_eq!(rows[2].name, "Chapter 03");

        opts.chapter_names = Some(NewChapterNames::None);
        let rows = rows_built(&twenty_five_minutes, &opts).unwrap();
        assert_eq!(rows.len(), 3);
        assert!(rows.iter().all(|row| row.name.is_empty()));

        let without_length = file_with(None, two_named_chapters());
        assert!(rows_built(&without_length, &opts).is_err());
    }

    /// Each row has its chapter's UID, so the chapter keeps its time and
    /// what else it holds
    #[test]
    fn new_names_go_to_the_inputs_own_chapters() {
        let probe = file_with(Some(1500.0), two_named_chapters());
        let mut opts = remux_opts();
        let uids_and_names = |rows: &[ChapterRow]| -> Vec<(Option<u64>, String)> {
            rows.iter().map(|row| (row.uid, row.name.clone())).collect()
        };

        opts.chapter_names = Some(NewChapterNames::Numbered);
        let rows = rows_built(&probe, &opts).unwrap();
        let numbered = [
            (Some(5), "Chapter 01".to_owned()),
            (Some(6), "Chapter 02".to_owned()),
        ];
        assert_eq!(uids_and_names(&rows), numbered);
        assert_eq!(rows[1].start, Duration::from_secs(90));

        opts.chapter_names = Some(NewChapterNames::None);
        let rows = rows_built(&probe, &opts).unwrap();
        assert_eq!(
            uids_and_names(&rows),
            [(Some(5), String::new()), (Some(6), String::new())]
        );
    }

    /// Chapters that are no plain list are kept or dropped whole, and a
    /// file without chapters has no names to change
    #[test]
    fn new_names_are_refused_where_the_input_has_no_plain_list() {
        let mut opts = remux_opts();
        opts.chapter_names = Some(NewChapterNames::Numbered);
        let two_editions = SourceChapters::Other {
            editions: 2,
            chapters: 5,
        };

        assert!(rows_built(&file_with(Some(1500.0), SourceChapters::None), &opts).is_err());
        assert!(rows_built(&file_with(Some(1500.0), two_editions), &opts).is_err());
    }

    #[test]
    fn builds_spec_from_cli_options() {
        let info = fixture("green-mile");
        let mut opts = remux_opts();
        opts.keep = Some([0, 1, 2, 4].map(TrackRef::input).to_vec());
        opts.default = [1].map(TrackRef::input).to_vec();
        opts.forced = [4].map(TrackRef::input).to_vec();
        opts.languages = vec![(TrackRef::input(4), "en".to_owned())];
        opts.names = vec![(TrackRef::input(2), String::new())];
        opts.title = Some(String::new());
        opts.no_attachments = true;

        let spec = build_spec(
            from_ref(&info),
            "in.mkv".into(),
            Some("out.mkv".into()),
            &opts,
        )
        .unwrap();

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
        assert_eq!(spec.chapters, ChapterPlan::Keep);
        assert!(spec.attachments.is_empty());

        assert_eq!(spec.validate(&plan_context(&info)), Ok(()));

        // a file with attachments keeps them until --no-attachments
        let lantern = fixture("lantern");
        let kept = build_spec(
            from_ref(&lantern),
            "in.mkv".into(),
            Some("out.mkv".into()),
            &remux_opts(),
        )
        .unwrap();
        assert_eq!(kept.kept_attachments().collect::<Vec<u64>>(), [1, 2]);
    }

    #[test]
    fn the_no_cli_options_clear_the_flags_of_the_tracks_they_name() {
        let info = fixture("green-mile");
        let mut opts = remux_opts();
        opts.no_default = vec![TrackRef::input(1)];
        opts.no_commentary = vec![TrackRef::input(3)];
        opts.no_sdh = vec![TrackRef::input(4)];

        let spec = build_spec(
            from_ref(&info),
            "in.mkv".into(),
            Some("out.mkv".into()),
            &opts,
        )
        .unwrap();

        let track = |id| spec.track(TrackRef::input(id)).unwrap();
        assert_eq!(track(1).default, Some(false));
        assert_eq!(track(3).commentary, Some(false));
        assert_eq!(track(4).hearing_impaired, Some(false));
        assert_eq!(spec.validate(&plan_context(&info)), Ok(()));
    }

    fn test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("remuxkit-cli-{name}"));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn lantern_spec(opts: &RemuxOpts) -> anyhow::Result<RemuxSpec> {
        build_spec(
            from_ref(&fixture("lantern")),
            "in.mkv".into(),
            Some("out.mkv".into()),
            opts,
        )
    }

    #[test]
    fn attachment_cli_options_shape_the_list() {
        let dir = test_dir("attachment-cli-options");
        let tall = png_file(&dir, "tall.png", 600, 900);
        let (a, b) = (dir.join("a.ttf"), dir.join("b.ttf"));
        std::fs::write(&a, b"font a").unwrap();
        std::fs::write(&b, b"font b").unwrap();
        let mut opts = remux_opts();
        opts.drop_attachments = vec![1];
        opts.attach = vec![a.clone(), b.clone(), a.clone()];
        opts.cover = vec![tall.clone()];

        let spec = lantern_spec(&opts).unwrap();
        assert_eq!(spec.kept_attachments().collect::<Vec<u64>>(), [2]);
        assert_eq!(
            spec.attached_files().collect::<Vec<_>>(),
            [
                (a.as_path(), None),
                (b.as_path(), None),
                (tall.as_path(), Some("cover.png")),
            ],
            "a repeated --attach is one file; the cover is named by its shape"
        );
        assert_eq!(spec.validate(&plan_context(&fixture("lantern"))), Ok(()));

        // --no-attachments alongside: the input's all go, the adds stay
        opts.no_attachments = true;
        let spec = lantern_spec(&opts).unwrap();
        assert_eq!(spec.kept_attachments().count(), 0);
        assert_eq!(spec.attached_files().count(), 3);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn attachment_cli_options_are_checked() {
        let dir = test_dir("attachment-checks");

        let mut opts = remux_opts();
        opts.drop_attachments = vec![9];
        let err = lantern_spec(&opts).unwrap_err();
        assert!(
            err.to_string().contains("--drop-attachment: attachment 9"),
            "got: {err}"
        );

        let text = dir.join("notes.txt");
        std::fs::write(&text, "not an image").unwrap();
        let mut opts = remux_opts();
        opts.cover = vec![text];
        let err = format!("{:#}", lantern_spec(&opts).unwrap_err());
        assert!(
            err.starts_with("--cover: `") && err.ends_with("is not a JPEG or PNG"),
            "got: {err}"
        );

        // the input's own cover holds its slot until it is dropped
        let mut opts = remux_opts();
        opts.cover = vec![png_file(&dir, "a.png", 600, 900)];
        let err = lantern_spec(&opts).unwrap_err();
        assert!(
            err.to_string().contains("--drop-attachment 1 makes way"),
            "got: {err}"
        );

        // two covers of one orientation would fill the same slot, whatever
        // their formats
        opts.drop_attachments = vec![1];
        opts.cover.push(jpeg_file(&dir, "b.jpg", 500, 800));
        let err = lantern_spec(&opts).unwrap_err();
        assert!(err.to_string().contains("second cover.jpg"), "got: {err}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dry_run_renders_a_cover_swap() {
        let dir = test_dir("cover-swap");
        let info = fixture("lantern");
        let mut opts = remux_opts();
        opts.drop_attachments = vec![1];
        opts.cover = vec![png_file(&dir, "art.png", 600, 900)];

        let spec = lantern_spec(&opts).unwrap();
        let rendered = render_plan(
            &spec,
            &plan(&spec, &plan_context(&info)),
            &[],
            &Theme::plain(),
        );
        insta::assert_snapshot!("dry-run-lantern-cover-swap", rendered);

        // the same swap applies in place
        opts.in_place = true;
        let spec = build_spec(from_ref(&info), "in.mkv".into(), None, &opts).unwrap();
        let p = plan(&spec, &plan_context(&info));
        assert_eq!(p.errors, Vec::new());
        assert_eq!(p.steps[0].title, "edit");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn keep_order_is_output_order() {
        let info = fixture("green-mile");
        let mut opts = remux_opts();
        opts.keep = Some([1, 0].map(TrackRef::input).to_vec());

        let spec = build_spec(
            from_ref(&info),
            "in.mkv".into(),
            Some("out.mkv".into()),
            &opts,
        )
        .unwrap();
        let ids: Vec<u64> = spec.tracks.iter().map(|t| t.id).collect();
        assert_eq!(ids, [1, 0]);
    }

    #[test]
    fn dry_run_renders_the_curated_plan() {
        let info = fixture("green-mile");
        let mut opts = remux_opts();
        opts.keep = Some([0, 1, 2, 4].map(TrackRef::input).to_vec());
        opts.default = [1, 4].map(TrackRef::input).to_vec();
        opts.languages = vec![(TrackRef::input(4), "en".to_owned())];
        opts.title = Some("The Green Mile (1999)".to_owned());
        opts.no_attachments = true;

        let spec = build_spec(
            from_ref(&info),
            "in.mkv".into(),
            Some("out.mkv".into()),
            &opts,
        )
        .unwrap();
        let rendered = render_plan(
            &spec,
            &plan(&spec, &plan_context(&info)),
            &[],
            &Theme::plain(),
        );
        insta::assert_snapshot!("dry-run-green-mile", rendered);
    }

    #[test]
    fn change_lines_take_the_probe_colours() {
        use crate::theme::{KIND_AUDIO, KIND_SUBTITLE};
        use remuxkit_core::changes::Change;
        use remuxkit_core::probe::TrackKind;

        let th = Theme { enabled: true };
        let drop = Change::Drop {
            track: TrackRef::input(3),
            kind: TrackKind::Audio,
            saves: Some(2048),
        };
        assert_eq!(
            th.render(&drop.spans()),
            format!(
                "drop {} #3 ({})",
                th.paint(KIND_AUDIO, "audio"),
                th.paint(DIM, format!("saves {}", format_size(2048)))
            )
        );

        let default = Change::Default {
            kind: TrackKind::Subtitle,
            from: Vec::new(),
            to: vec![TrackRef::input(4)],
        };
        assert_eq!(
            th.render(&default.spans()),
            format!("default {}: none → #4", th.paint(KIND_SUBTITLE, "subtitle"))
        );
        assert_eq!(
            Theme::plain().render(&drop.spans()),
            drop.to_string(),
            "plain output is core's wording"
        );
    }

    #[test]
    fn dry_run_reports_blockers() {
        let info = fixture("green-mile");
        let spec = build_spec(
            from_ref(&info),
            "in.mkv".into(),
            Some("in.mkv".into()),
            &remux_opts(),
        )
        .unwrap();

        let out = render_plan(
            &spec,
            &plan(&spec, &plan_context(&info)),
            &[],
            &Theme::plain(),
        );
        assert!(out.starts_with("No changes"), "got: {out}");
        assert!(out.contains("Cannot run:\n  ! "), "got: {out}");
    }

    #[test]
    fn in_place_spec_targets_the_input() {
        let info = fixture("green-mile");
        let mut opts = remux_opts();
        opts.in_place = true;
        opts.title = Some("A Different Title".to_owned());

        let spec = build_spec(from_ref(&info), "in.mkv".into(), None, &opts).unwrap();
        assert!(spec.in_place());
        assert_eq!(spec.destination, Destination::InPlace);
        assert_eq!(spec.target(), std::path::Path::new("in.mkv"));
        assert_eq!(spec.validate(&plan_context(&info)), Ok(()));
    }

    #[test]
    fn dry_run_renders_the_in_place_plan() {
        let info = fixture("green-mile");
        let mut opts = remux_opts();
        opts.in_place = true;
        opts.title = Some("A Different Title".to_owned());
        opts.default = [2].map(TrackRef::input).to_vec();
        opts.names = vec![(TrackRef::input(2), "Kommentar".to_owned())];

        let spec = build_spec(from_ref(&info), "in.mkv".into(), None, &opts).unwrap();
        let rendered = render_plan(
            &spec,
            &plan(&spec, &plan_context(&info)),
            &[],
            &Theme::plain(),
        );
        insta::assert_snapshot!("dry-run-green-mile-in-place", rendered);
    }

    #[test]
    fn dry_run_reports_in_place_blockers() {
        let info = fixture("green-mile");
        let mut opts = remux_opts();
        opts.in_place = true;
        opts.keep = Some([0, 1].map(TrackRef::input).to_vec());

        let spec = build_spec(from_ref(&info), "in.mkv".into(), None, &opts).unwrap();
        let out = render_plan(
            &spec,
            &plan(&spec, &plan_context(&info)),
            &[],
            &Theme::plain(),
        );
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
        opts.keep = Some([0, 99].map(TrackRef::input).to_vec());
        let err = build_spec(
            from_ref(&info),
            "in.mkv".into(),
            Some("out.mkv".into()),
            &opts,
        )
        .unwrap_err();
        assert!(err.to_string().contains("--keep: track 99"), "got: {err}");

        // edits must address kept tracks, not merely existing ones
        let mut opts = remux_opts();
        opts.keep = Some([0, 1].map(TrackRef::input).to_vec());
        opts.default = [2].map(TrackRef::input).to_vec();
        let err = build_spec(
            from_ref(&info),
            "in.mkv".into(),
            Some("out.mkv".into()),
            &opts,
        )
        .unwrap_err();
        assert!(err.to_string().contains("--default: track 2"), "got: {err}");
    }

    /// green-mile with pianist borrowed whole, narrowed to its audio
    fn with_extra() -> (Vec<MediaInfo>, RemuxOpts) {
        let probes = vec![fixture("green-mile"), fixture("pianist")];
        let mut opts = remux_opts();
        opts.add = vec!["pianist.mkv".into()];
        opts.keep = Some(vec![
            TrackRef::input(0),
            TrackRef::input(1),
            TrackRef::new(1, 1),
            TrackRef::input(4),
        ]);
        (probes, opts)
    }

    #[test]
    fn builds_spec_with_an_added_file() {
        let (probes, mut opts) = with_extra();
        let borrowed = TrackRef::new(1, 1);
        opts.default = vec![borrowed];
        opts.commentary = vec![borrowed];
        opts.languages = vec![(borrowed, "en".to_owned())];
        opts.names = vec![(borrowed, "Pianist".to_owned())];

        let spec = build_spec(&probes, "in.mkv".into(), Some("out.mkv".into()), &opts).unwrap();
        assert_eq!(spec.extras, [PathBuf::from("pianist.mkv")]);
        let refs: Vec<TrackRef> = spec.tracks.iter().map(TrackSelection::track_ref).collect();
        assert_eq!(
            refs,
            [
                TrackRef::input(0),
                TrackRef::input(1),
                borrowed,
                TrackRef::input(4)
            ]
        );

        // the class default reaches across files
        let defaults: Vec<Option<bool>> = spec.tracks.iter().map(|t| t.default).collect();
        assert_eq!(defaults, [None, Some(false), Some(true), None]);
        let t = &spec.tracks[2];
        assert_eq!(t.commentary, Some(true));
        assert_eq!(t.language.as_deref(), Some("en"));
        assert_eq!(t.name, Edit::Set("Pianist".to_owned()));
        assert_eq!(
            spec.validate(&PlanContext {
                sources: probes,
                ..PlanContext::default()
            }),
            Ok(())
        );

        // an added file's track that is not kept is refused like any other
        let (probes, mut opts) = with_extra();
        opts.forced = vec![TrackRef::new(1, 2)];
        let err = build_spec(&probes, "in.mkv".into(), Some("out.mkv".into()), &opts).unwrap_err();
        assert!(err.to_string().contains("--forced: track A2"), "got: {err}");
    }

    #[test]
    fn add_rejects_the_input_and_folds_duplicates() {
        let err = added_files(Path::new("in.mkv"), &["in.mkv".into()]).unwrap_err();
        assert!(err.to_string().contains("is the input"), "got: {err}");
        if cfg!(any(windows, target_os = "macos")) {
            let err = added_files(Path::new("in.mkv"), &["IN.MKV".into()]).unwrap_err();
            assert!(err.to_string().contains("is the input"), "got: {err}");
        }

        let adds = added_files(
            Path::new("in.mkv"),
            &["a.ac3".into(), "b.srt".into(), "a.ac3".into()],
        )
        .unwrap();
        assert_eq!(adds, [PathBuf::from("a.ac3"), "b.srt".into()]);
    }

    #[test]
    fn a_duplicate_add_is_one_source() {
        // `run` probes the deduplicated list, so the spec must fold the
        // duplicate too or every later source reads the wrong probe
        let (probes, mut opts) = with_extra();
        opts.add = vec!["pianist.mkv".into(), "pianist.mkv".into()];

        let spec = build_spec(&probes, "in.mkv".into(), Some("out.mkv".into()), &opts).unwrap();
        assert_eq!(spec.extras, [PathBuf::from("pianist.mkv")]);
        assert_eq!(
            spec.validate(&PlanContext {
                sources: probes,
                ..PlanContext::default()
            }),
            Ok(())
        );
    }

    #[test]
    fn keep_can_hand_default_to_a_borrowed_track() {
        // dropping the input's default audio leaves the borrowed track's
        // own flag standing: --keep decides before defaults yield
        let (probes, mut opts) = with_extra();
        let a1 = TrackRef::new(1, 1);
        opts.keep = Some(vec![TrackRef::input(0), a1, TrackRef::input(4)]);

        let spec = build_spec(&probes, "in.mkv".into(), Some("out.mkv".into()), &opts).unwrap();
        let borrowed = spec.tracks.iter().find(|t| t.track_ref() == a1).unwrap();
        assert_eq!(borrowed.default, None, "the only audio is not demoted");
        assert!(borrowed.is_default(&probes));
    }

    #[test]
    fn dry_run_lists_the_sources() {
        let (probes, mut opts) = with_extra();
        opts.default = vec![TrackRef::new(1, 1)];

        let spec = build_spec(&probes, "in.mkv".into(), Some("out.mkv".into()), &opts).unwrap();
        let rendered = render_plan(
            &spec,
            &plan(
                &spec,
                &PlanContext {
                    sources: probes,
                    ..PlanContext::default()
                },
            ),
            &[],
            &Theme::plain(),
        );
        insta::assert_snapshot!("dry-run-green-mile-with-extra", rendered);
    }

    #[test]
    fn dry_run_renders_an_extraction_of_a_dropped_track() {
        let info = fixture("green-mile");
        let mut opts = remux_opts();
        opts.keep = Some(
            (0..=23)
                .filter(|id| *id != 4)
                .map(TrackRef::input)
                .collect(),
        );
        opts.extract = vec![(ExtractRef::Track(TrackRef::input(4)), None)];

        let spec = build_spec(
            from_ref(&info),
            "in.mkv".into(),
            Some("out.mkv".into()),
            &opts,
        )
        .unwrap();
        let rendered = render_plan(
            &spec,
            &plan(&spec, &plan_context(&info)),
            &[],
            &Theme::plain(),
        );
        insta::assert_snapshot!("dry-run-green-mile-extract-dropped", rendered);
    }

    #[test]
    fn dry_run_renders_a_dolby_vision_conversion() {
        let info = fixture("transformers");
        let mut opts = remux_opts();
        opts.dolby_vision.dolby_vision = vec![parse_dolby_vision("0:8.1").unwrap()];

        let spec = build_spec(
            from_ref(&info),
            "in.mkv".into(),
            Some("out.mkv".into()),
            &opts,
        )
        .unwrap();
        assert_eq!(spec.validate(&plan_context(&info)), Ok(()));
        let rendered = render_plan(
            &spec,
            &plan(&spec, &plan_context(&info)),
            &[],
            &Theme::plain(),
        );
        insta::assert_snapshot!("dry-run-transformers-dolby-vision", rendered);
    }

    #[test]
    fn a_dolby_vision_target_is_checked() {
        // the profile is validate's to check; the plan reports it
        let info = fixture("green-mile");
        let mut opts = remux_opts();
        opts.dolby_vision.dolby_vision = vec![parse_dolby_vision("0:8.1").unwrap()];
        let spec = build_spec(
            from_ref(&info),
            "in.mkv".into(),
            Some("out.mkv".into()),
            &opts,
        )
        .unwrap();
        let already = SpecError::DolbyVisionAlready81 {
            track: TrackRef::input(0),
            kept: KeptRpus {
                profile: DvProfile::P8 { compat_id: 1 },
                mapped: false,
            },
        };
        assert_eq!(plan(&spec, &plan_context(&info)).errors, [already]);

        opts.dolby_vision
            .dolby_vision
            .push(parse_dolby_vision("0:8.1").unwrap());
        let err = build_spec(
            from_ref(&info),
            "in.mkv".into(),
            Some("out.mkv".into()),
            &opts,
        )
        .unwrap_err();
        assert_eq!(err.to_string(), "--dolby-vision: track 0 is listed twice");
    }

    #[test]
    fn a_dolby_vision_target_takes_the_name_of_the_outputs_codec() {
        // the fixture is P8.1
        let info = fixture("green-mile");
        let video = TrackRef::input(0);
        let built = |encode: Option<&VideoEncode>, name: &str| {
            let mut opts = remux_opts();
            opts.encode.encode = Vec::from_iter(encode.map(|e| (video, Encode::Video(e.clone()))));
            let named = parse_dolby_vision(&format!("0:{name}")).unwrap();
            opts.dolby_vision.dolby_vision = vec![named];
            build_spec(
                from_ref(&info),
                "in.mkv".into(),
                Some("out.mkv".into()),
                &opts,
            )
        };

        // each family is refused for an output of the other codec
        assert!(built(None, "10.1").is_err());
        assert!(built(Some(&hevc_at_22()), "10.4").is_err());
        assert!(built(Some(&svt_av1_encode()), "8.1").is_err());
        assert!(built(Some(&svt_av1_encode()), "8.1-mapped").is_err());
        for both in ["none", "mel"] {
            assert!(built(Some(&svt_av1_encode()), both).is_ok(), "{both}");
        }

        // the track's own RPUs come out as 10.1 in AV1, so 10.1 keeps them
        let mut context = plan_context(&info);
        let resolved = |mut spec: RemuxSpec, context: &PlanContext| {
            resolve_named_targets(&mut spec, &context.sources, &context.files);
            spec
        };
        let target = |spec: &RemuxSpec| {
            let set = spec.transform(video).and_then(Intents::video);
            set.and_then(|set| Some(set.dolby_vision.as_ref()?.target))
        };
        let spec = resolved(built(Some(&svt_av1_encode()), "10.1").unwrap(), &context);
        assert_eq!(spec.validate(&context), Ok(()));
        assert_eq!(target(&spec), Some(DvTarget::Keep));

        // so do the RPUs of a profile 8 file, once it is read
        let mut opts = remux_opts();
        opts.encode.encode = vec![(video, Encode::Video(svt_av1_encode()))];
        opts.dolby_vision.dv_rpu = vec![(video, "other.rpu.bin".into())];
        opts.dolby_vision.dolby_vision = vec![parse_dolby_vision("0:10.1").unwrap()];
        let output = Some("out.mkv".into());
        let spec = build_spec(from_ref(&info), "in.mkv".into(), output, &opts).unwrap();
        let first = info.video(0).and_then(|video| video.rpu).unwrap();
        let read = Ok(HdrMetadataFile::Rpu { count: 10, first });
        context.files.insert("other.rpu.bin".into(), read);
        assert_eq!(target(&resolved(spec, &context)), Some(DvTarget::Keep));
    }

    /// The remux of the AV1 `green-mile` with `opts`, its targets resolved
    fn av1_spec(opts: &RemuxOpts) -> RemuxSpec {
        let av1 = green_mile_in_av1();
        let output = Some("out.mkv".into());
        let mut spec = build_spec(from_ref(&av1), "in.mkv".into(), output, opts).unwrap();
        let context = plan_context(&av1);
        resolve_named_targets(&mut spec, &context.sources, &context.files);

        spec
    }

    #[test]
    fn dry_run_renders_a_metadata_change_of_an_av1_track() {
        let av1 = green_mile_in_av1();
        let video = TrackRef::input(0);
        let mut opts = remux_opts();
        opts.dolby_vision.dv_active_area = vec![(video, [0, 0, 276, 276])];
        opts.dolby_vision.drop_hdr10plus = vec![video];

        let spec = av1_spec(&opts);
        assert_eq!(spec.validate(&plan_context(&av1)), Ok(()));
        let rendered = render_plan(
            &spec,
            &plan(&spec, &plan_context(&av1)),
            &[],
            &Theme::plain(),
        );
        insta::assert_snapshot!("dry-run-green-mile-av1-metadata-change", rendered);

        // the step that converts the track moves a synced track too
        opts.sync = vec![(TrackRef::input(1), shift(250))];
        let spec = av1_spec(&opts);
        assert_eq!(spec.validate(&plan_context(&av1)), Ok(()));
        let rendered = render_plan(
            &spec,
            &plan(&spec, &plan_context(&av1)),
            &[],
            &Theme::plain(),
        );
        insta::assert_snapshot!("dry-run-green-mile-av1-metadata-change-sync", rendered);
    }

    #[test]
    fn dry_run_renders_a_measurement_of_an_av1_track() {
        let av1 = green_mile_in_av1();
        let mut opts = remux_opts();
        opts.dolby_vision.measure_hdr10plus = vec![TrackRef::input(0)];

        let spec = av1_spec(&opts);
        assert_eq!(spec.validate(&plan_context(&av1)), Ok(()));
        let rendered = render_plan(
            &spec,
            &plan(&spec, &plan_context(&av1)),
            &[],
            &Theme::plain(),
        );
        insta::assert_snapshot!("dry-run-green-mile-av1-measure", rendered);

        // the step that converts the track moves a synced track too
        opts.sync = vec![(TrackRef::input(1), shift(250))];
        let spec = av1_spec(&opts);
        assert_eq!(spec.validate(&plan_context(&av1)), Ok(()));
        let rendered = render_plan(
            &spec,
            &plan(&spec, &plan_context(&av1)),
            &[],
            &Theme::plain(),
        );
        insta::assert_snapshot!("dry-run-green-mile-av1-measure-sync", rendered);
    }

    #[test]
    fn dry_run_renders_an_encode_of_an_av1_track() {
        let av1 = green_mile_in_av1();
        let video = TrackRef::input(0);
        // the track's own RPUs come out of HEVC as 8.1, so 8.1 keeps them
        let encodes = [
            (hevc_at_22(), Some("0:8.1"), "hevc"),
            (svt_av1_encode(), None, "av1"),
        ];
        for (encode, target, codec) in encodes {
            for (route, synced) in [("", false), ("-sync", true)] {
                let mut opts = remux_opts();
                opts.encode.encode = vec![(video, Encode::Video(encode.clone()))];
                opts.dolby_vision.dolby_vision =
                    Vec::from_iter(target.map(|target| parse_dolby_vision(target).unwrap()));
                opts.dolby_vision.dv_active_area = vec![(video, [0, 0, 276, 276])];
                if synced {
                    opts.sync = vec![(TrackRef::input(1), shift(250))];
                }

                let spec = av1_spec(&opts);
                assert_eq!(spec.validate(&plan_context(&av1)), Ok(()), "{codec}{route}");
                let set = spec.transform(video).and_then(Intents::video);
                let dolby_vision = set.and_then(|set| set.dolby_vision.as_ref());
                assert_eq!(dolby_vision.map(|dv| dv.target), Some(DvTarget::Keep));
                let plan = plan(&spec, &plan_context(&av1));
                let rendered = render_plan(&spec, &plan, &[], &Theme::plain());
                let snapshot = format!("dry-run-green-mile-av1-encode-{codec}{route}");
                insta::assert_snapshot!(snapshot, rendered);
            }
        }
    }

    #[test]
    fn an_av1_track_takes_the_targets_of_av1() {
        let av1 = green_mile_in_av1();
        let video = TrackRef::input(0);
        let with_target = |name: &str| {
            let mut opts = remux_opts();
            opts.dolby_vision.dolby_vision = vec![parse_dolby_vision(name).unwrap()];
            opts
        };
        let built = |name: &str| {
            let output = Some("out.mkv".into());
            build_spec(from_ref(&av1), "in.mkv".into(), output, &with_target(name))
        };

        // the track stays AV1, so the names of HEVC are refused
        assert!(built("0:8.1").is_err());
        assert_eq!(
            av1_spec(&with_target("0:none")).validate(&plan_context(&av1)),
            Ok(())
        );
        // its RPUs come out as 10.1 already
        let already = SpecError::DolbyVisionAlready81 {
            track: video,
            kept: KeptRpus {
                profile: DvProfile::P10 { compat_id: 1 },
                mapped: false,
            },
        };
        let spec = av1_spec(&with_target("0:10.1"));
        assert_eq!(plan(&spec, &plan_context(&av1)).errors, [already]);
    }

    #[test]
    fn dry_run_renders_a_metadata_change_of_an_av1_track_kept_and_extracted() {
        // the mux converts the track, and writes its IVF from the
        // converted frames
        let av1 = green_mile_in_av1();
        let video = TrackRef::input(0);
        let mut opts = remux_opts();
        opts.dolby_vision.dv_active_area = vec![(video, [0, 0, 276, 276])];
        opts.extract = vec![(ExtractRef::Track(video), Some("video.ivf".into()))];

        let spec = av1_spec(&opts);
        assert_eq!(spec.validate(&plan_context(&av1)), Ok(()));
        let rendered = render_plan(
            &spec,
            &plan(&spec, &plan_context(&av1)),
            &[],
            &Theme::plain(),
        );
        insta::assert_snapshot!("dry-run-green-mile-av1-metadata-change-extract", rendered);
    }

    #[test]
    fn dry_run_renders_an_ivf_file_muxed_and_converted() {
        // an IVF file names no codec id and holds no record. remuxkit's
        // muxer converts the track as it reads the file, where the probe
        // read a sequence header in its first frame
        let mut ivf = green_mile_in_ivf();
        if let Track::Video(video) = &mut ivf.tracks[0] {
            video.coded = Some(CodedHeaders::default());
        }
        let mut opts = remux_opts();
        opts.dolby_vision.drop_hdr10plus = vec![TrackRef::input(0)];

        let output = Some("out.mkv".into());
        let spec = build_spec(from_ref(&ivf), "in.ivf".into(), output, &opts).unwrap();
        assert_eq!(spec.validate(&plan_context(&ivf)), Ok(()));
        let rendered = render_plan(
            &spec,
            &plan(&spec, &plan_context(&ivf)),
            &[],
            &Theme::plain(),
        );
        insta::assert_snapshot!("dry-run-green-mile-av1-ivf-muxed-and-converted", rendered);
    }

    #[test]
    fn dry_run_renders_a_plain_remux_of_an_ivf_file() {
        // remuxkit's muxer reads the file itself, where the probe read a
        // sequence header in its first frame
        let mut ivf = green_mile_in_ivf();
        if let Track::Video(video) = &mut ivf.tracks[0] {
            video.coded = Some(CodedHeaders::default());
        }
        let output = Some("out.mkv".into());
        let spec = build_spec(from_ref(&ivf), "in.ivf".into(), output, &remux_opts()).unwrap();
        assert_eq!(spec.validate(&plan_context(&ivf)), Ok(()));
        let rendered = render_plan(
            &spec,
            &plan(&spec, &plan_context(&ivf)),
            &[],
            &Theme::plain(),
        );
        insta::assert_snapshot!("dry-run-green-mile-av1-ivf-muxed-alone", rendered);
    }

    #[test]
    fn a_track_without_a_record_named_the_profile_of_its_rpus_gains_the_record() {
        // the AV1 and the HEVC `green-mile`, with RPUs and no record
        let unrecorded = |mut probe: MediaInfo, number| {
            let Track::Video(video) = &mut probe.tracks[0] else {
                unreachable!("track 0 is the video");
            };
            (video.hdr, video.dovi) = (HdrFormat::DolbyVision(DvProfile::Other(number)), None);
            probe
        };
        let sources = [
            (unrecorded(green_mile_in_av1(), 10), "0:10.1", "av1"),
            (unrecorded(fixture("green-mile"), 8), "0:8.1", "hevc"),
        ];
        for (probe, target, codec) in sources {
            let mut opts = remux_opts();
            opts.dolby_vision.dolby_vision = vec![parse_dolby_vision(target).unwrap()];
            let output = Some("out.mkv".into());
            let mut spec = build_spec(from_ref(&probe), "in.mkv".into(), output, &opts).unwrap();
            let context = plan_context(&probe);
            resolve_named_targets(&mut spec, &context.sources, &context.files);

            // the RPUs are kept, and the pass writes their record
            let set = spec.transform(TrackRef::input(0)).and_then(Intents::video);
            let dolby_vision = set.and_then(|set| set.dolby_vision.as_ref());
            assert_eq!(
                dolby_vision.map(|dv| dv.target),
                Some(DvTarget::Keep),
                "{codec}"
            );
            let planned = plan(&spec, &context);
            assert_eq!(planned.errors, [], "{codec}");
            let rendered = render_plan(&spec, &planned, &[], &Theme::plain());
            let snapshot = format!("dry-run-green-mile-unrecorded-{codec}-recorded");
            insta::assert_snapshot!(snapshot, rendered);
        }
    }

    #[test]
    fn dry_run_renders_a_p10_0_track_refused_another_profile_and_removed() {
        let p10_0 = green_mile_in_p10_0();
        let video = TrackRef::input(0);
        let with_target = |name: &str| {
            let mut opts = remux_opts();
            opts.dolby_vision.dolby_vision = vec![parse_dolby_vision(name).unwrap()];
            let output = Some("out.mkv".into());
            let mut spec = build_spec(from_ref(&p10_0), "in.mkv".into(), output, &opts).unwrap();
            let context = plan_context(&p10_0);
            resolve_named_targets(&mut spec, &context.sources, &context.files);
            spec
        };

        // its RPUs at 10.1 would read the IPT picture as YCbCr
        let spec = with_target("0:10.1");
        let converted = plan(&spec, &plan_context(&p10_0));
        let refused = SpecError::IptPictureNeedsProfile5 {
            track: video,
            picture: DvProfile::P10 { compat_id: 0 },
            rpus: 8,
        };
        assert_eq!(converted.errors, [refused]);
        let rendered = render_plan(&spec, &converted, &[], &Theme::plain());
        insta::assert_snapshot!("dry-run-green-mile-p10-0-converted", rendered);

        // removed, the picture shows in wrong colours, which a warning says
        let spec = with_target("0:none");
        let removed = plan(&spec, &plan_context(&p10_0));
        assert_eq!(removed.errors, []);
        let rendered = render_plan(&spec, &removed, &[], &Theme::plain());
        insta::assert_snapshot!("dry-run-green-mile-p10-0-removed", rendered);
    }

    #[test]
    fn dry_run_renders_a_dolby_vision_av1_track_removed_for_webm() {
        for (mut probe, profile) in [
            (green_mile_in_av1(), "p10-1"),
            (green_mile_in_p10_0(), "p10-0"),
        ] {
            // the video alone, which WebM takes
            probe.tracks.truncate(1);
            let with_opts = |opts: &RemuxOpts| {
                let output = Some("out.webm".into());
                build_spec(from_ref(&probe), "in.mkv".into(), output, opts).unwrap()
            };

            // a WebM file would keep the RPUs in the frames, without the
            // record a player needs to apply them
            let spec = with_opts(&remux_opts());
            let kept = plan(&spec, &plan_context(&probe));
            let refused = SpecError::DolbyVisionInWebm {
                track: TrackRef::input(0),
            };
            assert_eq!(kept.errors, [refused], "{profile}");

            // removed, a P10.0 picture shows in wrong colours, which a
            // warning says
            let mut opts = remux_opts();
            opts.dolby_vision.dolby_vision = vec![parse_dolby_vision("0:none").unwrap()];
            let spec = with_opts(&opts);
            let removed = plan(&spec, &plan_context(&probe));
            assert_eq!(removed.errors, [], "{profile}");
            let rendered = render_plan(&spec, &removed, &[], &Theme::plain());
            let snapshot = format!("dry-run-green-mile-{profile}-removed-for-webm");
            insta::assert_snapshot!(snapshot, rendered);
        }
    }

    #[test]
    fn an_edit_cli_option_needs_no_target() {
        // without --dolby-vision the profile stays and the edit applies
        let info = fixture("green-mile");
        let mut opts = remux_opts();
        opts.dolby_vision.dv_crop = vec![TrackRef::input(0)];

        let spec = build_spec(
            from_ref(&info),
            "in.mkv".into(),
            Some("out.mkv".into()),
            &opts,
        )
        .unwrap();
        assert_eq!(spec.validate(&plan_context(&info)), Ok(()));
        let dolby_vision = spec
            .transform(TrackRef::input(0))
            .and_then(Intents::video)
            .and_then(|v| v.dolby_vision.clone());
        assert_eq!(
            dolby_vision,
            Some(DolbyVision {
                target: DvTarget::Keep,
                active_area: Some(ActiveArea::Crop),
                ..DolbyVision::default()
            })
        );
    }

    fn shift(shift_ms: i64) -> TrackSync {
        TrackSync {
            shift_ms,
            stretch: None,
        }
    }

    #[test]
    fn dry_run_renders_a_sync() {
        // PGS subtitles: the mux syncs a bitmap track as it does text
        let info = fixture("green-mile");
        let mut opts = remux_opts();
        let stretched = TrackSync {
            shift_ms: -1500,
            stretch: Some("25/23.976".parse().unwrap()),
        };
        opts.sync = vec![
            (TrackRef::input(4), shift(250)),
            (TrackRef::input(5), stretched),
        ];

        let spec = build_spec(
            from_ref(&info),
            "in.mkv".into(),
            Some("out.mkv".into()),
            &opts,
        )
        .unwrap();
        assert_eq!(spec.validate(&plan_context(&info)), Ok(()));
        let synced: Vec<_> = spec
            .transforms
            .iter()
            .map(|t| (t.track, t.intents.sync()))
            .collect();
        assert_eq!(
            synced,
            [
                (TrackRef::input(4), Some(shift(250))),
                (TrackRef::input(5), Some(stretched)),
            ]
        );

        let rendered = render_plan(
            &spec,
            &plan(&spec, &plan_context(&info)),
            &[],
            &Theme::plain(),
        );
        insta::assert_snapshot!("dry-run-green-mile-sync", rendered);
    }

    #[test]
    fn an_audio_track_is_synced_by_a_shift_alone() {
        let info = fixture("green-mile");
        let plan_of = |sync: TrackSync| {
            let mut opts = remux_opts();
            opts.sync = vec![(TrackRef::input(1), sync)];
            let spec = build_spec(
                from_ref(&info),
                "in.mkv".into(),
                Some("out.mkv".into()),
                &opts,
            )
            .unwrap();
            let rendered = render_plan(
                &spec,
                &plan(&spec, &plan_context(&info)),
                &[],
                &Theme::plain(),
            );
            (spec, rendered)
        };

        let (spec, rendered) = plan_of(shift(-80));
        assert_eq!(spec.validate(&plan_context(&info)), Ok(()));
        assert_eq!(
            spec.transform(TrackRef::input(1)),
            Some(&Intents::of(TrackKind::Audio).with_sync(Some(shift(-80))))
        );
        assert!(
            rendered.contains("audio #1 sync: -80 ms"),
            "got: {rendered}"
        );

        let (_, rendered) = plan_of(TrackSync {
            shift_ms: -80,
            stretch: Some("25/23.976".parse().unwrap()),
        });
        assert!(
            rendered.contains(
                "Cannot run:\n  ! track 1: audio can only be shifted; a stretch changes its timestamps but not the speed of its sound"
            ),
            "got: {rendered}"
        );
    }

    #[test]
    fn a_sync_that_moves_nothing_cannot_run() {
        let info = fixture("green-mile");
        let mut opts = remux_opts();
        opts.sync = vec![(TrackRef::input(4), shift(0))];

        let spec = build_spec(
            from_ref(&info),
            "in.mkv".into(),
            Some("out.mkv".into()),
            &opts,
        )
        .unwrap();
        let out = render_plan(
            &spec,
            &plan(&spec, &plan_context(&info)),
            &[],
            &Theme::plain(),
        );
        assert!(
            out.contains(
                "Cannot run:\n  ! track 4: the sync is 0 ms with no stretch, so it moves nothing"
            ),
            "got: {out}"
        );
    }

    #[test]
    fn a_sync_names_a_kept_audio_or_subtitle_track_once() {
        let info = fixture("green-mile");
        let error = |sync: Vec<(TrackRef, TrackSync)>, keep: Option<Vec<TrackRef>>| {
            let mut opts = remux_opts();
            opts.sync = sync;
            opts.keep = keep;
            build_spec(
                from_ref(&info),
                "in.mkv".into(),
                Some("out.mkv".into()),
                &opts,
            )
            .unwrap_err()
            .to_string()
        };
        let input = TrackRef::input;

        assert_eq!(
            error(vec![(input(0), shift(250))], None),
            "--sync: track 0 is video; only audio and subtitle tracks are synced"
        );
        assert_eq!(
            error(vec![(input(99), shift(250))], None),
            "--sync: track 99 does not exist"
        );
        assert_eq!(
            error(vec![(TrackRef::new(1, 0), shift(250))], None),
            "--sync: track A0 does not exist"
        );
        assert_eq!(
            error(vec![(input(4), shift(250)), (input(4), shift(-250))], None),
            "--sync: track 4 is listed twice"
        );
        assert_eq!(
            error(
                vec![(input(5), shift(250))],
                Some([0, 1, 4].map(input).to_vec())
            ),
            "--sync: track 5 is not among the kept tracks"
        );
    }

    fn encode(codec: AudioCodec, bitrate_kbps: Option<u32>) -> Encode {
        Encode::Audio(AudioEncode {
            codec,
            bitrate_kbps,
            downmix: None,
        })
    }

    #[test]
    fn dry_run_renders_an_encode() {
        let info = fixture("green-mile");
        let mut opts = remux_opts();
        opts.encode.encode = vec![
            (TrackRef::input(1), encode(AudioCodec::Flac, None)),
            (TrackRef::input(2), encode(AudioCodec::Opus, Some(256))),
            (TrackRef::input(3), encode(AudioCodec::Aac, Some(128))),
        ];
        opts.encode.downmix = vec![(TrackRef::input(2), Downmix::Stereo)];
        opts.sync = vec![(TrackRef::input(2), shift(-80))];
        opts.extract = vec![(ExtractRef::Track(TrackRef::input(3)), None)];

        let spec = build_spec(
            from_ref(&info),
            "in.mkv".into(),
            Some("out.mkv".into()),
            &opts,
        )
        .unwrap();
        assert_eq!(spec.validate(&plan_context(&info)), Ok(()));
        assert_eq!(
            spec.transform(TrackRef::input(2)),
            Some(&Intents::Audio(AudioIntents {
                sync: Some(shift(-80)),
                encode: Some(AudioEncode {
                    codec: AudioCodec::Opus,
                    bitrate_kbps: Some(256),
                    downmix: Some(Downmix::Stereo),
                }),
            })),
            "the encode, its downmix and the sync are one transform"
        );
        assert_eq!(spec.transforms.len(), 3);

        let rendered = render_plan(
            &spec,
            &plan(&spec, &plan_context(&info)),
            &[],
            &Theme::plain(),
        );
        insta::assert_snapshot!("dry-run-green-mile-encode", rendered);
    }

    #[test]
    fn an_encode_is_named_once_and_a_downmix_needs_one() {
        let info = fixture("green-mile");
        let error = |opts: &RemuxOpts| {
            build_spec(
                from_ref(&info),
                "in.mkv".into(),
                Some("out.mkv".into()),
                opts,
            )
            .unwrap_err()
            .to_string()
        };
        let flac = (TrackRef::input(1), encode(AudioCodec::Flac, None));

        let mut opts = remux_opts();
        opts.encode.encode = vec![flac.clone(), flac.clone()];
        assert_eq!(error(&opts), "--encode: track 1 is listed twice");

        // a video encode and an audio encode of one track are two encodes
        let video = TrackRef::input(0);
        opts.encode.encode = vec![
            (video, Encode::Video(svt_av1_encode())),
            (video, encode(AudioCodec::Flac, None)),
        ];
        assert_eq!(error(&opts), "--encode: track 0 is listed twice");

        opts.encode.encode = vec![flac];
        opts.encode.downmix = vec![(TrackRef::input(2), Downmix::Stereo)];
        assert_eq!(error(&opts), "--downmix: track 2 has no --encode");
    }

    fn svt_av1_encode() -> VideoEncode {
        VideoEncode {
            codec: VideoCodec::Av1,
            encoder: VideoEncoder::Cpu,
            settings: EncoderSettings::simple(28, Some(Preset::SvtAv1(6))),
            crop: None,
            scale: None,
            fel: None,
        }
    }

    #[test]
    fn dry_run_renders_a_video_encode_with_the_track_s_other_cli_options() {
        let info = fixture("transformers");
        let video = TrackRef::input(0);
        let x265 = VideoEncode {
            codec: VideoCodec::Hevc,
            encoder: VideoEncoder::Cpu,
            settings: EncoderSettings::simple(18, Some(Preset::X265(X265Preset::Slow))),
            crop: None,
            scale: None,
            fel: None,
        };
        let crop = PictureCrop {
            left: 0,
            right: 0,
            top: 280,
            bottom: 280,
        };
        let scale = ScaleToFit {
            width: 1920,
            height: 1080,
        };
        let mut opts = remux_opts();
        opts.encode.encode = vec![(video, Encode::Video(x265.clone()))];
        opts.encode.crop = vec![(video, Crop::Offsets(crop))];
        opts.encode.scale = vec![(video, scale)];
        opts.dolby_vision.dolby_vision = vec![parse_dolby_vision("0:8.1").unwrap()];

        let spec = build_spec(
            from_ref(&info),
            "in.mkv".into(),
            Some("out.mkv".into()),
            &opts,
        )
        .unwrap();
        assert_eq!(spec.validate(&plan_context(&info)), Ok(()));
        assert_eq!(
            spec.transforms,
            [TrackTransform {
                track: video,
                intents: Intents::Video(VideoIntents {
                    dolby_vision: Some(DolbyVision {
                        target: DvTarget::Profile81,
                        ..DolbyVision::default()
                    }),
                    hdr10plus: None,
                    encode: Some(VideoEncode {
                        crop: Some(crop),
                        scale: Some(scale),
                        ..x265
                    }),
                }),
            }],
            "the encode, its crop, its scale and the conversion are one transform"
        );

        let rendered = render_plan(
            &spec,
            &plan(&spec, &plan_context(&info)),
            &[],
            &Theme::plain(),
        );
        insta::assert_snapshot!("dry-run-transformers-video-encode", rendered);
    }

    /// The transformers fixture with the NAL units of its enhancement layer
    /// beside its first RPU. The fixture records that RPU without them
    fn transformers_with_el_units() -> MediaInfo {
        let mut info = fixture("transformers");
        let Track::Video(probed) = &mut info.tracks[0] else {
            unreachable!("track 0 is the video");
        };
        probed.rpu.as_mut().unwrap().el_units = true;

        info
    }

    #[test]
    fn dry_run_renders_an_encode_that_bakes_the_fel() {
        let info = transformers_with_el_units();
        let video = TrackRef::input(0);
        let x265 = VideoEncode {
            codec: VideoCodec::Hevc,
            encoder: VideoEncoder::Cpu,
            settings: EncoderSettings::simple(18, Some(Preset::X265(X265Preset::Slow))),
            crop: None,
            scale: None,
            fel: None,
        };
        let mut opts = remux_opts();
        opts.encode.encode = vec![(video, Encode::Video(x265.clone()))];
        opts.encode.fel = vec![(video, FelUse::Composed)];
        opts.dolby_vision.dolby_vision = vec![parse_dolby_vision("0:8.1").unwrap()];

        let spec = build_spec(
            from_ref(&info),
            "in.mkv".into(),
            Some("out.mkv".into()),
            &opts,
        )
        .unwrap();
        assert_eq!(spec.validate(&plan_context(&info)), Ok(()));
        assert_eq!(
            spec.transforms[0].intents.video_encode(),
            Some(VideoEncode {
                fel: Some(FelUse::Composed),
                ..x265
            })
        );

        let rendered = render_plan(
            &spec,
            &plan(&spec, &plan_context(&info)),
            &[],
            &Theme::plain(),
        );
        insta::assert_snapshot!("dry-run-transformers-baked", rendered);
    }

    /// `--encode 0:hevc,22` as it is parsed: on the CPU, without a preset
    fn hevc_at_22() -> VideoEncode {
        VideoEncode {
            codec: VideoCodec::Hevc,
            encoder: VideoEncoder::Cpu,
            settings: EncoderSettings::simple(22, None),
            crop: None,
            scale: None,
            fel: None,
        }
    }

    #[test]
    fn an_encoder_takes_the_tracks_encode_and_fills_a_missing_preset() {
        let info = fixture("green-mile");
        let video = TrackRef::input(0);
        let mut opts = remux_opts();
        opts.encode.encode = vec![(video, Encode::Video(hevc_at_22()))];
        let encoder_and_preset = |opts: &RemuxOpts| {
            let spec = build_spec(
                from_ref(&info),
                "in.mkv".into(),
                Some("out.mkv".into()),
                opts,
            )
            .unwrap();
            let encode = spec.transforms[0].intents.video_encode().unwrap();
            (encode.encoder, encode.settings.preset())
        };

        let slow = Some(Preset::X265(X265Preset::Slow));
        assert_eq!(encoder_and_preset(&opts), (VideoEncoder::Cpu, slow));
        opts.encode.encoder = vec![(video, VideoEncoder::Nvenc)];
        let p7 = Some(Preset::Nvenc(NvencPreset::P7));
        assert_eq!(encoder_and_preset(&opts), (VideoEncoder::Nvenc, p7));
        // AMF takes no preset
        opts.encode.encoder = vec![(video, VideoEncoder::Amf)];
        assert_eq!(encoder_and_preset(&opts), (VideoEncoder::Amf, None));
        // a preset given stays, for validate to judge
        let slower = Some(Preset::X265(X265Preset::Slower));
        let given = VideoEncode {
            settings: EncoderSettings::simple(22, slower),
            ..hevc_at_22()
        };
        opts.encode.encode = vec![(video, Encode::Video(given))];
        assert_eq!(encoder_and_preset(&opts), (VideoEncoder::Amf, slower));
    }

    #[test]
    fn a_level_of_parallelism_goes_into_the_tracks_encode() {
        let info = fixture("green-mile");
        let video = TrackRef::input(0);
        let mut opts = remux_opts();
        opts.encode.encode = vec![(video, Encode::Video(svt_av1_encode()))];
        let parallelism = |opts: &RemuxOpts| {
            let spec = build_spec(
                from_ref(&info),
                "in.mkv".into(),
                Some("out.mkv".into()),
                opts,
            )
            .unwrap();
            spec.transforms[0]
                .intents
                .video_encode()
                .unwrap()
                .settings
                .parallelism()
        };

        assert_eq!(parallelism(&opts), None, "SVT-AV1 picks its own");
        opts.encode.parallelism = vec![(video, 3)];
        assert_eq!(parallelism(&opts), Some(3));
    }

    /// `--encode 0:hevc` as it is parsed: on the CPU, its parameters left to
    /// the track's `--encoder-params`
    fn hevc_of_a_line() -> VideoEncode {
        VideoEncode {
            settings: EncoderSettings::expert(EncoderParameters::default()),
            ..hevc_at_22()
        }
    }

    #[test]
    fn a_line_of_parameters_goes_into_the_tracks_encode_in_place_of_a_quality() {
        let info = fixture("green-mile");
        let video = TrackRef::input(0);
        let mut opts = remux_opts();
        opts.encode.encode = vec![(video, Encode::Video(hevc_of_a_line()))];
        let spec_of = |opts: &RemuxOpts| {
            build_spec(
                from_ref(&info),
                "in.mkv".into(),
                Some("out.mkv".into()),
                opts,
            )
            .unwrap()
        };
        let line_of = |spec: &RemuxSpec| {
            let encode = spec.transforms[0].intents.video_encode().unwrap();
            (encode.encoder, encode.expert_line())
        };

        // x265 reads a line of its own program's options
        let own_options = "--preset slower --crf 17 --no-sao";
        opts.encode.encoder_params = vec![(video, own_options.to_owned())];
        let spec = spec_of(&opts);
        assert_eq!(spec.validate(&plan_context(&info)), Ok(()));
        assert_eq!(
            line_of(&spec),
            (VideoEncoder::Cpu, Some(own_options.to_owned()))
        );
        let rendered = render_plan(
            &spec,
            &plan(&spec, &plan_context(&info)),
            &[],
            &Theme::plain(),
        );
        let change = format!("  video #0 encode: hevc → hevc · {own_options}\n");
        assert!(rendered.contains(&change), "{rendered}");

        // and the same parameters joined by colons
        opts.encode.encoder_params = vec![(video, "preset=slower:crf=17:no-sao".to_owned())];
        assert_eq!(
            line_of(&spec_of(&opts)),
            (VideoEncoder::Cpu, Some(own_options.to_owned()))
        );

        // a GPU encoder's line is ffmpeg's options
        let ffmpeg_options = "-preset p7 -rc vbr -cq 22";
        opts.encode.encoder = vec![(video, VideoEncoder::Nvenc)];
        opts.encode.encoder_params = vec![(video, ffmpeg_options.to_owned())];
        assert_eq!(
            line_of(&spec_of(&opts)),
            (VideoEncoder::Nvenc, Some(ffmpeg_options.to_owned()))
        );

        // the line is read by the table of the track's encoder. NVENC's
        // `aud` takes a value. x265's is a switch, and would leave the 1
        // behind as a parameter of its own
        opts.encode.encoder_params = vec![(video, "--aud 1".to_owned())];
        assert_eq!(
            line_of(&spec_of(&opts)),
            (VideoEncoder::Nvenc, Some("-aud 1".to_owned()))
        );
    }

    #[test]
    fn a_video_encode_takes_a_quality_or_a_line_of_parameters_and_not_both() {
        let info = fixture("green-mile");
        let video = TrackRef::input(0);
        let refusal = |opts: &RemuxOpts| {
            let spec = build_spec(
                from_ref(&info),
                "in.mkv".into(),
                Some("out.mkv".into()),
                opts,
            );
            spec.unwrap_err().to_string()
        };
        let line = |text: &str| vec![(video, text.to_owned())];

        let mut opts = remux_opts();
        opts.encode.encode = vec![(video, Encode::Video(hevc_of_a_line()))];
        assert_eq!(
            refusal(&opts),
            "--encode: track 0 has no quality. A video track takes ID:hevc,QUALITY or \
             ID:hevc,QUALITY,PRESET, or its encoder's parameters with --encoder-params or \
             --encoder-set"
        );

        opts.encode.encoder_params = line("--crf 17");
        opts.encode.parallelism = vec![(video, 3)];
        assert_eq!(
            refusal(&opts),
            "--parallelism: track 0 has --encoder-params, whose line holds every parameter of \
             the encoder"
        );
        opts.encode.parallelism.clear();

        // a line that does not read
        opts.encode.encoder_params = line("--preset slow --crf");
        assert_eq!(
            refusal(&opts),
            "--encoder-params: track 0: \"crf\" needs a value after it"
        );
        opts.encode.encoder_params = line("--crf 17 --zones '0,9,q=30 --no-sao");
        assert_eq!(
            refusal(&opts),
            "--encoder-params: track 0: a quote is never closed"
        );

        opts.encode.encoder_params = [line("--crf 17"), line("--crf 18")].concat();
        assert_eq!(refusal(&opts), "--encoder-params: track 0 is listed twice");

        // a second --encode is named as that, whatever the two hold
        opts.encode.encoder_params = line("--crf 17");
        let twice = [hevc_of_a_line(), hevc_at_22()].map(|encode| (video, Encode::Video(encode)));
        opts.encode.encode = twice.to_vec();
        assert_eq!(refusal(&opts), "--encode: track 0 is listed twice");

        opts.encode.encode = vec![(video, Encode::Video(hevc_at_22()))];
        opts.encode.encoder_params = line("--crf 17");
        assert_eq!(
            refusal(&opts),
            "--encoder-params: track 0 has a quality in its --encode. The line holds the quality \
             and the preset, so the --encode names the codec alone: --encode 0:hevc"
        );

        opts.encode.encode.clear();
        assert_eq!(refusal(&opts), "--encoder-params: track 0 has no --encode");

        let audio = TrackRef::input(1);
        opts.encode.encode = vec![(audio, encode(AudioCodec::Opus, Some(256)))];
        opts.encode.encoder_params = vec![(audio, "--crf 17".to_owned())];
        assert_eq!(
            refusal(&opts),
            "--encoder-params: track 1 has an audio --encode"
        );
    }

    #[test]
    fn a_line_or_a_set_for_an_encoder_without_the_codec_is_left_to_validate() {
        let info = fixture("green-mile");
        let video = TrackRef::input(0);
        let av1 = VideoEncode {
            codec: VideoCodec::Av1,
            ..hevc_of_a_line()
        };
        let mut opts = remux_opts();
        opts.encode.encode = vec![(video, Encode::Video(av1))];
        opts.encode.encoder = vec![(video, VideoEncoder::Amf)];
        let errors_of = |opts: &RemuxOpts| {
            let spec = build_spec(
                from_ref(&info),
                "in.mkv".into(),
                Some("out.mkv".into()),
                opts,
            );
            let errors = spec.unwrap().validate(&plan_context(&info)).unwrap_err();

            errors.iter().map(ToString::to_string).collect::<Vec<_>>()
        };

        opts.encode.encoder_params = vec![(video, "-qp_i 20".to_owned())];
        assert_eq!(errors_of(&opts), ["track 0: AMF does not encode AV1 here"]);

        opts.encode.encoder_params.clear();
        opts.encode.encoder_set = vec![(video, "film".to_owned())];
        assert_eq!(errors_of(&opts), ["track 0: AMF does not encode AV1 here"]);
    }

    /// The sets `film` and `anime` of x265, and the set `film` of NVENC's
    /// HEVC encoder
    fn saved_sets() -> SavedSets {
        let set = |name: &str, encoder: VideoEncoder, line: &str| {
            let table = table_of(VideoCodec::Hevc, encoder).unwrap();
            let parameters = read_line(table, line).unwrap();

            SavedSet::new(name, table, parameters).unwrap()
        };
        let mut sets = SavedSets::default();
        sets.save(set("film", VideoEncoder::Cpu, "--preset slower --crf 17"));
        sets.save(set("anime", VideoEncoder::Cpu, "--crf 19 --no-sao"));
        sets.save(set("film", VideoEncoder::Nvenc, "-preset p7 -cq 22"));

        sets
    }

    #[test]
    fn a_saved_set_of_the_tracks_encoder_gives_the_encode_its_parameters() {
        let info = fixture("green-mile");
        let video = TrackRef::input(0);
        let mut opts = remux_opts();
        opts.encode.saved_sets = saved_sets();
        opts.encode.encode = vec![(video, Encode::Video(hevc_of_a_line()))];
        opts.encode.encoder_set = vec![(video, "film".to_owned())];
        // the encode's line, and the saved set it names
        let encode_of = |opts: &RemuxOpts| {
            let spec = build_spec(
                from_ref(&info),
                "in.mkv".into(),
                Some("out.mkv".into()),
                opts,
            );
            let encode = spec.unwrap().transforms[0].intents.video_encode();
            let encode = encode.unwrap();
            let saved_set = encode.settings.saved_set().map(str::to_owned);

            (encode.expert_line().unwrap(), saved_set)
        };
        let film = Some("film".to_owned());

        let x265 = ("--preset slower --crf 17".to_owned(), film.clone());
        assert_eq!(encode_of(&opts), x265);

        // each encoder has its own set of a name
        opts.encode.encoder = vec![(video, VideoEncoder::Nvenc)];
        assert_eq!(encode_of(&opts), ("-preset p7 -cq 22".to_owned(), film));

        // a line of parameters names no set, though a set holds the same
        opts.encode.encoder = Vec::new();
        opts.encode.encoder_set = Vec::new();
        opts.encode.encoder_params = vec![(video, "--preset slower --crf 17".to_owned())];
        assert_eq!(encode_of(&opts), (x265.0, None));
    }

    #[test]
    fn a_saved_set_is_refused_where_a_line_of_parameters_is_and_when_it_is_not_there() {
        let info = fixture("green-mile");
        let video = TrackRef::input(0);
        let refusal = |opts: &RemuxOpts| {
            let spec = build_spec(
                from_ref(&info),
                "in.mkv".into(),
                Some("out.mkv".into()),
                opts,
            );
            spec.unwrap_err().to_string()
        };
        let named = |name: &str| vec![(video, name.to_owned())];
        let mut opts = remux_opts();
        opts.encode.saved_sets = saved_sets();
        opts.encode.encode = vec![(video, Encode::Video(hevc_of_a_line()))];

        opts.encode.encoder_set = named("grain");
        assert_eq!(
            refusal(&opts),
            "--encoder-set: track 0: x265 has no saved set \"grain\". Its sets are \"film\", \
             \"anime\""
        );

        // a set of another encoder is no set of the track's
        opts.encode.encoder_set = named("anime");
        opts.encode.encoder = vec![(video, VideoEncoder::Amf)];
        assert_eq!(
            refusal(&opts),
            "--encoder-set: track 0: AMF for HEVC has no saved sets"
        );
        opts.encode.encoder.clear();

        opts.encode.encoder_params = named("--crf 17");
        assert_eq!(
            refusal(&opts),
            "--encoder-set: track 0 has --encoder-params too. A track takes its parameters from \
             one of the two"
        );
        opts.encode.encoder_params.clear();

        opts.encode.parallelism = vec![(video, 3)];
        assert_eq!(
            refusal(&opts),
            "--parallelism: track 0 has --encoder-set, whose set holds every parameter of the \
             encoder"
        );
        opts.encode.parallelism.clear();

        opts.encode.encoder_set = [named("film"), named("anime")].concat();
        assert_eq!(refusal(&opts), "--encoder-set: track 0 is listed twice");

        opts.encode.encoder_set = named("film");
        opts.encode.encode = vec![(video, Encode::Video(hevc_at_22()))];
        assert_eq!(
            refusal(&opts),
            "--encoder-set: track 0 has a quality in its --encode. The set holds the quality and \
             the preset, so the --encode names the codec alone: --encode 0:hevc"
        );

        opts.encode.encode.clear();
        assert_eq!(refusal(&opts), "--encoder-set: track 0 has no --encode");
    }

    #[tokio::test]
    async fn a_video_encode_without_its_settings_is_refused_ahead_of_a_crop_detection() {
        let video = TrackRef::input(0);
        let mut opts = remux_opts();
        opts.encode.encode = vec![(video, Encode::Video(hevc_of_a_line()))];
        opts.encode.crop = vec![(video, Crop::Detect)];

        // the detection never runs, so the tools are not asked for
        let refused = detect_crops(&dev_tools(), &[], &[], &mut opts.encode).await;
        let refused = refused.unwrap_err().to_string();
        assert!(
            refused.starts_with("--encode: track 0 has no quality."),
            "{refused}"
        );
    }

    #[test]
    fn dry_run_reports_a_parameter_the_encoders_table_does_not_have() {
        let info = fixture("green-mile");
        let video = TrackRef::input(0);
        let mut opts = remux_opts();
        opts.encode.encode = vec![(video, Encode::Video(hevc_of_a_line()))];
        opts.encode.encoder_params = vec![(video, "--crf 17 --aq-mod 3".to_owned())];
        let spec = build_spec(
            from_ref(&info),
            "in.mkv".into(),
            Some("out.mkv".into()),
            &opts,
        )
        .unwrap();

        let rendered = render_plan(
            &spec,
            &plan(&spec, &plan_context(&info)),
            &[],
            &Theme::plain(),
        );
        let (_, cannot_run) = rendered.split_once("\nCannot run:\n").expect(&rendered);
        assert!(
            cannot_run.contains(" has no parameter \"aq-mod\"; the nearest is \"aq-mode\"\n"),
            "{rendered}"
        );
    }

    #[test]
    fn dry_run_prints_what_an_encoder_says_of_its_line_and_a_line_it_refuses() {
        let info = fixture("green-mile");
        let video = TrackRef::input(0);
        let mut opts = remux_opts();
        opts.encode.encode = vec![(video, Encode::Video(hevc_of_a_line()))];
        opts.encode.encoder_params = vec![(video, "--crf 17".to_owned())];
        let spec = build_spec(
            from_ref(&info),
            "in.mkv".into(),
            Some("out.mkv".into()),
            &opts,
        )
        .unwrap();
        let planned = plan(&spec, &plan_context(&info));
        let tried = |trial| TriedTrack {
            track: video,
            encoder: "x265",
            trial,
        };

        let notes = vec!["a note of the encoder's".to_owned()];
        let passed = tried(ParameterTrial::Passed { notes });
        let rendered = render_plan(&spec, &planned, &[passed], &Theme::plain());
        let (_, warnings) = rendered.split_once("\nWarnings:\n").expect(&rendered);
        assert!(
            warnings.contains("  ! x265 on video #0: a note of the encoder's\n"),
            "{rendered}"
        );
        assert!(!rendered.contains("Cannot run"), "{rendered}");

        // each refused track is named
        let reasons = vec!["a reason of the encoder's".to_owned()];
        let refused = tried(ParameterTrial::Refused { reasons });
        let other = TriedTrack {
            track: TrackRef::input(5),
            encoder: "SVT-AV1",
            trial: ParameterTrial::Refused {
                reasons: vec!["another".to_owned()],
            },
        };
        let rendered = render_plan(&spec, &planned, &[refused, other], &Theme::plain());
        assert!(
            rendered.ends_with(
                "\nCannot run:\n  ! x265 refused the parameters of video #0: a reason of the \
                 encoder's\n  ! SVT-AV1 refused the parameters of video #5: another\n"
            ),
            "{rendered}"
        );
    }

    #[test]
    fn dry_run_renders_a_gpu_encode_with_static_values_beside_a_sync() {
        let info = fixture("green-mile");
        let video = TrackRef::input(0);
        let mut opts = remux_opts();
        opts.encode.encode = vec![(video, Encode::Video(hevc_at_22()))];
        opts.encode.encoder = vec![(video, VideoEncoder::Nvenc)];
        opts.dolby_vision.dolby_vision = vec![parse_dolby_vision("0:none").unwrap()];
        // a synced track beside the encode
        opts.sync = vec![(TrackRef::input(1), shift(40))];

        let spec = build_spec(
            from_ref(&info),
            "in.mkv".into(),
            Some("out.mkv".into()),
            &opts,
        )
        .unwrap();
        assert_eq!(spec.validate(&plan_context(&info)), Ok(()));

        let rendered = render_plan(
            &spec,
            &plan(&spec, &plan_context(&info)),
            &[],
            &Theme::plain(),
        );
        insta::assert_snapshot!("dry-run-green-mile-gpu-encode", rendered);
    }

    #[test]
    fn dry_run_renders_a_gpu_av1_encode_with_static_values_beside_a_sync() {
        let info = fixture("green-mile");
        let video = TrackRef::input(0);
        let mut opts = remux_opts();
        let av1 = VideoEncode {
            codec: VideoCodec::Av1,
            settings: EncoderSettings::simple(18, None),
            ..hevc_at_22()
        };
        opts.encode.encode = vec![(video, Encode::Video(av1))];
        opts.encode.encoder = vec![(video, VideoEncoder::Qsv)];
        // a synced track beside the encode
        opts.sync = vec![(TrackRef::input(1), shift(40))];

        let spec = build_spec(
            from_ref(&info),
            "in.mkv".into(),
            Some("out.mkv".into()),
            &opts,
        )
        .unwrap();
        // Quick Sync's AV1 is offered on Windows alone
        let validated = spec.validate(&plan_context(&info));
        assert_eq!(validated.is_ok(), cfg!(windows), "{validated:?}");

        // Quick Sync writes the static values into AV1 itself. The carry
        // writes the Dolby Vision, as profile 10
        let rendered = render_plan(
            &spec,
            &plan(&spec, &plan_context(&info)),
            &[],
            &Theme::plain(),
        );
        assert!(!rendered.contains("write hdr10"), "{rendered}");
        // off Windows the plan also says why it cannot run
        if cfg!(windows) {
            insta::assert_snapshot!("dry-run-green-mile-gpu-av1-encode", rendered);
        } else {
            assert!(
                rendered.contains("Quick Sync does not encode AV1 here"),
                "{rendered}"
            );
        }
    }

    #[test]
    fn dry_run_renders_a_gpu_bake_that_carries_nothing() {
        let info = transformers_with_el_units();
        let video = TrackRef::input(0);
        let mut opts = remux_opts();
        opts.encode.encode = vec![(video, Encode::Video(hevc_at_22()))];
        opts.encode.encoder = vec![(video, VideoEncoder::Nvenc)];
        opts.encode.fel = vec![(video, FelUse::Composed)];
        opts.dolby_vision.dolby_vision = vec![parse_dolby_vision("0:none").unwrap()];

        let spec = build_spec(
            from_ref(&info),
            "in.mkv".into(),
            Some("out.mkv".into()),
            &opts,
        )
        .unwrap();
        assert_eq!(spec.validate(&plan_context(&info)), Ok(()));

        let rendered = render_plan(
            &spec,
            &plan(&spec, &plan_context(&info)),
            &[],
            &Theme::plain(),
        );
        insta::assert_snapshot!("dry-run-transformers-gpu-baked", rendered);
    }

    #[test]
    fn a_bake_measures_the_hdr10plus_unless_an_hdr10plus_cli_option_names_the_track() {
        // the fixture's frames carry no HDR10+
        let mut info = transformers_with_el_units();
        let Track::Video(probed) = &mut info.tracks[0] else {
            unreachable!("track 0 is the video");
        };
        probed.bitstream.get_or_insert_default().hdr10plus = true;
        let video = TrackRef::input(0);
        let mut opts = remux_opts();
        opts.encode.encode = vec![(video, Encode::Video(x265_encode()))];
        opts.encode.fel = vec![(video, FelUse::Composed)];
        opts.dolby_vision.dolby_vision = vec![parse_dolby_vision("0:8.1").unwrap()];
        let hdr10plus = |opts: &RemuxOpts| {
            let spec = build_spec(
                from_ref(&info),
                "in.mkv".into(),
                Some("out.mkv".into()),
                opts,
            )
            .unwrap();
            assert_eq!(spec.validate(&plan_context(&info)), Ok(()));
            spec.transforms[0].intents.video()?.hdr10plus.clone()
        };
        assert_eq!(hdr10plus(&opts), Some(Hdr10Plus::Measured));

        // an HDR10+ CLI option holds
        opts.dolby_vision.drop_hdr10plus = vec![video];
        assert_eq!(hdr10plus(&opts), Some(Hdr10Plus::Drop));
    }

    #[test]
    fn a_crop_a_scale_a_fel_an_encoder_a_parallelism_and_a_downmix_each_need_an_encode_of_their_kind()
     {
        let info = fixture("green-mile");
        let error = |opts: &RemuxOpts| {
            build_spec(
                from_ref(&info),
                "in.mkv".into(),
                Some("out.mkv".into()),
                opts,
            )
            .unwrap_err()
            .to_string()
        };
        let (video, audio) = (TrackRef::input(0), TrackRef::input(1));
        let crop = PictureCrop {
            left: 0,
            right: 0,
            top: 20,
            bottom: 20,
        };
        let scale = ScaleToFit {
            width: 1280,
            height: 720,
        };

        let mut opts = remux_opts();
        opts.encode.crop = vec![(video, Crop::Offsets(crop))];
        assert_eq!(error(&opts), "--crop: track 0 has no --encode");

        opts.encode.crop.clear();
        opts.encode.fel = vec![(video, FelUse::Composed)];
        assert_eq!(error(&opts), "--fel: track 0 has no --encode");

        opts.encode.fel.clear();
        opts.encode.encoder = vec![(video, VideoEncoder::Nvenc)];
        assert_eq!(error(&opts), "--encoder: track 0 has no --encode");

        opts.encode.encoder.clear();
        opts.encode.parallelism = vec![(video, 3)];
        assert_eq!(error(&opts), "--parallelism: track 0 has no --encode");

        opts.encode.parallelism.clear();
        opts.encode.encode = vec![(audio, encode(AudioCodec::Flac, None))];
        opts.encode.scale = vec![(audio, scale)];
        assert_eq!(error(&opts), "--scale: track 1 has an audio --encode");

        opts.encode.scale.clear();
        opts.encode.encode = vec![(video, Encode::Video(svt_av1_encode()))];
        opts.encode.downmix = vec![(video, Downmix::Stereo)];
        assert_eq!(error(&opts), "--downmix: track 0 has a video --encode");
    }

    #[test]
    fn a_crop_still_to_detect_fails_the_spec() {
        let info = fixture("green-mile");
        let video = TrackRef::input(0);
        let mut opts = remux_opts();
        opts.encode.encode = vec![(video, Encode::Video(svt_av1_encode()))];
        opts.encode.crop = vec![(video, Crop::Detect)];

        let built = build_spec(
            from_ref(&info),
            "in.mkv".into(),
            Some("out.mkv".into()),
            &opts,
        );
        assert_eq!(
            built.unwrap_err().to_string(),
            "--crop: the black bars of track 0 were not detected"
        );
    }

    #[tokio::test]
    async fn the_crop_that_is_detected_takes_the_place_of_detect() {
        let tools = dev_tools();
        let dir = test_dir("crop-detect");
        let file = letterboxed_file(&tools.ffmpeg, &dir);
        let probes = vec![probe::probe_with(&tools, &file).await.unwrap()];
        let paths = [file];
        let video = TrackRef::input(0);
        let bars = PictureCrop {
            left: 0,
            right: 0,
            top: 30,
            bottom: 30,
        };

        let mut opts = remux_opts();
        opts.encode.encode = vec![(video, Encode::Video(svt_av1_encode()))];
        opts.encode.crop = vec![(video, Crop::Detect)];
        detect_crops(&tools, &probes, &paths, &mut opts.encode)
            .await
            .unwrap();
        assert_eq!(opts.encode.crop, [(video, Crop::Offsets(bars))]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_crop_to_detect_needs_a_video_encode() {
        let mut opts = remux_opts();
        opts.encode.crop = vec![(TrackRef::input(0), Crop::Detect)];

        // the detection never runs, so the tools are not asked for
        let refused = detect_crops(&dev_tools(), &[], &[], &mut opts.encode).await;
        assert_eq!(
            refused.unwrap_err().to_string(),
            "--crop: track 0 has no --encode"
        );
    }

    #[test]
    fn dry_run_renders_a_derived_track() {
        let info = fixture("green-mile");
        let derived = TrackRef::input(1).nth_derived(1);
        let mut opts = remux_opts();
        opts.encode.encode = vec![(derived, encode(AudioCodec::Ac3, Some(640)))];
        opts.names = vec![(derived, "AC-3 5.1".to_owned())];
        opts.extract = vec![(ExtractRef::Track(derived), None)];

        let spec = build_spec(
            from_ref(&info),
            "in.mkv".into(),
            Some("out.mkv".into()),
            &opts,
        )
        .unwrap();
        assert_eq!(spec.validate(&plan_context(&info)), Ok(()));
        let refs: Vec<TrackRef> = spec.tracks.iter().map(TrackSelection::track_ref).collect();
        assert_eq!(
            refs[..3],
            [TrackRef::input(0), TrackRef::input(1), derived],
            "right after its source track"
        );

        let rendered = render_plan(
            &spec,
            &plan(&spec, &plan_context(&info)),
            &[],
            &Theme::plain(),
        );
        insta::assert_snapshot!("dry-run-green-mile-derived", rendered);
    }

    #[test]
    fn only_an_encode_makes_a_derived_track() {
        let info = fixture("green-mile");
        let built = |opts: &RemuxOpts| {
            let output = (!opts.in_place).then(|| "out.mkv".into());
            build_spec(from_ref(&info), "in.mkv".into(), output, opts)
        };
        let error = |opts: &RemuxOpts| built(opts).unwrap_err().to_string();
        let derived = TrackRef::input(1).nth_derived(1);

        let mut opts = remux_opts();
        opts.names = vec![(derived, "AC-3".to_owned())];
        assert_eq!(error(&opts), "--name: track 1.1 has no --encode");
        let mut opts = remux_opts();
        opts.sync = vec![(derived, shift(250))];
        assert_eq!(error(&opts), "--sync: track 1.1 has no --encode");
        let mut opts = remux_opts();
        opts.keep = Some(vec![TrackRef::input(0), derived]);
        assert_eq!(error(&opts), "--keep: track 1.1 has no --encode");

        let unknown = TrackRef::input(99).nth_derived(1);
        let mut opts = remux_opts();
        opts.encode.encode = vec![(unknown, encode(AudioCodec::Ac3, Some(640)))];
        assert_eq!(
            error(&opts),
            "--encode: track 99.1 is derived from track 99, which does not exist"
        );

        // with its encode, the other CLI options find it
        let mut opts = remux_opts();
        opts.encode.encode = vec![(derived, encode(AudioCodec::Ac3, Some(640)))];
        opts.sync = vec![(derived, shift(250))];
        opts.keep = Some(vec![TrackRef::input(0), derived]);
        opts.default = vec![derived];
        let spec = built(&opts).unwrap();
        assert_eq!(spec.validate(&plan_context(&info)), Ok(()));
        assert_eq!(spec.tracks[1].track_ref(), derived);
        assert_eq!(spec.tracks[1].default, Some(true));

        // in place the container keeps its tracks: the encode is only
        // extracted
        let mut opts = remux_opts();
        opts.in_place = true;
        opts.title = Some("A Different Title".to_owned());
        opts.encode.encode = vec![(derived, encode(AudioCodec::Ac3, Some(640)))];
        opts.extract = vec![(ExtractRef::Track(derived), None)];
        let spec = built(&opts).unwrap();
        assert!(spec.tracks.iter().all(|t| !t.track_ref().is_derived()));
        let p = plan(&spec, &plan_context(&info));
        assert_eq!(p.errors, Vec::new());
        let titles: Vec<&str> = p.steps.iter().map(|s| s.title.as_str()).collect();
        assert_eq!(titles, ["encode", "edit"]);
    }

    #[test]
    fn an_encode_rate_is_checked() {
        // what the encoder takes is validate's to check; the plan reports it
        let info = fixture("green-mile");
        let mut opts = remux_opts();
        opts.encode.encode = vec![(TrackRef::input(2), encode(AudioCodec::Ac3, Some(700)))];
        let spec = build_spec(
            from_ref(&info),
            "in.mkv".into(),
            Some("out.mkv".into()),
            &opts,
        )
        .unwrap();
        let out = render_plan(
            &spec,
            &plan(&spec, &plan_context(&info)),
            &[],
            &Theme::plain(),
        );
        assert!(
            out.contains("Cannot run:\n  ! track 2: AC-3 is not written at 700 kbps"),
            "got: {out}"
        );
    }

    #[test]
    fn an_attachment_extraction_rides_along() {
        let lantern = fixture("lantern");
        let mut opts = remux_opts();
        opts.in_place = true;
        opts.extract_attachments = vec![(ExtractRef::Attachment(2), None)];
        opts.extract_dir = Some("fonts".into());

        let spec = lantern_spec(&opts).unwrap();
        assert_eq!(
            spec.extracts,
            [Extraction::attachment(2, "fonts/lantern.ttf")]
        );
        let titles: Vec<String> = plan(&spec, &plan_context(&lantern))
            .steps
            .into_iter()
            .map(|s| s.title)
            .collect();
        assert_eq!(titles, ["extract", "edit"]);

        opts.extract_attachments = vec![(ExtractRef::Attachment(9), None)];
        let err = lantern_spec(&opts).unwrap_err();
        assert!(
            err.to_string()
                .starts_with("--extract-attachment: attachment 9"),
            "got: {err}"
        );
    }

    #[test]
    fn an_in_place_plan_of_extractions_alone_points_at_extract() {
        let info = fixture("green-mile");
        let mut opts = remux_opts();
        opts.in_place = true;
        opts.extract = vec![(ExtractRef::Track(TrackRef::input(2)), None)];

        let spec = build_spec(from_ref(&info), "in.mkv".into(), None, &opts).unwrap();
        let out = render_plan(
            &spec,
            &plan(&spec, &plan_context(&info)),
            &[],
            &Theme::plain(),
        );
        assert!(
            out.contains(
                "! no changes to apply in place\n  the extractions alone are the `extract` command"
            ),
            "got: {out}"
        );
    }

    #[test]
    fn a_derived_name_carries_the_language_the_spec_sets() {
        let info = fixture("green-mile");
        let mut opts = remux_opts();
        opts.languages = vec![(TrackRef::input(4), "de".to_owned())];
        opts.extract = vec![(ExtractRef::Track(TrackRef::input(4)), None)];

        let spec = build_spec(
            from_ref(&info),
            "in.mkv".into(),
            Some("out.mkv".into()),
            &opts,
        )
        .unwrap();
        assert_eq!(
            spec.extracts[0].path(),
            std::path::Path::new("in.de.sdh.sup"),
            "the language the spec sets, the flag the track has"
        );
    }

    #[test]
    fn an_extraction_rides_along_in_place() {
        let info = fixture("green-mile");
        let mut opts = remux_opts();
        opts.in_place = true;
        opts.title = Some("A Different Title".to_owned());
        opts.extract = vec![(
            ExtractRef::Track(TrackRef::input(2)),
            Some("audio.ac3".into()),
        )];

        let spec = build_spec(from_ref(&info), "in.mkv".into(), None, &opts).unwrap();
        let p = plan(&spec, &plan_context(&info));
        assert_eq!(p.errors, Vec::new());
        let titles: Vec<&str> = p.steps.iter().map(|s| s.title.as_str()).collect();
        assert_eq!(titles, ["extract", "edit"]);

        opts.extract = vec![(ExtractRef::Track(TrackRef::input(99)), None)];
        let err = build_spec(from_ref(&info), "in.mkv".into(), None, &opts).unwrap_err();
        assert!(
            err.to_string().starts_with("--extract: track 99"),
            "got: {err}"
        );
    }

    #[test]
    fn dry_run_renders_rpus_generated_and_the_metadata_extracted() {
        let mut info = fixture("expanse-s02e01");
        let video = TrackRef::input(0);
        let mut opts = remux_opts();
        opts.dolby_vision.dv_generate = vec![(video, None)];
        opts.dolby_vision.dv_peak = vec![(video, PeakSource::MaxScl)];
        opts.extract_rpus = vec![(ExtractRef::Rpu(video), None)];
        opts.extract_hdr10plus = vec![(ExtractRef::Hdr10Plus(video), None)];

        let spec = build_spec(
            from_ref(&info),
            "in.mkv".into(),
            Some("out.mkv".into()),
            &opts,
        )
        .unwrap();
        // the file's HDR10+ is at application version 0, which no pass
        // reads. The generation and the extraction would each lose it
        let version_0 = SpecError::Hdr10PlusVersion {
            track: video,
            version: 0,
        };
        let refused = Err(vec![version_0.clone(), version_0]);
        assert_eq!(spec.validate(&plan_context(&info)), refused);
        let Some(Track::Video(probed)) = info.tracks.first_mut() else {
            panic!("track 0 is the video");
        };
        let frame = probed.bitstream.as_mut().expect("its first frame was read");
        frame.hdr10plus_version = Some(1);
        assert_eq!(spec.validate(&plan_context(&info)), Ok(()));
        let rendered = render_plan(
            &spec,
            &plan(&spec, &plan_context(&info)),
            &[],
            &Theme::plain(),
        );
        insta::assert_snapshot!("dry-run-expanse-dv-generate-extract-metadata", rendered);
    }

    #[test]
    fn the_rpu_and_hdr10plus_sources_exclude_each_other() {
        let info = fixture("transformers");
        let video = TrackRef::input(0);
        let built = |opts: &RemuxOpts| {
            build_spec(
                from_ref(&info),
                "in.mkv".into(),
                Some("out.mkv".into()),
                opts,
            )
        };

        let mut opts = remux_opts();
        opts.dolby_vision.dv_rpu = vec![(video, "other.rpu.bin".into())];
        opts.dolby_vision.hdr10plus_json = vec![(video, "other.json".into())];
        let set = built(&opts)
            .unwrap()
            .transform(video)
            .and_then(Intents::video)
            .cloned();
        assert_eq!(
            set.map(|set| (set.dolby_vision.map(|dv| dv.source), set.hdr10plus)),
            Some((
                Some(RpuSource::File("other.rpu.bin".into())),
                Some(Hdr10Plus::File("other.json".into()))
            ))
        );

        let refused = |opts: &RemuxOpts| built(opts).unwrap_err().to_string();
        opts.dolby_vision.dv_generate = vec![(video, None)];
        assert_eq!(refused(&opts), "--dv-rpu: track 0 also has --dv-generate");
        opts.dolby_vision.dv_rpu.clear();
        opts.dolby_vision.drop_hdr10plus = vec![video];
        assert_eq!(
            refused(&opts),
            "--hdr10plus-json: track 0 also has --drop-hdr10plus"
        );
        opts = remux_opts();
        opts.dolby_vision.dv_peak = vec![(video, PeakSource::Histogram99)];
        assert_eq!(
            refused(&opts),
            "--dv-peak: track 0 has no --dv-generate or --dv-generate-measured"
        );
    }

    #[test]
    fn a_measurement_excludes_the_other_sources() {
        let info = fixture("expanse-s02e01");
        let video = TrackRef::input(0);
        let built = |opts: &RemuxOpts| {
            build_spec(
                from_ref(&info),
                "in.mkv".into(),
                Some("out.mkv".into()),
                opts,
            )
        };
        let intents = |opts: &RemuxOpts| {
            let spec = built(opts).unwrap();
            let set = spec.transform(video).and_then(Intents::video).cloned();
            set.map(|set| (set.dolby_vision.map(|dv| dv.source), set.hdr10plus))
        };

        let mut opts = remux_opts();
        opts.dolby_vision.measure_hdr10plus = vec![video];
        opts.dolby_vision.dv_generate_measured = vec![video];
        let measured = RpuSource::MeasuredHdr10Plus {
            peak: PeakSource::BrightestBlock,
        };
        assert_eq!(
            intents(&opts),
            Some((Some(measured), Some(Hdr10Plus::Measured)))
        );
        opts.dolby_vision.dv_peak = vec![(video, PeakSource::Histogram99)];
        let peaked = RpuSource::MeasuredHdr10Plus {
            peak: PeakSource::Histogram99,
        };
        assert_eq!(
            intents(&opts),
            Some((Some(peaked), Some(Hdr10Plus::Measured)))
        );

        let refused = |opts: &RemuxOpts| built(opts).unwrap_err().to_string();
        opts.dolby_vision.dv_generate = vec![(video, None)];
        assert_eq!(
            refused(&opts),
            "--dv-generate: track 0 also has --dv-generate-measured"
        );
        opts = remux_opts();
        opts.dolby_vision.dv_generate_measured = vec![video];
        opts.dolby_vision.dv_rpu = vec![(video, "other.rpu.bin".into())];
        assert_eq!(
            refused(&opts),
            "--dv-rpu: track 0 also has --dv-generate-measured"
        );
        opts = remux_opts();
        opts.dolby_vision.measure_hdr10plus = vec![video];
        opts.dolby_vision.hdr10plus_json = vec![(video, "other.json".into())];
        assert_eq!(
            refused(&opts),
            "--measure-hdr10plus: track 0 also has --hdr10plus-json"
        );
        opts.dolby_vision.hdr10plus_json.clear();
        opts.dolby_vision.drop_hdr10plus = vec![video];
        assert_eq!(
            refused(&opts),
            "--measure-hdr10plus: track 0 also has --drop-hdr10plus"
        );
    }

    /// A dry run of a job that leaves out a kept track does not say that
    /// the output would match the source
    #[test]
    fn a_dry_run_that_leaves_a_track_out_does_not_say_the_output_matches_the_source() {
        let mut mp4 = info(vec![video(0), subtitle(1)]);
        mp4.container.format = Some("mov,mp4,m4a,3gp,3g2,mj2".to_owned());
        let served = mp4_extraction_facts(Mp4Answer::Served);
        let ttml = Mp4Facts {
            extraction: Mp4Answer::Refused(Mp4Refusal::NoTrack),
            first_block_nanos: None,
            uncarried: Some(Uncarried::Ttml),
            ..served
        };
        for (track, facts) in mp4.tracks.iter_mut().zip([served, ttml]) {
            let common = match track {
                Track::Video(video) => &mut video.common,
                Track::Subtitle(subtitle) => &mut subtitle.common,
                _ => panic!("a video and a subtitle"),
            };
            common.number = Some(u64::from(common.index) + 1);
            common.mp4 = Some(facts);
        }
        let spec = RemuxSpec::keeping_all(&mp4, "in.mp4", "out.mkv");

        let rendered = render_plan(
            &spec,
            &plan(&spec, &plan_context(&mp4)),
            &[],
            &Theme::plain(),
        );
        assert!(
            rendered.contains("No changes but the tracks left out."),
            "{rendered}"
        );
        assert!(!rendered.contains("would match the source"), "{rendered}");
        assert!(rendered.contains("is left out"), "{rendered}");
    }
}
