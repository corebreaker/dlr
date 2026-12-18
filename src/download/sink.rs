//! Where the bytes of a download go: a `.part` file renamed once complete, or stdout. The sink
//! also hashes the bytes and moves the progress bar.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, StdoutLock, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use indicatif::ProgressBar;

use super::resume::{Control, control_path, part_path};
use crate::checksum::{Hasher, Sha256Digest};
use crate::progress;

pub struct Sink {
    target: Target,
    written: u64,
    /// Bytes already there when the sink was opened, left by an earlier run.
    initial: u64,
    hasher: Option<Hasher>,
    bar: ProgressBar,
    label: String,
    quiet: bool,
}

enum Target {
    Stdout(StdoutLock<'static>),
    File {
        path: PathBuf,
        part: PathBuf,
        control: PathBuf,
        file: File,
    },
}

impl Sink {
    pub fn stdout(total: Option<u64>, hash: bool, quiet: bool) -> Self {
        let target = Target::Stdout(io::stdout().lock());
        Self::new(target, "stdout".to_owned(), total, 0, hash, quiet)
    }

    /// Downloads `path` from scratch into `<path>.part`, and records the resource in the control
    /// file when a validator allows resuming it later.
    pub fn create(path: &Path, control: &Control, hash: bool, quiet: bool) -> Result<Self> {
        let part = part_path(path);
        let file =
            File::create(&part).with_context(|| format!("cannot create {}", part.display()))?;
        let target = Target::File {
            path: path.to_owned(),
            part,
            control: control_path(path),
            file,
        };
        let sink = Self::new(target, label(path), control.size, 0, hash, quiet);
        sink.record(control)?;
        Ok(sink)
    }

    /// Continues the download of `path` after the `length` bytes already in `<path>.part`.
    pub fn reopen(
        path: &Path,
        length: u64,
        total: Option<u64>,
        hash: bool,
        quiet: bool,
    ) -> Result<Self> {
        let part = part_path(path);
        let unreadable = || format!("cannot read {}", part.display());
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&part)
            .with_context(unreadable)?;
        let hasher = if hash {
            Some(hash_prefix(&mut file, length).with_context(unreadable)?)
        } else {
            None
        };
        file.seek(SeekFrom::Start(length))
            .with_context(unreadable)?;
        let target = Target::File {
            path: path.to_owned(),
            part,
            control: control_path(path),
            file,
        };
        let mut sink = Self::new(target, label(path), total, length, false, quiet);
        sink.hasher = hasher;
        Ok(sink)
    }

    fn new(
        target: Target,
        label: String,
        total: Option<u64>,
        done: u64,
        hash: bool,
        quiet: bool,
    ) -> Self {
        Self {
            target,
            written: done,
            initial: done,
            hasher: hash.then(Hasher::default),
            bar: progress::start(total, done, &label, quiet),
            label,
            quiet,
        }
    }

    pub fn written(&self) -> u64 {
        self.written
    }

    pub fn is_stdout(&self) -> bool {
        matches!(self.target, Target::Stdout(_))
    }

    pub fn write(&mut self, data: &[u8]) -> Result<()> {
        match &mut self.target {
            Target::Stdout(out) => out.write_all(data).context("cannot write to stdout")?,
            Target::File { part, file, .. } => file
                .write_all(data)
                .with_context(|| format!("cannot write {}", part.display()))?,
        }
        if let Some(hasher) = &mut self.hasher {
            hasher.update(data);
        }
        self.written += data.len() as u64;
        self.bar.inc(data.len() as u64);
        Ok(())
    }

    /// Forgets the bytes written so far, to receive the resource described by `control` from its
    /// start. Only possible for a file, or for stdout before anything was written.
    pub fn restart(&mut self, control: &Control) -> Result<()> {
        if let Target::File { part, file, .. } = &mut self.target {
            file.set_len(0)
                .and_then(|()| file.seek(SeekFrom::Start(0)))
                .with_context(|| format!("cannot truncate {}", part.display()))?;
        }
        self.record(control)?;
        self.written = 0;
        self.initial = 0;
        if self.hasher.is_some() {
            self.hasher = Some(Hasher::default());
        }
        progress::set_total(&self.bar, control.size);
        self.bar.set_position(0);
        self.bar.reset_eta();
        Ok(())
    }

    /// Adapts the progress bar once the size is known.
    pub fn set_total(&self, total: Option<u64>) {
        progress::set_total(&self.bar, total);
    }

    /// Prints a notice above the progress bar, unless quiet.
    pub fn notify(&self, message: &str) {
        if !self.quiet {
            self.bar
                .suspend(|| eprintln!("dlr: {}: {message}", self.label));
        }
    }

    /// Completes the download: checks the digest, then renames `<path>.part` to `path`. On a
    /// mismatch, the partial files are removed: resuming could not repair them.
    pub fn finish(self, expected: Option<&Sha256Digest>, elapsed: Duration) -> Result<()> {
        let paths = match self.target {
            Target::Stdout(mut out) => {
                out.flush().context("cannot write to stdout")?;
                None
            }
            Target::File {
                path,
                part,
                control,
                file,
            } => {
                file.sync_all()
                    .with_context(|| format!("cannot write {}", part.display()))?;
                drop(file);
                Some((path, part, control))
            }
        };
        if let (Some(expected), Some(hasher)) = (expected, self.hasher) {
            let actual = hasher.digest();
            if actual != *expected {
                self.bar.finish_and_clear();
                if let Some((_, part, control)) = &paths {
                    remove_if_exists(part)?;
                    remove_if_exists(control)?;
                }
                bail!("SHA-256 mismatch: expected {expected}, got {actual}");
            }
        }
        let label = match paths {
            Some((path, part, control)) => {
                fs::rename(&part, &path).with_context(|| {
                    format!("cannot rename {} to {}", part.display(), path.display())
                })?;
                remove_if_exists(&control)?;
                path.display().to_string()
            }
            None => self.label,
        };
        self.bar.finish_and_clear();
        let transferred = self.written - self.initial;
        progress::summary(&label, self.written, transferred, elapsed, self.quiet);
        Ok(())
    }

    /// Gives up. Keeps `<path>.part` when its control file allows a later run to resume it, and
    /// returns its path; otherwise removes it.
    pub fn abandon(self) -> Option<PathBuf> {
        let Target::File {
            part,
            control,
            file,
            ..
        } = self.target
        else {
            return None;
        };
        drop(file);
        if self.written > 0 && control.exists() {
            return Some(part);
        }
        let _ = fs::remove_file(&part);
        let _ = fs::remove_file(&control);
        None
    }

    /// Records the resource in the control file if it can be resumed; else removes a stale one.
    fn record(&self, control: &Control) -> Result<()> {
        let Target::File { control: path, .. } = &self.target else {
            return Ok(());
        };
        if control.validator.is_some() {
            control
                .save(path)
                .with_context(|| format!("cannot write {}", path.display()))
        } else {
            remove_if_exists(path)
        }
    }
}

/// The name shown next to the progress bar.
fn label(path: &Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}

/// Hash of the first `length` bytes of `file`.
fn hash_prefix(file: &mut File, length: u64) -> io::Result<Hasher> {
    let mut hasher = Hasher::default();
    let mut buffer = vec![0; 64 * 1024];
    file.seek(SeekFrom::Start(0))?;
    let mut prefix = file.take(length);
    loop {
        let read = prefix.read(&mut buffer)?;
        if read == 0 {
            return Ok(hasher);
        }
        hasher.update(&buffer[..read]);
    }
}

fn remove_if_exists(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => {
            Err(err).with_context(|| format!("cannot remove {}", path.display()))
        }
        _ => Ok(()),
    }
}
