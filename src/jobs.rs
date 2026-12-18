//! Downloads a few at a time.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

use crate::interrupt;

/// Calls `task` on every item, from `jobs` threads at most, taking the items in order. After
/// Ctrl+C, no new item starts.
pub fn for_each<T: Sync>(items: &[T], jobs: usize, task: impl Fn(&T) + Sync) {
    let next = &AtomicUsize::new(0);
    let task = &task;
    thread::scope(|scope| {
        for _ in 0..jobs.clamp(1, items.len().max(1)) {
            scope.spawn(move || {
                while !interrupt::requested() {
                    let Some(item) = items.get(next.fetch_add(1, Ordering::Relaxed)) else {
                        break;
                    };
                    task(item);
                }
            });
        }
    });
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::time::Duration;

    use super::*;

    #[test]
    fn runs_every_item_with_at_most_jobs_at_once() {
        let (active, peak) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let seen = Mutex::new(Vec::new());
        let items: Vec<u32> = (0..10).collect();

        for_each(&items, 3, |&item| {
            let now = active.fetch_add(1, Ordering::SeqCst) + 1;
            peak.fetch_max(now, Ordering::SeqCst);
            thread::sleep(Duration::from_millis(50));
            seen.lock().unwrap().push(item);
            active.fetch_sub(1, Ordering::SeqCst);
        });

        let mut seen = seen.into_inner().unwrap();
        seen.sort_unstable();
        assert_eq!(seen, items);
        assert_eq!(peak.into_inner(), 3);
    }
}
