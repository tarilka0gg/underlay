//! Drawing threads that stay alive between frames.
//!
//! Starting threads for every frame (`std::thread::scope`) cost a quarter of
//! the drawing time at full screen: each start maps a stack and each exit
//! unmaps it, and the unmaps interrupt every core that ran the process. The
//! workers here are started once and sleep on a channel between frames (no
//! spinning, so no power is spent while waiting).

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Mutex;
use std::sync::mpsc::{Receiver, Sender, channel};

type Job<'a> = Box<dyn FnOnce() + Send + 'a>;

static WORKERS: Mutex<Vec<Sender<Job<'static>>>> = Mutex::new(Vec::new());

/// Every job holds a sender of this channel until it has finished, and sends
/// on it if it panicked. So the channel is closed when all are done, and
/// reading it to the end waits for them. Also when dropped: the caller's own
/// job may panic, and the others still borrow from it.
struct Running(Receiver<()>);

impl Running {
    /// Waits for every job; how many panicked.
    fn wait(&self) -> usize {
        self.0.iter().count()
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.wait();
    }
}

/// Senders to `n` kept workers, or to as many as could be started.
fn workers(n: usize) -> Vec<Sender<Job<'static>>> {
    let mut workers = WORKERS.lock().unwrap_or_else(|e| e.into_inner());
    while workers.len() < n {
        let (tx, rx) = channel::<Job>();
        let thread = std::thread::Builder::new().name("underlay-draw".into());
        if thread.spawn(move || rx.into_iter().for_each(|job| job())).is_err() {
            break;
        }
        workers.push(tx);
    }
    workers[..n.min(workers.len())].to_vec()
}

/// Runs `jobs` at once: the first on this thread, the others on kept
/// workers. Returns when all have finished, so they may borrow from the caller;
/// panics (then too) when one of them did.
pub(crate) fn run<'a>(mut jobs: Vec<Job<'a>>) {
    if jobs.is_empty() {
        return;
    }
    let mine = jobs.remove(0);
    let (finished, running) = channel();
    let running = Running(running);
    let mut workers = workers(jobs.len()).into_iter();
    for job in jobs {
        // one value, so that the job is gone before its sender
        let task = (job, finished.clone());
        let task: Job<'a> = Box::new(move || {
            let (job, finished) = { task };
            // caught, so the worker lives on for the next frame
            if catch_unwind(AssertUnwindSafe(job)).is_err() {
                let _ = finished.send(());
            }
        });
        // SAFETY: `run` does not end, by return or by panic, before every
        // sender is dropped (`running` waits for that), and a task drops its
        // sender after its job: nothing a job borrows is freed while it runs.
        let task: Job<'static> = unsafe { std::mem::transmute::<Job<'a>, Job<'static>>(task) };
        // no worker could take it: run it here
        match workers.next() {
            Some(worker) => {
                if let Err(back) = worker.send(task) {
                    (back.0)();
                }
            }
            None => task(),
        }
    }
    drop(finished);
    mine();
    assert!(running.wait() == 0, "a drawing thread panicked");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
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
