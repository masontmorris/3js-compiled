//! A named thread that works through one job at a time, at most one job behind its caller.

use anyhow::{Result, anyhow, bail};
use std::{
    any::Any,
    sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender},
    thread::JoinHandle,
    time::{Duration, Instant},
};

pub const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);
pub const FRAME_TIMEOUT: Duration = Duration::from_secs(10);

pub fn join_until<T>(
    thread: &mut Option<JoinHandle<T>>,
    deadline: Instant,
    name: &str,
) -> Result<Option<T>> {
    let Some(handle) = thread.as_ref() else {
        return Ok(None);
    };
    while !handle.is_finished() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            bail!("timed out shutting down the {name} thread");
        }
        std::thread::sleep(left.min(Duration::from_millis(1)));
    }
    thread
        .take()
        .unwrap()
        .join()
        .map(Some)
        .map_err(|panic| anyhow!("{name} thread panicked: {}", message(&*panic)))
}

pub struct Worker<J, D> {
    name: String,
    jobs: Option<SyncSender<J>>,
    done: Receiver<D>,
    thread: Option<JoinHandle<Result<()>>>,
    job_deadline: Option<Instant>,
    timeout: Duration,
    shutdown_deadline: Option<Instant>,
}

impl<J: Send + 'static, D: Send + 'static> Worker<J, D> {
    /// Starts a thread that builds its state with `init` and runs `work` on each job.
    pub fn spawn<S>(
        name: &str,
        init: impl FnOnce() -> Result<S> + Send + 'static,
        work: impl FnMut(&mut S, J) -> Result<D> + Send + 'static,
    ) -> Result<Self> {
        Self::spawn_with_shutdown(name, init, work, |_| Ok(()))
    }

    pub fn spawn_with_shutdown<S>(
        name: &str,
        init: impl FnOnce() -> Result<S> + Send + 'static,
        work: impl FnMut(&mut S, J) -> Result<D> + Send + 'static,
        shutdown: impl FnOnce(&mut S) -> Result<()> + Send + 'static,
    ) -> Result<Self> {
        Self::with_timeout(name, FRAME_TIMEOUT, init, work, shutdown)
    }

    fn with_timeout<S>(
        name: &str,
        timeout: Duration,
        init: impl FnOnce() -> Result<S> + Send + 'static,
        mut work: impl FnMut(&mut S, J) -> Result<D> + Send + 'static,
        shutdown: impl FnOnce(&mut S) -> Result<()> + Send + 'static,
    ) -> Result<Self> {
        let (jobs, received) = mpsc::sync_channel::<J>(1);
        let (finished, done) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                let mut state = init()?;
                let result = (|| {
                    for job in received {
                        if finished.send(work(&mut state, job)?).is_err() {
                            break;
                        }
                    }
                    Ok(())
                })();
                let closed = shutdown(&mut state);
                result.and(closed)
            })?;
        Ok(Self {
            name: name.into(),
            jobs: Some(jobs),
            done,
            thread: Some(thread),
            job_deadline: None,
            timeout,
            shutdown_deadline: None,
        })
    }

    /// Waits for the job in flight, hands `job` to the thread, and returns the finished job's
    /// result, or `None` when no job was in flight.
    pub fn submit(&mut self, job: J) -> Result<Option<D>> {
        let done = self.finish(None)?;
        let sent = self.jobs.as_ref().map(|jobs| jobs.try_send(job));
        if !matches!(sent, Some(Ok(()))) {
            return Err(self.stopped());
        }
        self.job_deadline = Some(Instant::now() + self.timeout);
        Ok(done)
    }

    /// Waits for the job in flight, then joins the thread.
    pub fn close(&mut self) -> Result<Option<D>> {
        let deadline = self.begin_shutdown();
        let done = self.finish(Some(deadline));
        let joined = self.join();
        done.and_then(|done| joined.map(|()| done))
    }

    fn finish(&mut self, limit: Option<Instant>) -> Result<Option<D>> {
        let Some(deadline) = self.job_deadline.take() else {
            return Ok(None);
        };
        let deadline = limit.map_or(deadline, |limit| deadline.min(limit));
        match self
            .done
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
            Ok(done) => Ok(Some(done)),
            Err(RecvTimeoutError::Disconnected) => Err(self.stopped()),
            Err(RecvTimeoutError::Timeout) => {
                self.begin_shutdown();
                bail!(
                    "timed out waiting for the {} thread to finish its job",
                    self.name
                );
            }
        }
    }

    fn stopped(&mut self) -> anyhow::Error {
        match self.join() {
            Ok(()) => anyhow!("{} thread stopped", self.name),
            Err(error) => error,
        }
    }
}

impl<J, D> Worker<J, D> {
    pub fn job_time_left(&self) -> Duration {
        self.job_deadline.map_or(Duration::ZERO, |at| {
            at.saturating_duration_since(Instant::now())
        })
    }

    fn begin_shutdown(&mut self) -> Instant {
        self.jobs = None;
        *self
            .shutdown_deadline
            .get_or_insert_with(|| Instant::now() + self.timeout.min(SHUTDOWN_TIMEOUT))
    }

    fn join(&mut self) -> Result<()> {
        let deadline = self.begin_shutdown();
        match join_until(&mut self.thread, deadline, &self.name)? {
            Some(result) => {
                result.map_err(|error| error.context(format!("{} thread failed", self.name)))
            }
            None => Ok(()),
        }
    }

    pub fn has_thread(&self) -> bool {
        self.thread.is_some()
    }
}

impl<J, D> Drop for Worker<J, D> {
    fn drop(&mut self) {
        if let Err(error) = self.join() {
            eprintln!("{error:#}");
        }
    }
}

fn message(panic: &(dyn Any + Send)) -> &str {
    panic
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("unknown panic")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    struct Dropped(Arc<AtomicBool>);
    impl Drop for Dropped {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    #[test]
    fn results_return_in_order_one_job_behind() -> Result<()> {
        let mut worker = Worker::spawn(
            "test",
            || Ok(0),
            |count: &mut u32, job: u32| {
                *count += 1;
                Ok((job, *count))
            },
        )?;
        assert_eq!(worker.submit(10)?, None);
        assert_eq!(worker.submit(11)?, Some((10, 1)));
        assert_eq!(worker.submit(12)?, Some((11, 2)));
        assert_eq!(worker.close()?, Some((12, 3)));
        Ok(())
    }

    #[test]
    fn close_finishes_the_last_job_and_joins_the_thread() -> Result<()> {
        let dropped = Arc::new(AtomicBool::new(false));
        let mut worker = Worker::spawn(
            "test",
            {
                let dropped = dropped.clone();
                move || Ok(Dropped(dropped))
            },
            |_: &mut Dropped, job: u32| {
                std::thread::sleep(std::time::Duration::from_millis(50));
                Ok(job)
            },
        )?;
        worker.submit(1)?;
        assert_eq!(worker.close()?, Some(1));
        assert!(
            dropped.load(Ordering::SeqCst),
            "the thread still owns its state"
        );
        Ok(())
    }

    #[test]
    fn an_error_ends_the_thread_and_reaches_the_caller() -> Result<()> {
        let mut worker = Worker::spawn(
            "render",
            || Ok(()),
            |_: &mut (), job: u32| {
                if job == 2 {
                    bail!("capture failed");
                }
                Ok(job)
            },
        )?;
        worker.submit(1)?;
        worker.submit(2)?;
        let error = worker.submit(3).unwrap_err();
        assert_eq!(format!("{error:#}"), "render thread failed: capture failed");
        Ok(())
    }

    #[test]
    fn a_panic_ends_the_thread_and_reaches_the_caller() -> Result<()> {
        let mut worker = Worker::spawn(
            "render",
            || Ok(()),
            |_: &mut (), job: u32| {
                assert!(job != 2, "replay invariant broken");
                Ok(job)
            },
        )?;
        worker.submit(1)?;
        worker.submit(2)?;
        let error = worker.close().unwrap_err();
        assert_eq!(
            error.to_string(),
            "render thread panicked: replay invariant broken"
        );
        Ok(())
    }

    #[test]
    fn a_failed_start_reaches_the_caller() -> Result<()> {
        let mut worker = Worker::spawn(
            "render",
            || -> Result<()> { bail!("no adapter") },
            |_: &mut (), job: u32| Ok(job),
        )?;
        let error = worker.close().unwrap_err();
        assert_eq!(format!("{error:#}"), "render thread failed: no adapter");
        Ok(())
    }

    #[test]
    fn a_shutdown_failure_reaches_the_caller() -> Result<()> {
        let mut worker = Worker::spawn_with_shutdown(
            "render",
            || Ok(()),
            |_: &mut (), job: u32| Ok(job),
            |_| Err(anyhow!("device drain failed")),
        )?;
        worker.submit(1)?;
        let error = worker.close().unwrap_err();
        assert_eq!(
            format!("{error:#}"),
            "render thread failed: device drain failed"
        );
        Ok(())
    }

    #[test]
    fn dropping_the_worker_joins_the_thread() -> Result<()> {
        let dropped = Arc::new(AtomicBool::new(false));
        let mut worker = Worker::spawn(
            "test",
            {
                let dropped = dropped.clone();
                move || Ok(Dropped(dropped))
            },
            |_: &mut Dropped, job: u32| Ok(job),
        )?;
        worker.submit(1)?;
        drop(worker);
        assert!(dropped.load(Ordering::SeqCst));
        Ok(())
    }

    #[test]
    fn a_stalled_job_times_out_and_no_more_work_is_accepted() -> Result<()> {
        let (release, blocked) = mpsc::channel();
        let mut worker = Worker::with_timeout(
            "render",
            Duration::from_millis(25),
            move || Ok(blocked),
            |blocked, job: u32| {
                blocked.recv_timeout(SHUTDOWN_TIMEOUT)?;
                Ok(job)
            },
            |_| Ok(()),
        )?;
        worker.submit(1)?;
        let error = worker.submit(2).unwrap_err();
        assert_eq!(
            error.to_string(),
            "timed out waiting for the render thread to finish its job"
        );
        assert!(worker.jobs.is_none());
        assert!(worker.has_thread());
        assert!(
            worker
                .close()
                .unwrap_err()
                .to_string()
                .contains("timed out shutting down")
        );
        release.send(())?;
        join_until(
            &mut worker.thread,
            Instant::now() + SHUTDOWN_TIMEOUT,
            "render",
        )?
        .unwrap()?;
        Ok(())
    }
}
