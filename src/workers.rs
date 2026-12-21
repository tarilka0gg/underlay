//! Drawing threads that stay alive between frames.
//!
//! Starting threads for every frame (`std::thread::scope`) cost a quarter of
//! the drawing time at full screen: each start maps a stack and each exit
//! unmaps it, and the unmaps interrupt every core that ran the process. The
//! workers here are started once and sleep on a channel between frames (no
//! spinning, so no power is spent while waiting).

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex};

type Job = Box<dyn FnOnce() + Send + 'static>;

static WORKERS: Mutex<Vec<Sender<Job>>> = Mutex::new(Vec::new());

/// Counts jobs still running; `wait` returns when all are done.
struct Latch {
    left: Mutex<usize>,
    done: Condvar,
    panicked: AtomicBool,
}

impl Latch {
    fn finish(&self) {
        let mut left = self.left.lock().unwrap_or_else(|e| e.into_inner());
        *left -= 1;
        if *left == 0 {
            self.done.notify_all();
        }
    }

    fn wait(&self) {
        let mut left = self.left.lock().unwrap_or_else(|e| e.into_inner());
        while *left > 0 {
            left = self.done.wait(left).unwrap_or_else(|e| e.into_inner());
        }
    }
}

/// Marks its job finished when dropped: also when the job panics, or is
/// dropped without running.
struct Finish(Arc<Latch>);

impl Drop for Finish {
    fn drop(&mut self) {
        self.0.finish();
    }
}

/// Waits for the jobs when dropped: also when the caller's own job panics.
struct Wait<'a>(&'a Latch);

impl Drop for Wait<'_> {
    fn drop(&mut self) {
        self.0.wait();
    }
}

fn worker(jobs: Receiver<Job>) {
    while let Ok(job) = jobs.recv() {
        job();
    }
}

/// Runs `jobs` at once: the first on this thread, the others on kept
/// workers. Returns when all have finished, so they may borrow from the caller;
/// panics (then too) when one of them did.
pub(crate) fn run<'a>(mut jobs: Vec<Box<dyn FnOnce() + Send + 'a>>) {
    if jobs.is_empty() {
        return;
    }
    let mine = jobs.remove(0);
    let latch = Arc::new(Latch { left: Mutex::new(jobs.len()), done: Condvar::new(), panicked: AtomicBool::new(false) });
    let all = Wait(&latch);
    {
        let mut workers = WORKERS.lock().unwrap_or_else(|e| e.into_inner());
        while workers.len() < jobs.len() {
            let (tx, rx) = channel::<Job>();
            let started = std::thread::Builder::new().name("underlay-draw".into()).spawn(move || worker(rx));
            if started.is_err() {
                break;
            }
            workers.push(tx);
        }
        let mut queued = Vec::new();
        for (i, job) in jobs.into_iter().enumerate() {
            let finish = Finish(Arc::clone(&latch));
            let wrapped: Box<dyn FnOnce() + Send + 'a> = Box::new(move || {
                let finish = finish;
                // caught, so the worker lives on for the next frame
                if catch_unwind(AssertUnwindSafe(job)).is_err() {
                    finish.0.panicked.store(true, Ordering::Relaxed);
                }
            });
            // SAFETY: `run` does not end, by return or by panic, before the
            // latch counts this job finished: `all` waits when dropped, and
            // `finish` is dropped after the job, so nothing the job borrows
            // is freed while it runs.
            let wrapped: Job = unsafe { std::mem::transmute::<Box<dyn FnOnce() + Send + 'a>, Job>(wrapped) };
            match workers.get(i) {
                Some(tx) => {
                    if let Err(back) = tx.send(wrapped) {
                        queued.push(back.0);
                    }
                }
                None => queued.push(wrapped),
            }
        }
        drop(workers);
        // no worker could take these: run them here
        for job in queued {
            job();
        }
    }
    mine();
    drop(all);
    assert!(!latch.panicked.load(Ordering::Relaxed), "a drawing thread panicked");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;

    #[test]
    fn a_panic_waits_for_the_other_jobs_and_reaches_the_caller() {
        for panics in 0..3 {
            let done = AtomicUsize::new(0);
            let caught = catch_unwind(AssertUnwindSafe(|| {
                run((0..3)
                    .map(|i| {
                        let done = &done;
                        Box::new(move || {
                            assert!(i != panics, "job {i}");
                            std::thread::sleep(Duration::from_millis(50));
                            done.fetch_add(1, Ordering::SeqCst);
                        }) as Box<dyn FnOnce() + Send + '_>
                    })
                    .collect());
            }));
            // the jobs borrow `done`: none may still run here
            assert_eq!(done.load(Ordering::SeqCst), 2, "job {panics} panicked");
            assert!(caught.is_err(), "job {panics}'s panic was lost");
        }
        // the workers outlive a panic: jobs still run side by side
        let ids = Mutex::new(std::collections::HashSet::new());
        run((0..3)
            .map(|_| {
                Box::new(|| {
                    ids.lock().unwrap().insert(std::thread::current().id());
                }) as Box<dyn FnOnce() + Send + '_>
            })
            .collect());
        assert_eq!(ids.into_inner().unwrap().len(), 3);
    }
}
