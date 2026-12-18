//! Clean stop on Ctrl+C: the partial downloads that can resume are saved, the others removed,
//! and dlr exits with code 130. A second Ctrl+C exits at once.

use std::path::PathBuf;
use std::process;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;

use crate::progress::Display;

/// Exit code after Ctrl+C: 128 + SIGINT, as shells report it.
pub const EXIT_CODE: i32 = 130;

static REQUESTED: AtomicBool = AtomicBool::new(false);
static NEXT_ID: AtomicU64 = AtomicU64::new(0);
static ACTIVE: Mutex<Vec<(u64, Arc<dyn Interruptible>)>> = Mutex::new(Vec::new());

/// A download in progress, that knows what to leave behind on Ctrl+C.
pub trait Interruptible: Send + Sync {
    /// Saves what a later run can resume and removes the rest; returns the partial file kept.
    fn interrupt(&self) -> Option<PathBuf>;
}

/// Whether Ctrl+C was pressed: downloads then start no new work.
pub fn requested() -> bool {
    REQUESTED.load(Ordering::SeqCst)
}

/// Handles Ctrl+C from now on, and termination signals on Unix. Installing the handler only
/// fails in odd environments; Ctrl+C then stops dlr the usual way.
pub fn install(display: Display) {
    let _ = ctrlc::set_handler(move || {
        if REQUESTED.swap(true, Ordering::SeqCst) {
            process::exit(EXIT_CODE);
        }
        // Clean up on another thread, so that a second Ctrl+C still gets through.
        let display = display.clone();
        thread::spawn(move || {
            let kept = interrupt_all();
            display.stop();
            eprintln!("dlr: interrupted");
            for part in kept {
                eprintln!(
                    "dlr: partial download kept in {}, run the same command again to resume",
                    part.display()
                );
            }
            process::exit(EXIT_CODE);
        });
    });
}

/// Never returns: for a thread that must leave a download alone while Ctrl+C saves it, before
/// ending the process.
pub fn wait() -> ! {
    loop {
        thread::park();
    }
}

/// Keeps a download among those Ctrl+C takes care of, until dropped.
pub struct Registration(u64);

pub fn register(entry: Arc<dyn Interruptible>) -> Registration {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    active().push((id, entry));
    Registration(id)
}

impl Drop for Registration {
    fn drop(&mut self) {
        active().retain(|(id, _)| *id != self.0);
    }
}

fn active() -> MutexGuard<'static, Vec<(u64, Arc<dyn Interruptible>)>> {
    ACTIVE.lock().unwrap_or_else(PoisonError::into_inner)
}

fn interrupt_all() -> Vec<PathBuf> {
    let entries: Vec<_> = active()
        .iter()
        .map(|(_, entry)| Arc::clone(entry))
        .collect();
    entries
        .iter()
        .filter_map(|entry| entry.interrupt())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Probe(AtomicBool);

    impl Interruptible for Probe {
        fn interrupt(&self) -> Option<PathBuf> {
            self.0.store(true, Ordering::SeqCst);
            Some(PathBuf::from("probe.part"))
        }
    }

    #[test]
    fn registered_downloads_are_interrupted_until_dropped() {
        let probe = Arc::new(Probe(AtomicBool::new(false)));
        let registration = register(probe.clone());
        assert!(interrupt_all().contains(&PathBuf::from("probe.part")));
        assert!(probe.0.swap(false, Ordering::SeqCst));

        drop(registration);
        interrupt_all();
        assert!(!probe.0.load(Ordering::SeqCst));
    }
}
