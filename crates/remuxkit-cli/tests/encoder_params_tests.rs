use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use remuxkit_ffmpeg::LinkedTool;

const CLI: &str = env!("CARGO_BIN_EXE_remuxkit-cli");

/// A line x265 takes, with a parameter it turns off and says so
const NOTED_LINE: &str = "0:--preset ultrafast --crf 30 --rd-refine";

/// What x265 says of `NOTED_LINE`, as remuxkit prints it
const NOTE: &str = "! x265 on video #0: --rd-refine disabled";

/// A line whose parameters x265's table has, and whose last value x265
/// drops as it opens
const REFUSED_LINE: &str = "0:--preset ultrafast --scenecut-aware-qp 3 --masking-strength 500,5,6";

/// How remuxkit words x265's refusal of `REFUSED_LINE`
const REFUSAL: &str =
    "! x265 refused the parameters of video #0: Invalid value for masking-strength";

/// Writes one second of a test pattern to `clip.mkv` in `dir`, with
/// ffmpeg's native MPEG-4 encoder
fn write_clip(dir: &Path) -> PathBuf {
    let clip = dir.join("clip.mkv");
    let output = Command::new(CLI)
        .arg(LinkedTool::Ffmpeg.selector())
        .stdin(Stdio::null())
        .args(["-hide_banner", "-f", "lavfi"])
        .args(["-i", "testsrc2=size=128x72:rate=24"])
        .args(["-t", "1", "-c:v", "mpeg4"])
        .arg(&clip)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");

    clip
}

/// What a run of the CLI left: its exit code, and what it printed
struct Ran {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl Ran {
    /// How many times the CLI printed `text`
    fn count_of(&self, text: &str) -> usize {
        self.stdout.matches(text).count() + self.stderr.matches(text).count()
    }
}

fn run(args: &[&str]) -> Ran {
    ran(Command::new(CLI).args(args))
}

/// Runs the CLI with `store` as the folder it keeps its state in
fn run_with_store(store: &Path, args: &[&str]) -> Ran {
    ran(Command::new(CLI)
        .args(args)
        .env("REMUXKIT_CONFIG_DIR", store))
}

fn ran(cli: &mut Command) -> Ran {
    let output = cli
        .args(["--color", "never"])
        .stdin(Stdio::null())
        .output()
        .unwrap();

    Ran {
        code: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

/// The names of the files and folders in `dir`, sorted
fn names_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();

    names
}

#[test]
fn a_line_its_encoder_refuses_stops_a_dry_run_and_a_run_before_a_file_is_made() {
    let dir = tempfile::tempdir().unwrap();
    let clip = write_clip(dir.path());
    let output = dir.path().join("out.mkv");
    let (clip, output) = (clip.to_str().unwrap(), output.to_str().unwrap());
    let job = ["remux", clip, "-o", output, "--encode", "0:hevc"];
    let job = [&job[..], &["--encoder-params", REFUSED_LINE]].concat();

    let dry = run(&[&job[..], &["--dry-run"]].concat());
    assert_eq!(dry.code, Some(1), "{}", dry.stderr);
    let cannot_run = format!("\nCannot run:\n  {REFUSAL}");
    assert!(dry.stdout.contains(&cannot_run), "{}", dry.stdout);

    let ran = run(&job);
    assert_eq!(ran.code, Some(1), "{}", ran.stdout);
    let cannot_run = format!("cannot run:\n  {REFUSAL}");
    assert!(ran.stderr.contains(&cannot_run), "{}", ran.stderr);
    assert_eq!(names_in(dir.path()), ["clip.mkv"]);
}

#[test]
fn what_an_encoder_says_of_its_line_is_printed_once_and_the_job_runs() {
    let dir = tempfile::tempdir().unwrap();
    let clip = write_clip(dir.path());
    let output = dir.path().join("out.mkv");
    let (clip, output) = (clip.to_str().unwrap(), output.to_str().unwrap());
    let job = ["remux", clip, "-o", output, "--encode", "0:hevc"];
    let job = [&job[..], &["--encoder-params", NOTED_LINE]].concat();

    let dry = run(&[&job[..], &["--dry-run"]].concat());
    assert_eq!(dry.code, Some(0), "{}", dry.stderr);
    let warned = format!("\nWarnings:\n  {NOTE}");
    assert!(dry.stdout.contains(&warned), "{}", dry.stdout);
    let change = "  video #0 encode: mpeg4 → hevc · --preset ultrafast --crf 30 --rd-refine\n";
    assert!(dry.stdout.contains(change), "{}", dry.stdout);
    assert_eq!(names_in(dir.path()), ["clip.mkv"]);

    let ran = run(&job);
    assert_eq!(ran.code, Some(0), "{}", ran.stderr);
    assert_eq!(ran.count_of(NOTE), 1, "{}\n{}", ran.stdout, ran.stderr);
    assert_eq!(names_in(dir.path()), ["clip.mkv", "out.mkv"]);
}

#[test]
fn a_job_its_plan_refuses_does_not_try_its_line() {
    let dir = tempfile::tempdir().unwrap();
    let clip = write_clip(dir.path());
    // the output is there already, and the job may not write over it
    let output = dir.path().join("out.mkv");
    std::fs::write(&output, "in the way").unwrap();
    let (clip, output) = (clip.to_str().unwrap(), output.to_str().unwrap());
    let job = ["remux", clip, "-o", output, "--encode", "0:hevc"];
    let job = [&job[..], &["--encoder-params", REFUSED_LINE]].concat();

    for dry_run in [&["--dry-run"][..], &[]] {
        let ran = run(&[&job[..], dry_run].concat());
        assert_eq!(ran.code, Some(1), "{}", ran.stdout);
        assert_eq!(ran.count_of("annot run:\n  ! "), 1, "{}", ran.stdout);
        assert_eq!(ran.count_of(REFUSAL), 0, "{}\n{}", ran.stdout, ran.stderr);
    }
}

#[test]
fn an_extraction_takes_a_line_and_tries_it() {
    let dir = tempfile::tempdir().unwrap();
    let clip = write_clip(dir.path());
    let into = dir.path().join("extracted");
    let (clip, into) = (clip.to_str().unwrap(), into.to_str().unwrap());
    let job = ["extract", clip, "--dir", into, "--encode", "0:hevc"];

    let refused = [&job[..], &["--encoder-params", REFUSED_LINE]].concat();
    let ran = run(&refused);
    assert_eq!(ran.code, Some(1), "{}", ran.stdout);
    assert_eq!(ran.count_of(REFUSAL), 1, "{}", ran.stderr);
    assert_eq!(names_in(dir.path()), ["clip.mkv"]);

    let noted = [&job[..], &["--encoder-params", NOTED_LINE]].concat();
    let ran = run(&noted);
    assert_eq!(ran.code, Some(0), "{}", ran.stderr);
    assert_eq!(ran.count_of(NOTE), 1, "{}\n{}", ran.stdout, ran.stderr);
    assert_eq!(names_in(Path::new(into)), ["clip.hevc"]);
}

#[test]
fn a_set_saved_in_the_folder_the_environment_names_gives_a_job_its_parameters() {
    let dir = tempfile::tempdir().unwrap();
    let clip = write_clip(dir.path());
    let store = dir.path().join("settings");
    let output = dir.path().join("out.mkv");
    let into = dir.path().join("extracted");
    let (clip, output) = (clip.to_str().unwrap(), output.to_str().unwrap());
    let with_the_set = [
        "--encode",
        "0:hevc",
        "--encoder-set",
        "0:quick",
        "--dry-run",
    ];
    let remux = [&["remux", clip, "-o", output], &with_the_set[..]].concat();
    let extract = ["extract", clip, "--dir", into.to_str().unwrap()];
    let extract = [&extract[..], &with_the_set[..]].concat();

    let unsaved = run_with_store(&store, &remux);
    assert_eq!(unsaved.code, Some(1), "{}", unsaved.stdout);
    let no_sets = "--encoder-set: track 0: x265 has no saved sets";
    assert!(unsaved.stderr.contains(no_sets), "{}", unsaved.stderr);
    assert!(!store.exists(), "a read made the folder");

    // the line is one argument that starts with a dash
    let line = "--preset ultrafast --crf 30 --rd-refine";
    let saved = run_with_store(&store, &["encoder-sets", "save", "quick", "hevc", line]);
    assert_eq!(saved.code, Some(0), "{}", saved.stderr);
    assert_eq!(saved.stdout, "x265: saved the set \"quick\"\n");
    assert_eq!(names_in(&store), ["encoder-sets.json"]);
    let listed = run_with_store(&store, &["encoder-sets"]);
    assert_eq!(listed.stdout, format!("x265\n  quick · {line}\n"));

    // the change names the set in the place of its line. The encoder's
    // note is of a parameter of the set
    let change = "  video #0 encode: mpeg4 → hevc · \"quick\"\n";
    for job in [&remux, &extract] {
        let dry = run_with_store(&store, job);
        assert_eq!(dry.code, Some(0), "{}", dry.stderr);
        assert!(dry.stdout.contains(change), "{}", dry.stdout);
        assert_eq!(dry.count_of(NOTE), 1, "{}", dry.stdout);
    }

    let removed = run_with_store(&store, &["encoder-sets", "remove", "quick", "hevc"]);
    assert_eq!(removed.code, Some(0), "{}", removed.stderr);
    assert_eq!(removed.stdout, "x265: removed the set \"quick\"\n");
    let listed = run_with_store(&store, &["encoder-sets"]);
    assert_eq!(
        listed.stdout,
        "No saved sets. `encoder-sets save` saves one.\n"
    );
}

#[test]
fn a_store_that_does_not_read_stops_what_asks_it_for_sets_and_stays_as_it_is() {
    let dir = tempfile::tempdir().unwrap();
    let clip = write_clip(dir.path());
    let store = dir.path().join("settings");
    let file = store.join("encoder-sets.json");
    std::fs::create_dir(&store).unwrap();
    std::fs::write(&file, "not sets").unwrap();
    let output = dir.path().join("out.mkv");
    let (clip, output) = (clip.to_str().unwrap(), output.to_str().unwrap());
    let job = [
        "remux",
        clip,
        "-o",
        output,
        "--encode",
        "0:hevc",
        "--dry-run",
    ];

    // a job that takes no set leaves the store alone
    let with_a_line = [&job[..], &["--encoder-params", NOTED_LINE]].concat();
    let ran = run_with_store(&store, &with_a_line);
    assert_eq!(ran.code, Some(0), "{}", ran.stderr);

    let with_a_set = [&job[..], &["--encoder-set", "0:quick"]].concat();
    let asking: [&[&str]; 4] = [
        &with_a_set,
        &["encoder-sets"],
        &["encoder-sets", "save", "quick", "hevc", "--crf 30"],
        &["encoder-sets", "remove", "quick", "hevc"],
    ];
    for command in asking {
        let ran = run_with_store(&store, command);
        assert_eq!(ran.code, Some(1), "{command:?}: {}", ran.stdout);
        assert!(ran.stderr.contains("does not read"), "{}", ran.stderr);
    }

    assert_eq!(std::fs::read_to_string(&file).unwrap(), "not sets");
    assert_eq!(names_in(&store), ["encoder-sets.json"]);
}
