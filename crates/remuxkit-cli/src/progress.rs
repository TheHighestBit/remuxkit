use std::time::Duration;

use indicatif::{ProgressBar, ProgressFinish, ProgressStyle};

const TICK: Duration = Duration::from_millis(80);

/// A transient line for a phase without a percentage
pub(crate) fn spinner(message: &'static str) -> ProgressBar {
    let pb = ProgressBar::new_spinner()
        .with_message(message)
        .with_finish(ProgressFinish::AndClear);
    pb.set_style(ProgressStyle::with_template("{spinner:.cyan} {msg}").expect("static template"));
    pb.enable_steady_tick(TICK);

    pb
}

/// The bar's resolution; progress arrives as a fraction
const SCALE: u64 = 1000;

/// One plan step's bar; it stays on screen once finished, with its time
pub(crate) fn bar(verb: &'static str) -> ProgressBar {
    let pb = ProgressBar::new(SCALE).with_message(verb);
    pb.set_style(style("{eta_precise} left"));
    // the time keeps moving between progress lines
    pb.enable_steady_tick(TICK);

    pb
}

fn style(tail: &str) -> ProgressStyle {
    ProgressStyle::with_template(&format!(
        "  {{msg:<10}} {{bar:36.cyan/dim}} {{percent:>3}}%  {tail}"
    ))
    .expect("static template")
    .progress_chars("━╸─")
}

pub(crate) fn set(pb: &ProgressBar, fraction: f32) {
    pb.set_position((fraction.clamp(0.0, 1.0) * SCALE as f32) as u64);
}

/// Fill the bar and leave it with the time the step took
pub(crate) fn done(pb: &ProgressBar) {
    pb.set_style(style("{elapsed_precise}"));
    pb.finish();
}

/// Leave the bar where it stopped, with the time spent
pub(crate) fn stop(pb: &ProgressBar) {
    pb.set_style(style("{elapsed_precise}"));
    pb.abandon();
}
