use std::{
    io::{self, ErrorKind},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

pub(crate) const TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) fn join<T>(thread: JoinHandle<T>, timeout: Duration, name: &str) -> io::Result<T> {
    let started = Instant::now();
    while !thread.is_finished() {
        let left = timeout.saturating_sub(started.elapsed());
        if left.is_zero() {
            return Err(io::Error::new(
                ErrorKind::TimedOut,
                format!("timed out shutting down the {name} thread"),
            ));
        }
        thread::sleep(left.min(Duration::from_millis(1)));
    }
    thread
        .join()
        .map_err(|_| io::Error::other(format!("{name} thread panicked")))
}
