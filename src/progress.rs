//! Progress on stderr: a bar per download, with notices and summaries printed above the bars.
//!
//! indicatif draws no bar when stderr is not a terminal; notices and summaries are printed all
//! the same.

use std::time::Duration;

use indicatif::{
    HumanBytes, HumanDuration, MultiProgress, ProgressBar, ProgressDrawTarget, ProgressStyle,
};

const BAR: &str = "{msg} [{wide_bar}] {bytes}/{total_bytes} {binary_bytes_per_sec} {eta}";
const COUNTER: &str = "{spinner} {msg} {bytes} {binary_bytes_per_sec}";

/// The display shared by the downloads of a run.
#[derive(Clone)]
pub struct Display {
    bars: MultiProgress,
    quiet: bool,
}

impl Display {
    /// A display on stderr; `quiet` shows neither bars nor notices, only errors.
    pub fn new(quiet: bool) -> Self {
        let bars = if quiet {
            MultiProgress::with_draw_target(ProgressDrawTarget::hidden())
        } else {
            MultiProgress::new()
        };
        Self { bars, quiet }
    }

    /// Starts the bar of a transfer of `total` bytes, when known, `done` of which are there.
    pub fn bar(&self, total: Option<u64>, done: u64, label: &str) -> ProgressBar {
        if self.quiet {
            return ProgressBar::hidden();
        }
        let bar = match total {
            Some(total) => ProgressBar::new(total).with_style(style(BAR)),
            None => ProgressBar::new_spinner().with_style(style(COUNTER)),
        };
        let bar = self.bars.add(bar);
        bar.set_message(label.to_owned());
        bar.set_position(done);
        bar.reset_eta();
        bar.enable_steady_tick(Duration::from_millis(120));
        bar
    }

    /// Prints a line above the bars, even when quiet: for errors.
    pub fn print(&self, line: &str) {
        self.bars.suspend(|| eprintln!("{line}"));
    }

    /// Prints a notice above the bars, unless quiet.
    pub fn notice(&self, line: &str) {
        if !self.quiet {
            self.print(line);
        }
    }

    /// Reports a finished transfer, unless quiet: `size` bytes in all, `transferred` of which
    /// during this run.
    pub fn summary(&self, label: &str, size: u64, transferred: u64, elapsed: Duration) {
        let rate = transferred as f64 / elapsed.as_secs_f64().max(1e-3);
        let resumed = if transferred < size {
            format!(" ({} this run)", HumanBytes(transferred))
        } else {
            String::new()
        };
        self.notice(&format!(
            "{label}: {}{resumed} in {} ({}/s)",
            HumanBytes(size),
            duration(elapsed),
            HumanBytes(rate as u64)
        ));
    }

    /// Takes the bars off the screen for good, before the last words of an interrupted run.
    pub fn stop(&self) {
        let _ = self.bars.clear();
        self.bars.set_draw_target(ProgressDrawTarget::hidden());
    }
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
