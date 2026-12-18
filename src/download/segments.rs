//! Downloads over several connections.
//!
//! The file is cut into segments, fetched in parallel with `Range` requests guarded by `If-Range`
//! and written in place in the `.part` file, which has the size of the resource from the start.
//! The first answer serves the segment at the start of the file; a connection that runs out of
//! work takes the second half of the largest remainder, so that a slow connection does not hold
//! up the end.
//!
//! A connection that fails gives its segment back, for another connection or for itself after a
//! pause; one that keeps failing stops, and the others go on. The download fails only when every
//! connection has stopped. Every few seconds, the ranges on disk are recorded in the control file,
//! after the data they describe is flushed, so that a later run resumes them.

use std::io::{self, Read};
use std::mem;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use indicatif::ProgressBar;
use ureq::http::header::{IF_RANGE, RANGE};
use ureq::http::{Response, StatusCode, Uri};
use ureq::{Agent, Body};

use super::part::{self, PartFile};
use super::ranges::RangeSet;
use super::resume::{Control, Resource, Validator};
use super::{BUFFER_SIZE, Failure, content_range};
use crate::checksum::Sha256Digest;
use crate::interrupt::{self, Interruptible, Registration};
use crate::progress::{self, Display};
use crate::request::Request;
use crate::retry;

/// Smallest remainder split for an idle connection: both halves keep at least 1 MiB, worth a new
/// request.
const MIN_SPLIT: u64 = 2 * 1024 * 1024;

/// Files up to this size take one connection: splitting them would gain little.
pub const MIN_SIZE: u64 = MIN_SPLIT;

// A chunk being written ends before the middle of any remainder a split may cut.
const _: () = assert!(BUFFER_SIZE as u64 <= MIN_SPLIT / 2);

/// How often the ranges on disk are recorded in the control file.
const RECORD_INTERVAL: Duration = Duration::from_secs(2);

/// How the connections work.
pub struct Settings<'a> {
    pub agent: &'a Agent,
    /// The headers of the command line, sent by each connection.
    pub request: &'a Request,
    pub uri: &'a Uri,
    pub connections: u32,
    pub retries: u32,
    pub retry_delay: Duration,
    pub display: &'a Display,
    /// The name of the download in notices.
    pub label: &'a str,
}

impl Settings<'_> {
    fn notify(&self, message: &str) {
        self.display
            .notice(&format!("dlr: {}: {message}", self.label));
    }
}

/// How a download over several connections ended.
pub enum Outcome {
    Done,
    /// The answers no longer fit the download, for this reason: start over.
    Restart(String),
    Failed(anyhow::Error),
}

/// A download over several connections, into a `.part` file of the full size.
pub struct Segmented {
    shared: Arc<Shared>,
    /// Bytes already there, left by an earlier run.
    initial: u64,
    display: Display,
    _registration: Registration,
}

impl Segmented {
    /// Opens `<path>.part` to receive `resource`, whose size and validator are known, and of
    /// which `done` is already there: from scratch when `done` is empty.
    pub fn open(
        path: &Path,
        resource: Resource,
        done: RangeSet,
        label: &str,
        display: &Display,
    ) -> Result<Self> {
        let (Some(size), Some(validator)) = (resource.size, resource.validator.clone()) else {
            bail!("several connections need the size and a validator of the file");
        };
        let part = if done.is_empty() {
            PartFile::create(path)?
        } else {
            PartFile::open(path)?
        };
        // Recorded before the file grows: a `.part` file of the full size must never go with a
        // control file of version 1, which would take its length for the progress.
        let control = Control {
            resource: resource.clone(),
            done: Some(done.clone()),
        };
        control
            .save(part.control())
            .with_context(|| format!("cannot write {}", part.control().display()))?;
        part.file()
            .set_len(size)
            .with_context(|| format!("cannot write {}", part.part().display()))?;
        let initial = done.covered();
        let shared = Arc::new(Shared {
            state: Mutex::new(State::new(done, size)),
            changed: Condvar::new(),
            recording: Mutex::new(false),
            bar: display.bar(Some(size), initial, label),
            part,
            resource,
            validator,
            size,
        });
        let registration = interrupt::register(shared.clone());
        Ok(Self {
            shared,
            initial,
            display: display.clone(),
            _registration: registration,
        })
    }

    /// Fetches the missing segments. `first`, the answer to a request for the whole file, serves
    /// the segment at the start of the file when it is missing.
    pub fn run(&self, settings: &Settings, first: Response<Body>) -> Outcome {
        let shared = &*self.shared;
        let connections = settings.connections.max(1) as usize;
        let first = {
            let mut state = shared.lock();
            state.running = connections;
            state.take_start().then_some(first)
        };
        thread::scope(|scope| {
            scope.spawn(|| shared.record_periodically());
            for _ in 1..connections {
                scope.spawn(|| shared.connection(settings, None));
            }
            shared.connection(settings, first);
        });
        shared.lock().outcome()
    }

    /// Completes the download: checks the digest, then renames `<path>.part` to its final name.
    /// On a mismatch, the partial files are removed: resuming could not repair them.
    pub fn finish(self, expected: Option<&Sha256Digest>, elapsed: Duration) -> Result<()> {
        let part = &self.shared.part;
        part.file()
            .sync_all()
            .with_context(|| format!("cannot write {}", part.part().display()))?;
        // Recorded too, so that Ctrl+C during the check loses nothing; a failure loses only that.
        let _ = self.shared.record();
        let actual = match expected {
            Some(_) => {
                let hasher = part::hash_prefix(part.file(), self.shared.size)
                    .with_context(|| format!("cannot read {}", part.part().display()))?;
                Some(hasher.digest())
            }
            None => None,
        };
        let (display, size) = (self.display.clone(), self.shared.size);
        let transferred = size - self.initial;
        let shared = self.close();
        shared.bar.finish_and_clear();
        if let (Some(expected), Some(actual)) = (expected, actual)
            && actual != *expected
        {
            shared.part.discard()?;
            bail!("SHA-256 mismatch: expected {expected}, got {actual}");
        }
        let label = shared.part.path().display().to_string();
        shared.part.complete()?;
        display.summary(&label, size, transferred, elapsed);
        Ok(())
    }

    /// Gives up: records the progress and keeps `<path>.part` for a later run, unless it holds
    /// nothing; returns it when kept.
    pub fn abandon(self) -> Option<PathBuf> {
        let Some(keep) = self.shared.last_record() else {
            // Ctrl+C took care of it.
            interrupt::wait();
        };
        let shared = self.close();
        shared.bar.finish_and_clear();
        if keep {
            return Some(shared.part.keep());
        }
        let _ = shared.part.discard();
        None
    }

    /// Removes `<path>.part` and its control file, to start over.
    pub fn discard(self) {
        let shared = self.close();
        shared.bar.finish_and_clear();
        let _ = shared.part.discard();
    }

    /// Takes the download back from Ctrl+C, to complete or remove it. After Ctrl+C, the handler
    /// decides: this then waits for the end of the process.
    fn close(self) -> Shared {
        let Self {
            shared,
            _registration: registration,
            ..
        } = self;
        drop(registration);
        if interrupt::requested() {
            interrupt::wait();
        }
        Arc::try_unwrap(shared).unwrap_or_else(|_| interrupt::wait())
    }
}

/// What the connections and Ctrl+C share.
struct Shared {
    part: PartFile,
    resource: Resource,
    validator: Validator,
    size: u64,
    state: Mutex<State>,
    /// Signalled when a segment ends or is given back, when a connection stops, and when the
    /// download must stop.
    changed: Condvar,
    /// Held while recording the progress; `true` once nothing more may be recorded.
    recording: Mutex<bool>,
    bar: ProgressBar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// One connection: fetches segments until none is left, or until it fails too often.
    /// `first` is the answer that serves the segment at the start of the file.
    fn connection(&self, settings: &Settings, mut first: Option<Response<Body>>) {
        let mut buffer = vec![0; BUFFER_SIZE];
        let mut retries = 0;
        loop {
            let (index, (written, result)) = match first.take() {
                Some(mut response) => {
                    let body = &mut response.body_mut().as_reader();
                    (0, self.receive(0, body, &mut buffer))
                }
                None => {
                    let Some(index) = self.next_segment() else {
                        break;
                    };
                    (index, self.fetch(settings, index, &mut buffer))
                }
            };
            let Err(failure) = result else {
                continue;
            };
            self.give_back(index);
            if written > 0 {
                retries = 0;
            }
            match failure {
                // Segments are downloads: GET requests, which can always be sent again.
                Failure::Transient { error, wait, .. } if retries < settings.retries => {
                    let delay = retry::delay(settings.retry_delay, retries, wait);
                    retries += 1;
                    let delay_text = progress::duration(delay);
                    let total = settings.retries;
                    settings.notify(&format!(
                        "{error:#}; retrying in {delay_text} ({retries} of {total})"
                    ));
                    self.pause(delay);
                }
                Failure::Transient { error, .. } | Failure::Permanent(error) => {
                    self.give_up(settings, error);
                    break;
                }
            }
        }
        self.lock().running -= 1;
        self.changed.notify_all();
    }

    /// The segment to fetch next. Waits while there is none to take; `None` once the download
    /// is over.
    fn next_segment(&self) -> Option<usize> {
        let mut state = self.lock();
        loop {
            if state.over() {
                return None;
            }
            if let Some(index) = state.take() {
                return Some(index);
            }
            state = self
                .changed
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Asks for segment `index`, then receives it. Returns the bytes written.
    fn fetch(
        &self,
        settings: &Settings,
        index: usize,
        buffer: &mut [u8],
    ) -> (u64, Result<(), Failure>) {
        let Some((start, end)) = self.bounds(index) else {
            return (0, Ok(()));
        };
        let extra = [
            (RANGE, format!("bytes={start}-{}", end - 1)),
            (IF_RANGE, self.validator.value().to_owned()),
        ];
        let sent = settings
            .request
            .send(settings.agent, settings.uri, &extra, settings.display);
        let mut response = match sent {
            Ok(response) => response,
            Err(err) => return (0, Err(Failure::request(err))),
        };
        let reason = match response.status() {
            StatusCode::PARTIAL_CONTENT => {
                let range = content_range(response.headers());
                if range.is_some_and(|range| {
                    range.start == Some(start) && range.total == Some(self.size)
                }) {
                    let body = &mut response.body_mut().as_reader();
                    return self.receive(index, body, buffer);
                }
                "the server sent an unexpected range"
            }
            StatusCode::RANGE_NOT_SATISFIABLE => "the file may have changed on the server",
            status if status.is_success() => {
                if Validator::of(response.headers()).as_ref() == Some(&self.validator) {
                    "the server ignored a range request"
                } else {
                    "the file may have changed on the server"
                }
            }
            _ => return (0, Err(Failure::status(&mut response))),
        };
        self.stop(Stop::Restart(reason.to_owned()));
        (0, Ok(()))
    }

    /// Writes `body` into segment `index` until the segment ends. Returns the bytes written.
    fn receive(
        &self,
        index: usize,
        body: &mut impl Read,
        buffer: &mut [u8],
    ) -> (u64, Result<(), Failure>) {
        let mut written = 0;
        loop {
            if interrupt::requested() {
                interrupt::wait();
            }
            let Some((at, end)) = self.bounds(index) else {
                return (written, Ok(()));
            };
            let wanted = buffer
                .len()
                .min(usize::try_from(end - at).unwrap_or(usize::MAX));
            let read = match body.read(&mut buffer[..wanted]) {
                Ok(0) => {
                    let error = anyhow!("transfer interrupted: the server closed the connection");
                    return (written, Err(Failure::transient(error)));
                }
                Ok(read) => read,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return (written, Err(Failure::body(err))),
            };
            if let Err(error) = self.part.write_at(&buffer[..read], at) {
                self.stop(Stop::Fatal(error));
                return (written, Ok(()));
            }
            self.advance(index, at, read as u64);
            written += read as u64;
        }
    }

    /// Where segment `index` goes on and ends; `None` once it is finished, or when every
    /// connection must stop.
    fn bounds(&self, index: usize) -> Option<(u64, u64)> {
        let state = self.lock();
        let segment = &state.segments[index];
        (state.stop.is_none() && segment.remaining() > 0).then_some((segment.next, segment.end))
    }

    /// Records `length` bytes written at `at`, in segment `index`.
    fn advance(&self, index: usize, at: u64, length: u64) {
        let mut state = self.lock();
        state.done.insert(at, at + length);
        let segment = &mut state.segments[index];
        segment.next = at + length;
        let finished = segment.remaining() == 0;
        if finished {
            segment.busy = false;
        }
        drop(state);
        self.bar.inc(length);
        if finished {
            self.changed.notify_all();
        }
    }

    /// Lets another connection fetch segment `index`.
    fn give_back(&self, index: usize) {
        self.lock().segments[index].busy = false;
        self.changed.notify_all();
    }

    /// Waits `delay` before trying again, or less when the download is over meanwhile.
    fn pause(&self, delay: Duration) {
        let state = self.lock();
        let _ = self
            .changed
            .wait_timeout_while(state, delay, |state| !state.over());
    }

    /// Records why a connection stops, and tells when others go on.
    fn give_up(&self, settings: &Settings, error: anyhow::Error) {
        let mut state = self.lock();
        let left = state.running - 1;
        let notice = (left > 0 && !state.over()).then(|| {
            let connections = if left == 1 {
                "connection"
            } else {
                "connections"
            };
            format!("{error:#}; going on with {left} {connections}")
        });
        state.last_error = Some(error);
        drop(state);
        if let Some(notice) = notice {
            settings.notify(&notice);
        }
    }

    /// Makes every connection stop, unless they are stopping already.
    fn stop(&self, stop: Stop) {
        let mut state = self.lock();
        if state.stop.is_none() {
            state.stop = Some(stop);
        }
        drop(state);
        self.changed.notify_all();
    }

    /// Records the progress every few seconds, while connections work.
    fn record_periodically(&self) {
        let mut state = self.lock();
        while state.running > 0 {
            let (guard, wait) = self
                .changed
                .wait_timeout_while(state, RECORD_INTERVAL, |state| state.running > 0)
                .unwrap_or_else(PoisonError::into_inner);
            state = guard;
            if wait.timed_out() {
                drop(state);
                // On failure, the control file keeps an earlier state, still true.
                let _ = self.record();
                state = self.lock();
            }
        }
    }

    /// Records the ranges on disk in the control file, unless that is over.
    fn record(&self) -> Result<()> {
        let frozen = self
            .recording
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if *frozen {
            return Ok(());
        }
        let done = self.lock().done.clone();
        self.save(done)
    }

    /// Records the progress for the last time. Returns whether the `.part` file holds anything
    /// worth keeping; `None` when this was done already.
    fn last_record(&self) -> Option<bool> {
        let mut frozen = self
            .recording
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if *frozen {
            return None;
        }
        *frozen = true;
        let done = self.lock().done.clone();
        if done.is_empty() {
            return Some(false);
        }
        // On failure, the control file keeps an earlier state, still true.
        let _ = self.save(done);
        Some(true)
    }

    /// Writes `done` in the control file. The data is flushed first, so that the control file
    /// never claims bytes that a crash could lose.
    fn save(&self, done: RangeSet) -> Result<()> {
        let part = &self.part;
        part.file()
            .sync_data()
            .with_context(|| format!("cannot write {}", part.part().display()))?;
        let control = Control {
            resource: self.resource.clone(),
            done: Some(done),
        };
        control
            .save(part.control())
            .with_context(|| format!("cannot write {}", part.control().display()))
    }
}

impl Interruptible for Shared {
    fn interrupt(&self) -> Option<PathBuf> {
        if self.last_record()? {
            return Some(self.part.part().to_owned());
        }
        self.part.remove_now();
        None
    }
}

/// Bytes `[next, end)` of the file, still to fetch.
struct Segment {
    next: u64,
    /// Moves down when an idle connection takes the second half.
    end: u64,
    /// Whether a connection is fetching it.
    busy: bool,
}

impl Segment {
    fn remaining(&self) -> u64 {
        self.end.saturating_sub(self.next)
    }
}

struct State {
    /// The ranges written to the `.part` file.
    done: RangeSet,
    /// Finished segments stay, empty, so that indices remain valid.
    segments: Vec<Segment>,
    /// Connections that have not stopped.
    running: usize,
    stop: Option<Stop>,
    /// What made the last connection give up.
    last_error: Option<anyhow::Error>,
}

/// Why every connection must stop at once.
enum Stop {
    /// The answers no longer fit the download: start over, for this reason.
    Restart(String),
    /// The `.part` file cannot be written.
    Fatal(anyhow::Error),
}

impl State {
    fn new(done: RangeSet, size: u64) -> Self {
        let segments = done
            .gaps(size)
            .into_iter()
            .map(|(next, end)| Segment {
                next,
                end,
                busy: false,
            })
            .collect();
        Self {
            done,
            segments,
            running: 0,
            stop: None,
            last_error: None,
        }
    }

    fn complete(&self) -> bool {
        self.segments.iter().all(|segment| segment.remaining() == 0)
    }

    /// Whether the connections should stop looking for work.
    fn over(&self) -> bool {
        self.stop.is_some() || self.complete()
    }

    /// Takes the segment at the start of the file, if it is missing.
    fn take_start(&mut self) -> bool {
        match self.segments.first_mut() {
            Some(segment) if segment.next == 0 && segment.remaining() > 0 => {
                segment.busy = true;
                true
            }
            _ => false,
        }
    }

    /// A segment for an idle connection: one that nobody fetches, else the second half of the
    /// largest remainder, when large enough.
    fn take(&mut self) -> Option<usize> {
        let free = self
            .segments
            .iter()
            .position(|segment| !segment.busy && segment.remaining() > 0);
        if let Some(index) = free {
            self.segments[index].busy = true;
            return Some(index);
        }
        let (index, remaining) = self
            .segments
            .iter()
            .enumerate()
            .filter(|(_, segment)| segment.busy)
            .map(|(index, segment)| (index, segment.remaining()))
            .max_by_key(|&(_, remaining)| remaining)?;
        if remaining < MIN_SPLIT {
            return None;
        }
        let segment = &mut self.segments[index];
        let middle = segment.next + remaining / 2;
        let end = mem::replace(&mut segment.end, middle);
        self.segments.push(Segment {
            next: middle,
            end,
            busy: true,
        });
        Some(self.segments.len() - 1)
    }

    fn outcome(&mut self) -> Outcome {
        match self.stop.take() {
            Some(Stop::Restart(reason)) => Outcome::Restart(reason),
            Some(Stop::Fatal(error)) => Outcome::Failed(error),
            None if self.complete() => Outcome::Done,
            None => Outcome::Failed(
                self.last_error
                    .take()
                    .unwrap_or_else(|| anyhow!("the download stopped before the end")),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1024 * 1024;

    fn segments(state: &State) -> Vec<(u64, u64, bool)> {
        let segments = state.segments.iter();
        segments.map(|s| (s.next, s.end, s.busy)).collect()
    }

    #[test]
    fn idle_connections_take_the_missing_ranges_first() {
        let mut done = RangeSet::from_range(0, MIB);
        done.insert(2 * MIB, 3 * MIB);
        let mut state = State::new(done, 6 * MIB);
        assert!(!state.take_start(), "the start of the file is there");

        assert_eq!(state.take(), Some(0));
        assert_eq!(state.take(), Some(1));
        assert_eq!(
            segments(&state),
            [(MIB, 2 * MIB, true), (3 * MIB, 6 * MIB, true)]
        );
        assert_eq!(state.take(), Some(2), "half of the 3 MiB left");
        assert_eq!(
            segments(&state)[1..],
            [
                (3 * MIB, 4 * MIB + MIB / 2, true),
                (4 * MIB + MIB / 2, 6 * MIB, true)
            ]
        );
        assert_eq!(state.take(), None, "1.5 MiB at most: not worth a request");
    }

    #[test]
    fn idle_connections_split_the_largest_remainder() {
        let mut state = State::new(RangeSet::default(), 10 * MIB);
        assert!(state.take_start());
        assert_eq!(state.take(), Some(1));
        assert_eq!(
            segments(&state),
            [(0, 5 * MIB, true), (5 * MIB, 10 * MIB, true)]
        );

        // The first connection went on, the second one failed and gave its segment back.
        state.segments[0].next = 2 * MIB;
        state.segments[1].busy = false;
        assert_eq!(state.take(), Some(1), "a free segment comes first");
        assert_eq!(state.take(), Some(2));
        assert_eq!(
            segments(&state)[1..],
            [
                (5 * MIB, 7 * MIB + MIB / 2, true),
                (7 * MIB + MIB / 2, 10 * MIB, true)
            ]
        );
    }

    #[test]
    fn the_download_is_over_once_complete_or_stopped() {
        let mut state = State::new(RangeSet::from_range(0, MIB), 2 * MIB);
        assert!(!state.over());
        state.segments[0].next = 2 * MIB;
        assert!(state.over());
        assert!(matches!(state.outcome(), Outcome::Done));

        let mut state = State::new(RangeSet::default(), MIB);
        state.stop = Some(Stop::Restart("changed".into()));
        assert!(state.over());
        assert!(matches!(state.outcome(), Outcome::Restart(reason) if reason == "changed"));

        let mut state = State::new(RangeSet::from_range(0, MIB), MIB);
        assert!(state.complete(), "nothing was missing");
        assert_eq!(state.take(), None);
    }
}
