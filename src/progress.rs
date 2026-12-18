//! Progress on stderr: a bar when the size is known, a counter otherwise.
//!
//! indicatif draws nothing when stderr is not a terminal, so redirected output stays clean.

use std::time::Duration;

use indicatif::{HumanBytes, HumanDuration, ProgressBar, ProgressStyle};

/// Starts the progress display of a transfer of `total` bytes, when the size is known.
pub fn start(total: Option<u64>, label: &str, quiet: bool) -> ProgressBar {
    if quiet {
        return ProgressBar::hidden();
    }
    let bar = match total {
        Some(total) => ProgressBar::new(total).with_style(style(
            "{msg} [{wide_bar}] {bytes}/{total_bytes} {binary_bytes_per_sec} {eta}",
        )),
        None => ProgressBar::new_spinner()
            .with_style(style("{spinner} {msg} {bytes} {binary_bytes_per_sec}")),
    };
    bar.set_message(label.to_owned());
    bar.enable_steady_tick(Duration::from_millis(120));
    bar
}

fn style(template: &str) -> ProgressStyle {
    ProgressStyle::with_template(template)
        .expect("progress templates are valid")
        .progress_chars("=> ")
}

/// Reports a finished transfer on stderr, unless `quiet`.
pub fn summary(label: &str, bytes: u64, elapsed: Duration, quiet: bool) {
    if quiet {
        return;
    }
    let rate = bytes as f64 / elapsed.as_secs_f64().max(1e-3);
    eprintln!(
        "{label}: {} in {} ({}/s)",
        HumanBytes(bytes),
        HumanDuration(elapsed),
        HumanBytes(rate as u64)
    );
}
