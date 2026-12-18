//! Progress on stderr: a bar when the size is known, a counter otherwise.
//!
//! indicatif draws nothing when stderr is not a terminal, so redirected output stays clean.

use std::time::Duration;

use indicatif::{HumanBytes, HumanDuration, ProgressBar, ProgressStyle};

const BAR: &str = "{msg} [{wide_bar}] {bytes}/{total_bytes} {binary_bytes_per_sec} {eta}";
const COUNTER: &str = "{spinner} {msg} {bytes} {binary_bytes_per_sec}";

/// Starts the display of a transfer of `total` bytes, when known, `done` of which are there.
pub fn start(total: Option<u64>, done: u64, label: &str, quiet: bool) -> ProgressBar {
    if quiet {
        return ProgressBar::hidden();
    }
    let bar = match total {
        Some(total) => ProgressBar::new(total).with_style(style(BAR)),
        None => ProgressBar::new_spinner().with_style(style(COUNTER)),
    };
    bar.set_message(label.to_owned());
    bar.set_position(done);
    bar.reset_eta();
    bar.enable_steady_tick(Duration::from_millis(120));
    bar
}

/// Shows a bar of `total` bytes once the size is known.
pub fn set_total(bar: &ProgressBar, total: Option<u64>) {
    if let Some(total) = total {
        bar.set_style(style(BAR));
        bar.set_length(total);
    }
}

fn style(template: &str) -> ProgressStyle {
    ProgressStyle::with_template(template)
        .expect("progress templates are valid")
        .progress_chars("=> ")
}

/// Reports a finished transfer on stderr, unless `quiet`: `size` bytes in all, `transferred` of
/// which during this run.
pub fn summary(label: &str, size: u64, transferred: u64, elapsed: Duration, quiet: bool) {
    if quiet {
        return;
    }
    let rate = transferred as f64 / elapsed.as_secs_f64().max(1e-3);
    let resumed = if transferred < size {
        format!(" ({} this run)", HumanBytes(transferred))
    } else {
        String::new()
    };
    eprintln!(
        "{label}: {}{resumed} in {} ({}/s)",
        HumanBytes(size),
        duration(elapsed),
        HumanBytes(rate as u64)
    );
}

/// A duration for humans: `250 ms`, `3 seconds`, `2 minutes`.
pub fn duration(duration: Duration) -> String {
    if duration < Duration::from_secs(1) {
        format!("{} ms", duration.as_millis())
    } else {
        HumanDuration(duration).to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_below_a_second_show_milliseconds() {
        assert_eq!(duration(Duration::from_millis(250)), "250 ms");
        assert_eq!(duration(Duration::from_secs(3)), "3 seconds");
    }
}
