//! Where the bytes of a download over one connection go: a `.part` file renamed once complete, or
//! stdout. The sink also hashes the bytes and moves the progress bar.

use std::fs;
use std::io::{self, Seek, SeekFrom, StdoutLock, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use indicatif::ProgressBar;

use super::part::{self, PartFile};
use super::resume::{Control, Resource};
use crate::checksum::{Hasher, Sha256Digest};
use crate::interrupt::{self, Interruptible, Registration};
use crate::progress::{self, Display};

pub struct Sink {
    target: Target,
    written: u64,
    /// Bytes already there when the sink was opened, left by an earlier run.
    initial: u64,
    hasher: Option<Hasher>,
    bar: ProgressBar,
    display: Display,
}

enum Target {
    Stdout(StdoutLock<'static>),
    File {
        part: PartFile,
        /// Lets Ctrl+C keep or remove the `.part` file.
        _registration: Registration,
    },
}

impl Sink {
    pub fn stdout(total: Option<u64>, hash: bool, display: &Display) -> Self {
        let target = Target::Stdout(io::stdout().lock());
        Self::new(target, "stdout", total, 0, hash, display)
    }

    /// Downloads `path` from scratch into `<path>.part`, and records the resource in the control
    /// file when a validator allows resuming it later.
    pub fn create(path: &Path, resource: &Resource, hash: bool, display: &Display) -> Result<Self> {
        let target = file_target(PartFile::create(path)?);
        let sink = Self::new(target, &super::label(path), resource.size, 0, hash, display);
        sink.record(resource)?;
        Ok(sink)
    }

    /// Continues the download of `path` after the `length` bytes already in `<path>.part`.
    pub fn reopen(
        path: &Path,
        length: u64,
        total: Option<u64>,
        hash: bool,
        display: &Display,
    ) -> Result<Self> {
        let part = PartFile::open(path)?;
        let unreadable = || format!("cannot read {}", part.part().display());
        let hasher = if hash {
            Some(part::hash_prefix(part.file(), length).with_context(unreadable)?)
        } else {
            None
        };
        let mut file = part.file();
        file.seek(SeekFrom::Start(length))
            .with_context(unreadable)?;
        let label = super::label(path);
        let mut sink = Self::new(file_target(part), &label, total, length, false, display);
        sink.hasher = hasher;
        Ok(sink)
    }

    fn new(
        target: Target,
        label: &str,
        total: Option<u64>,
        done: u64,
        hash: bool,
        display: &Display,
    ) -> Self {
        Self {
            target,
            written: done,
            initial: done,
            hasher: hash.then(Hasher::default),
            bar: display.bar(total, done, label),
            display: display.clone(),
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
            Target::File { part, .. } => {
                let mut file = part.file();
                file.write_all(data)
                    .with_context(|| format!("cannot write {}", part.part().display()))?;
            }
        }
        if let Some(hasher) = &mut self.hasher {
            hasher.update(data);
        }
        self.written += data.len() as u64;
        self.bar.inc(data.len() as u64);
        Ok(())
    }

    /// Forgets the bytes written so far, to receive `resource` from its start. Only possible for
    /// a file, or for stdout before anything was written.
    pub fn restart(&mut self, resource: &Resource) -> Result<()> {
        if let Target::File { part, .. } = &self.target {
            let mut file = part.file();
            file.set_len(0)
                .and_then(|()| file.seek(SeekFrom::Start(0)))
                .with_context(|| format!("cannot truncate {}", part.part().display()))?;
        }
        self.record(resource)?;
        self.written = 0;
        self.initial = 0;
        if self.hasher.is_some() {
            self.hasher = Some(Hasher::default());
        }
        progress::set_total(&self.bar, resource.size);
        self.bar.set_position(0);
        self.bar.reset_eta();
        Ok(())
    }

    /// Adapts the progress bar once the size is known.
    pub fn set_total(&self, total: Option<u64>) {
        progress::set_total(&self.bar, total);
    }

    /// Completes the download: checks the digest, then renames `<path>.part` to `path`. On a
    /// mismatch, the partial files are removed: resuming could not repair them.
    pub fn finish(self, expected: Option<&Sha256Digest>, elapsed: Duration) -> Result<()> {
        let Self {
            target,
            written,
            initial,
            hasher,
            bar,
            display,
        } = self;
        let part = match target {
            Target::Stdout(mut out) => {
                out.flush().context("cannot write to stdout")?;
                None
            }
            Target::File {
                part,
                _registration: registration,
            } => {
                part.file()
                    .sync_all()
                    .with_context(|| format!("cannot write {}", part.part().display()))?;
                Some((part, registration))
            }
        };
        if let (Some(expected), Some(hasher)) = (expected, hasher) {
            let actual = hasher.digest();
            if actual != *expected {
                bar.finish_and_clear();
                if let Some((part, _)) = part {
                    part.discard()?;
                }
                bail!("SHA-256 mismatch: expected {expected}, got {actual}");
            }
        }
        let label = match part {
            Some((part, _registration)) => {
                let label = part.path().display().to_string();
                part.complete()?;
                label
            }
            None => "stdout".to_owned(),
        };
        bar.finish_and_clear();
        display.summary(&label, written, written - initial, elapsed);
        Ok(())
    }

    /// Gives up. Keeps `<path>.part` when its control file allows a later run to resume it, and
    /// returns its path; otherwise removes it.
    pub fn abandon(self) -> Option<PathBuf> {
        self.bar.finish_and_clear();
        let Target::File { part, .. } = self.target else {
            return None;
        };
        if self.written > 0 && part.control().exists() {
            return Some(part.keep());
        }
        let _ = part.discard();
        None
    }

    /// Records the resource in the control file if it can be resumed; else removes a stale one.
    fn record(&self, resource: &Resource) -> Result<()> {
        let Target::File { part, .. } = &self.target else {
            return Ok(());
        };
        let path = part.control();
        if resource.validator.is_some() {
            let control = Control {
                resource: resource.clone(),
                done: None,
            };
            control
                .save(path)
                .with_context(|| format!("cannot write {}", path.display()))
        } else {
            part::remove_if_exists(path)
        }
    }
}

/// The target of a download into `part`, which Ctrl+C takes care of.
fn file_target(part: PartFile) -> Target {
    let leftover = Leftover {
        part: part.part().to_owned(),
        control: part.control().to_owned(),
    };
    Target::File {
        part,
        _registration: interrupt::register(Arc::new(leftover)),
    }
}

/// What Ctrl+C does with the `.part` file of a download over one connection: as its length is
/// the progress, it is kept as is when a control file allows resuming it, and removed otherwise.
struct Leftover {
    part: PathBuf,
    control: PathBuf,
}

impl Interruptible for Leftover {
    fn interrupt(&self) -> Option<PathBuf> {
        let length = fs::metadata(&self.part).map_or(0, |metadata| metadata.len());
        if length > 0 && self.control.exists() {
            return Some(self.part.clone());
        }
        let _ = fs::remove_file(&self.part);
        let _ = fs::remove_file(&self.control);
        None
    }
}
