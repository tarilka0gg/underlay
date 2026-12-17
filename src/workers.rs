//! Drawing threads that stay alive between frames.
//!
//! Starting threads for every frame (`std::thread::scope`) cost a quarter of
//! the drawing time at full screen: each start maps a stack and each exit
//! unmaps it, and the unmaps interrupt every core that ran the process. The
//! workers here are started once and sleep on a channel between frames (no
//! spinning, so no power is spent while waiting).

use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex};

type Job = Box<dyn FnOnce() + Send + 'static>;

static WORKERS: Mutex<Vec<Sender<Job>>> = Mutex::new(Vec::new());

/// Counts jobs still running; `wait` returns when all are done.
struct Latch {
    left: Mutex<usize>,
    done: Condvar,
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

/// Marks its job finished even when the job panics.
struct Finish(Arc<Latch>);

impl Drop for Finish {
    fn drop(&mut self) {
        self.0.finish();
    }
}

fn worker(jobs: Receiver<Job>) {
    while let Ok(job) = jobs.recv() {
        job();
    }
}

/// Runs `jobs` at once: the first on this thread, the others on kept
/// workers. Returns when all have finished, so they may borrow from the caller.
pub(crate) fn run<'a>(mut jobs: Vec<Box<dyn FnOnce() + Send + 'a>>) {
    if jobs.is_empty() {
        return;
    }
    let mine = jobs.remove(0);
    let latch = Arc::new(Latch { left: Mutex::new(jobs.len()), done: Condvar::new() });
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
                let _finish = finish;
                job();
            });
            // SAFETY: `run` does not return before the latch counts this job
            // finished (`wait` below, also reached when the job panics: the
            // `Finish` guard drops during unwinding), so nothing it borrows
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
    latch.wait();
}
