//! Work on several chunks at once, results taken in the order the jobs were given. What is in flight is bounded by the
//! sum of the jobs' sizes. The threads here only drive: the work inside a job runs on the codec's pool. Nothing about
//! the result depends on which job ends first.
use std::collections::BTreeMap;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::Scope;

use super::R;

#[derive(Default)]
struct Gate {
    /// (size in flight, nobody takes results any more)
    state: Mutex<(usize, bool)>,
    changed: Condvar,
}

/// The giving end. Dropping it says that no more jobs come.
pub struct Push<J> {
    jobs: Sender<(u64, usize, J)>,
    gate: Arc<Gate>,
    budget: usize,
    count: u64,
}
impl<J> Push<J> {
    /// Waits until `size` fits beside what is in flight; a job alone always fits.
    pub fn push(&mut self, job: J, size: usize) -> R<()> {
        let gone = || String::from("stopped");
        let mut s = self.gate.state.lock().map_err(|_| gone())?;
        while !s.1 && s.0 != 0 && s.0 + size > self.budget {
            s = self.gate.changed.wait(s).map_err(|_| gone())?;
        }
        if s.1 {
            return Err(gone());
        }
        s.0 += size;
        drop(s);
        self.jobs.send((self.count, size, job)).map_err(|_| gone())?;
        self.count += 1;
        Ok(())
    }
}

/// The taking end.
pub struct Pull<T> {
    results: Receiver<(u64, usize, R<T>)>,
    early: BTreeMap<u64, (usize, R<T>)>,
    next: u64,
    /// Size of the result handed out last: free again when the next one is asked for.
    held: usize,
    gate: Arc<Gate>,
}
impl<T> Pull<T> {
    fn release(&mut self) {
        if let Ok(mut s) = self.gate.state.lock() {
            s.0 -= self.held;
        }
        self.held = 0;
        self.gate.changed.notify_all();
    }
    /// The next result; none when all are taken and the giving end is gone.
    pub fn next(&mut self) -> Option<R<T>> {
        self.release();
        loop {
            if let Some((size, r)) = self.early.remove(&self.next) {
                self.next += 1;
                self.held = size;
                return Some(r);
            }
            let (i, size, r) = self.results.recv().ok()?;
            self.early.insert(i, (size, r));
        }
    }
}
impl<T> Drop for Pull<T> {
    fn drop(&mut self) {
        if let Ok(mut s) = self.gate.state.lock() {
            s.1 = true;
        }
        self.gate.changed.notify_all();
    }
}

pub fn queue<'s, J: Send + 's, T: Send + 's>(
    scope: &'s Scope<'s, '_>,
    workers: usize,
    budget: usize,
    work: &'s (dyn Fn(J) -> R<T> + Sync),
) -> (Push<J>, Pull<T>) {
    let (jobs, taken) = channel::<(u64, usize, J)>();
    let (done, results) = channel();
    let taken = Arc::new(Mutex::new(taken));
    for _ in 0..workers.max(1) {
        let (taken, done) = (taken.clone(), done.clone());
        scope.spawn(move || {
            loop {
                let Ok(job) = taken.lock().map(|r| r.recv()) else { return };
                let Ok((i, size, job)) = job else { return };
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(job)))
                    .unwrap_or_else(|_| Err("a worker gave up".into()));
                if done.send((i, size, r)).is_err() {
                    return;
                }
            }
        });
    }
    let gate = Arc::new(Gate::default());
    (
        Push { jobs, gate: gate.clone(), budget, count: 0 },
        Pull { results, early: BTreeMap::new(), next: 0, held: 0, gate },
    )
}
