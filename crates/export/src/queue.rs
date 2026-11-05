//! A FIFO of export jobs run on worker threads with bounded
//! parallelism: `submit` returns an id, progress arrives as [`Event`]s
//! on one channel, [`ExportQueue::cancel`] stops a job (a queued one
//! never starts; a running one stops at its next phase boundary), and
//! [`ExportQueue::wait_all`] blocks until the queue drains.
//!
//! The per-job work is injectable ([`ExportQueue::with_runner`]) so
//! tests drive the queue without real PDFs or videos; production
//! callers use [`ExportQueue::new`], which runs the real
//! [`run_job`](crate::run_job) pipeline.

use std::collections::{HashMap, VecDeque};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;

use serde::Serialize;

use crate::{CancelToken, ExportError, ExportJob, Progress, run_job};
use scoreline_compositing::ComposeStats;

/// The work one worker thread performs per job. Injectable for tests;
/// [`ExportQueue::new`] installs the real pipeline.
pub type Runner = dyn Fn(&ExportJob, &CancelToken, &mut dyn FnMut(Progress))
    -> Result<ComposeStats, ExportError>
    + Send
    + Sync;

/// How a job ended, as reported in [`Event::Finished`]. The message on
/// `Failed` is the formatted [`ExportError`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum Outcome {
    Completed,
    Failed(String),
    Cancelled,
}

/// A job's lifecycle state — coarse on purpose: failures carry their
/// message through [`Event::Finished`]/[`Outcome`], and compose
/// progress through [`Event::Progress`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum JobStatus {
    Queued,
    Running,
    Completed,
    Failed,
    Cancelled,
}

/// Everything the queue wants a listener to know, in order.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub enum Event {
    /// A worker picked the job up.
    Started(u64),
    /// A phase inside the job began or finished.
    Progress(u64, Progress),
    /// The job left the queue for good.
    Finished(u64, Outcome),
}

struct PendingJob {
    id: u64,
    job: ExportJob,
    cancel: CancelToken,
}

struct JobRecord {
    status: JobStatus,
    cancel: CancelToken,
}

#[derive(Default)]
struct State {
    pending: VecDeque<PendingJob>,
    jobs: HashMap<u64, JobRecord>,
    next_id: u64,
    /// Workers currently inside a runner.
    active: usize,
    shutdown: bool,
}

struct Shared {
    runner: Arc<Runner>,
    state: Mutex<State>,
    signal: Condvar,
    // Mutex wraps the channel end so `Shared` stays Sync and the whole
    // queue can live in shared app state (Tauri's managed state). The
    // lock is never held across blocking work — mpsc sends don't block.
    events: Mutex<Sender<Event>>,
}

/// A batch export queue. Clone-free shared handle: all methods take
/// `&self`; drop it to shut the workers down.
pub struct ExportQueue {
    shared: Arc<Shared>,
    workers: Vec<JoinHandle<()>>,
}

impl ExportQueue {
    /// A queue running the real export pipeline, one job at a time —
    /// the pipeline is memory-heavy (page images, video frames), so
    /// parallel exports are opt-in via [`ExportQueue::with_runner`].
    /// Returns the queue and the channel its events arrive on.
    pub fn new() -> (Self, Receiver<Event>) {
        Self::with_runner(Arc::new(run_job), 1)
    }

    /// A queue with an injected runner and worker count (minimum one).
    pub fn with_runner(runner: Arc<Runner>, workers: usize) -> (Self, Receiver<Event>) {
        let (events, receiver) = channel();
        let shared = Arc::new(Shared {
            runner,
            state: Mutex::new(State::default()),
            signal: Condvar::new(),
            events: Mutex::new(events),
        });
        let mut handles = Vec::new();
        for _ in 0..workers.max(1) {
            let shared = Arc::clone(&shared);
            handles.push(std::thread::spawn(move || worker(shared)));
        }
        (
            ExportQueue {
                shared,
                workers: handles,
            },
            receiver,
        )
    }

    /// Enqueues a job and returns its id (0, 1, 2, … in submit order).
    pub fn submit(&self, job: ExportJob) -> u64 {
        let mut state = self.lock();
        let id = state.next_id;
        state.next_id += 1;
        let cancel = CancelToken::default();
        state.jobs.insert(
            id,
            JobRecord {
                status: JobStatus::Queued,
                cancel: cancel.clone(),
            },
        );
        state.pending.push_back(PendingJob {
            id,
            job,
            cancel,
        });
        drop(state);
        self.shared.signal.notify_one();
        id
    }

    /// Cancels a job. Queued: it never starts (and reports
    /// [`Outcome::Cancelled`] right away). Running: it stops at its
    /// next phase boundary. Unknown or already-finished ids return
    /// `false`.
    pub fn cancel(&self, id: u64) -> bool {
        let mut state = self.lock();
        let Some(record) = state.jobs.get_mut(&id) else {
            return false;
        };
        record.cancel.cancel();
        if record.status == JobStatus::Queued {
            record.status = JobStatus::Cancelled;
            state
                .pending
                .iter()
                .position(|pending| pending.id == id)
                .map(|at| state.pending.remove(at));
            let _ = self
                .shared
                .events
                .lock()
                .expect("event channel")
                .send(Event::Finished(id, Outcome::Cancelled));
        }
        drop(state);
        self.shared.signal.notify_all();
        true
    }

    /// A job's current state, or `None` for unknown ids.
    pub fn status(&self, id: u64) -> Option<JobStatus> {
        self.lock().jobs.get(&id).map(|record| record.status)
    }

    /// Blocks until every submitted job has finished (or was
    /// cancelled). Failed jobs count as finished.
    pub fn wait_all(&self) {
        let mut state = self.lock();
        while !state.pending.is_empty() || state.active > 0 {
            state = self
                .shared
                .signal
                .wait(state)
                .expect("queue state poisoned");
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.shared.state.lock().expect("queue state poisoned")
    }
}

impl Drop for ExportQueue {
    fn drop(&mut self) {
        {
            let mut state = self.lock();
            state.shutdown = true;
        }
        self.shared.signal.notify_all();
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

/// Takes jobs until the queue shuts down, running each through the
/// runner and reporting the outcome.
fn worker(shared: Arc<Shared>) {
    'worker: loop {
        let entry = {
            let mut state = shared.state.lock().expect("queue state poisoned");
            let entry = loop {
                match state.pending.pop_front() {
                    Some(pending) => break pending,
                    None if state.shutdown => break 'worker,
                    None => {
                        state = shared
                            .signal
                            .wait(state)
                            .expect("queue state poisoned");
                    }
                }
            };
            let record = state
                .jobs
                .get_mut(&entry.id)
                .expect("submitted jobs are tracked");
            record.status = JobStatus::Running;
            state.active += 1;
            entry
        };
        shared.signal.notify_all();
        let _ = shared
            .events
            .lock()
            .expect("event channel")
            .send(Event::Started(entry.id));

        let outcome = match (shared.runner)(&entry.job, &entry.cancel, &mut |progress| {
            let _ = shared
                .events
                .lock()
                .expect("event channel")
                .send(Event::Progress(entry.id, progress));
        }) {
            Ok(_) => Outcome::Completed,
            Err(ExportError::Cancelled) => Outcome::Cancelled,
            Err(error) => Outcome::Failed(error.to_string()),
        };

        let mut state = shared.state.lock().expect("queue state poisoned");
        state.active -= 1;
        if let Some(record) = state.jobs.get_mut(&entry.id) {
            record.status = match outcome {
                Outcome::Completed => JobStatus::Completed,
                Outcome::Failed(_) => JobStatus::Failed,
                Outcome::Cancelled => JobStatus::Cancelled,
            };
        }
        let _ = shared
            .events
            .lock()
            .expect("event channel")
            .send(Event::Finished(entry.id, outcome));
        shared.signal.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ExportError, ExportJob};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    fn job(name: &str) -> ExportJob {
        ExportJob {
            score: PathBuf::from(name),
            ..ExportJob::default()
        }
    }

    fn stats() -> ComposeStats {
        ComposeStats {
            frames_written: 1,
            seconds: 1.0,
            size: (2, 2),
        }
    }

    fn drain(receiver: &Receiver<Event>) -> Vec<Event> {
        receiver.try_iter().collect()
    }

    #[test]
    fn single_worker_runs_jobs_in_submit_order() {
        let order = Arc::new(Mutex::new(Vec::new()));
        let runner_order = Arc::clone(&order);
        let runner: Arc<Runner> = Arc::new(move |job: &ExportJob, _, _| {
            runner_order
                .lock()
                .expect("order")
                .push(job.score.clone());
            std::thread::sleep(Duration::from_millis(20));
            Ok(stats())
        });
        let (queue, events) = ExportQueue::with_runner(runner, 1);

        for name in ["a", "b", "c"] {
            queue.submit(job(name));
        }
        queue.wait_all();

        for id in 0..3 {
            assert_eq!(queue.status(id), Some(JobStatus::Completed));
        }
        drop(queue); // shutdown first: no more events coming

        assert_eq!(
            *order.lock().expect("order"),
            ["a", "b", "c"].map(PathBuf::from).to_vec(),
            "one worker → FIFO"
        );
        let events = drain(&events);
        for id in 0..3 {
            assert!(events.contains(&Event::Started(id)));
            assert!(events.contains(&Event::Finished(id, Outcome::Completed)));
        }
    }

    #[test]
    fn parallelism_never_exceeds_the_worker_count() {
        let (peak, current) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let (runner_peak, runner_current) = (Arc::clone(&peak), Arc::clone(&current));
        let runner: Arc<Runner> = Arc::new(move |_, _, _| {
            let now = runner_current.fetch_add(1, Ordering::SeqCst) + 1;
            runner_peak.fetch_max(now, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(100));
            runner_current.fetch_sub(1, Ordering::SeqCst);
            Ok(stats())
        });
        let (queue, _events) = ExportQueue::with_runner(runner, 2);

        for _ in 0..3 {
            queue.submit(job("x"));
        }
        queue.wait_all();

        assert_eq!(peak.load(Ordering::SeqCst), 2, "two workers ran together");
    }

    #[test]
    fn cancelling_a_queued_job_stops_it_from_ever_starting() {
        let ran = Arc::new(AtomicUsize::new(0));
        let runner_ran = Arc::clone(&ran);
        let runner: Arc<Runner> = Arc::new(move |_, _, _| {
            runner_ran.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(120));
            Ok(stats())
        });
        let (queue, events) = ExportQueue::with_runner(runner, 1);

        queue.submit(job("slow first"));
        let second = queue.submit(job("never runs"));
        assert!(queue.cancel(second), "queued job cancels");
        queue.wait_all();

        assert_eq!(ran.load(Ordering::SeqCst), 1, "only the first job ran");
        assert_eq!(queue.status(second), Some(JobStatus::Cancelled));
        drop(queue);
        assert!(drain(&events).contains(&Event::Finished(second, Outcome::Cancelled)));
    }

    #[test]
    fn cancelling_a_running_job_stops_it_at_a_phase_boundary() {
        let go = Arc::new(AtomicBool::new(false));
        let runner_go = Arc::clone(&go);
        let runner: Arc<Runner> = Arc::new(move |_, cancel, on_progress| {
            // Hold the job "running" until the test has observed
            // Started, then walk phases until cancelled.
            while !runner_go.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(5));
            }
            for _ in 0..50 {
                if cancel.is_cancelled() {
                    return Err(ExportError::Cancelled);
                }
                on_progress(Progress::AlignStarted);
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(stats())
        });
        let (queue, events) = ExportQueue::with_runner(runner, 1);
        let id = queue.submit(job("phased"));

        // Wait for Started, then cancel mid-run.
        loop {
            match events.recv().expect("events flow") {
                Event::Started(started) if started == id => break,
                _ => continue,
            }
        }
        go.store(true, Ordering::SeqCst);
        assert!(queue.cancel(id), "running job accepts the cancel request");
        queue.wait_all();

        assert_eq!(queue.status(id), Some(JobStatus::Cancelled));
        drop(queue);
        assert!(drain(&events).contains(&Event::Finished(id, Outcome::Cancelled)));
    }

    #[test]
    fn a_failed_job_is_reported_and_does_not_block_the_queue() {
        let fail_first = Arc::new(AtomicBool::new(true));
        let runner_fail = Arc::clone(&fail_first);
        let runner: Arc<Runner> = Arc::new(move |_, _, _| {
            if runner_fail.swap(false, Ordering::SeqCst) {
                return Err(ExportError::NoNotes);
            }
            Ok(stats())
        });
        let (queue, events) = ExportQueue::with_runner(runner, 1);

        let first = queue.submit(job("empty score"));
        let second = queue.submit(job("good score"));
        queue.wait_all();

        assert_eq!(queue.status(first), Some(JobStatus::Failed));
        assert_eq!(queue.status(second), Some(JobStatus::Completed));
        drop(queue);
        let events = drain(&events);
        assert!(events.contains(&Event::Finished(
            first,
            Outcome::Failed(ExportError::NoNotes.to_string())
        )));
        assert!(events.contains(&Event::Finished(second, Outcome::Completed)));
    }
}
