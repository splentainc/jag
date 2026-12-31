//! A bounded pool that decodes images off the render thread.
//!
//! Each image used to get a thread of its own, so a list of N new images
//! started N threads at once, each holding a decoded bitmap in flight. The
//! pool runs at most one decoder per core, as Flutter's worker pool does:
//! decoding is CPU work, so more threads than cores finish no sooner. Decoders
//! start only when work is queued and no idle one can take it, and exit after
//! [`IDLE_EXIT`] without work, so an idle app keeps none.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

type Job = Box<dyn FnOnce() + Send + 'static>;

/// How long a decoder waits for more work before it exits.
const IDLE_EXIT: Duration = Duration::from_secs(10);

/// Run `job` on a decoder thread.
pub(crate) fn submit(job: impl FnOnce() + Send + 'static) {
    static POOL: OnceLock<Pool> = OnceLock::new();
    POOL.get_or_init(|| {
        let cores = std::thread::available_parallelism().map_or(1, |cores| cores.get());
        Pool::new(cores, IDLE_EXIT)
    })
    .submit(Box::new(job));
}

#[derive(Clone)]
struct Pool(Arc<Shared>);

struct Shared {
    state: Mutex<State>,
    work: Condvar,
    max_threads: usize,
    idle_exit: Duration,
}

#[derive(Default)]
struct State {
    queue: VecDeque<Job>,
    threads: usize,
    idle: usize,
}

impl Pool {
    fn new(max_threads: usize, idle_exit: Duration) -> Self {
        Self(Arc::new(Shared {
            state: Mutex::default(),
            work: Condvar::new(),
            max_threads: max_threads.max(1),
            idle_exit,
        }))
    }

    fn submit(&self, job: Job) {
        let mut state = self
            .0
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        state.queue.push_back(job);
        // More work queued than idle decoders to take it: add one, up to the cap.
        if state.queue.len() > state.idle && state.threads < self.0.max_threads {
            state.threads += 1;
            let pool = self.clone();
            let spawned = std::thread::Builder::new()
                .name("jag-decode".into())
                .spawn(move || pool.run());
            if spawned.is_err() {
                state.threads -= 1;
                if state.threads == 0 {
                    // No decoder at all: decode on a plain thread, as before.
                    if let Some(job) = state.queue.pop_back() {
                        drop(state);
                        std::thread::spawn(job);
                        return;
                    }
                }
            }
        }
        drop(state);
        self.0.work.notify_one();
    }

    fn run(&self) {
        let mut state = self
            .0
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        loop {
            if let Some(job) = state.queue.pop_front() {
                drop(state);
                job();
                state = self
                    .0
                    .state
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                continue;
            }
            state.idle += 1;
            let (next, wait) = self
                .0
                .work
                .wait_timeout(state, self.0.idle_exit)
                .unwrap_or_else(|poison| poison.into_inner());
            state = next;
            state.idle -= 1;
            if wait.timed_out() && state.queue.is_empty() {
                state.threads -= 1;
                return;
            }
        }
    }

    #[cfg(test)]
    fn threads(&self) -> usize {
        self.0.state.lock().map_or(0, |state| state.threads)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::time::Instant;

    /// Queue `jobs` decodes that each wait, up to a deadline, until `wanted`
    /// run at once, so the peak shows how many the pool runs in parallel
    /// without depending on how the machine schedules the test.
    fn burst(pool: &Pool, jobs: usize, wanted: usize) -> usize {
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let (done, finished) = mpsc::channel();
        for _ in 0..jobs {
            let (active, peak, done) = (active.clone(), peak.clone(), done.clone());
            pool.submit(Box::new(move || {
                let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now, Ordering::SeqCst);
                let deadline = Instant::now() + Duration::from_secs(2);
                while peak.load(Ordering::SeqCst) < wanted && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(1));
                }
                active.fetch_sub(1, Ordering::SeqCst);
                let _ = done.send(std::thread::current().name().map(str::to_owned));
            }));
        }
        for _ in 0..jobs {
            let name = finished
                .recv_timeout(Duration::from_secs(10))
                .expect("every queued decode runs");
            assert_eq!(name.as_deref(), Some("jag-decode"));
        }
        peak.load(Ordering::SeqCst)
    }

    #[test]
    fn a_burst_runs_in_parallel_up_to_the_cap_and_no_further() {
        let pool = Pool::new(4, Duration::from_secs(5));
        // Fewer than 4 at once would be lost parallelism; more, a broken cap.
        let peak = burst(&pool, 16, 4);
        assert_eq!(peak, 4, "a burst should use every allowed decoder at once");
        assert!(pool.threads() <= 4);
    }

    #[test]
    fn idle_decoders_exit_and_come_back_for_new_work() {
        let pool = Pool::new(3, Duration::from_millis(50));
        burst(&pool, 6, 3);
        let deadline = Instant::now() + Duration::from_secs(2);
        while pool.threads() > 0 {
            assert!(Instant::now() < deadline, "idle decoders never exited");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(burst(&pool, 3, 3), 3);
    }

    #[test]
    fn the_shared_pool_runs_decodes() {
        let (done, finished) = mpsc::channel();
        submit(move || {
            let _ = done.send(std::thread::current().name().map(str::to_owned));
        });
        let name = finished
            .recv_timeout(Duration::from_secs(5))
            .expect("the decode runs");
        assert_eq!(name.as_deref(), Some("jag-decode"));
    }
}
