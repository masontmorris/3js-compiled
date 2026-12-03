use std::{
    error::Error,
    fmt,
    sync::mpsc::{self, Receiver, RecvTimeoutError},
    time::{Duration, Instant},
};

pub const GPU_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug)]
pub enum WaitError {
    Timeout,
    CallbackDropped,
    Poll(wgpu::PollError),
    Map(wgpu::BufferAsyncError),
}

impl fmt::Display for WaitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Timeout => write!(f, "timed out waiting for the GPU"),
            Self::CallbackDropped => write!(f, "the GPU dropped the buffer mapping callback"),
            Self::Poll(error) => fmt::Display::fmt(error, f),
            Self::Map(error) => fmt::Display::fmt(error, f),
        }
    }
}

impl Error for WaitError {}

fn remaining(deadline: Instant) -> Result<Duration, WaitError> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(WaitError::Timeout);
    }
    Ok(remaining)
}

pub fn wait_for_gpu(device: &wgpu::Device, deadline: Instant) -> Result<(), WaitError> {
    device
        .poll(wgpu::PollType::Wait {
            submission_index: None,
            timeout: Some(remaining(deadline)?),
        })
        .map(|_| ())
        .map_err(|error| match error {
            wgpu::PollError::Timeout => WaitError::Timeout,
            error => WaitError::Poll(error),
        })
}

fn mapping_result(
    results: &Receiver<Result<(), wgpu::BufferAsyncError>>,
    deadline: Instant,
) -> Result<(), WaitError> {
    results
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .map_err(|error| match error {
            RecvTimeoutError::Timeout => WaitError::Timeout,
            RecvTimeoutError::Disconnected => WaitError::CallbackDropped,
        })?
        .map_err(WaitError::Map)
}

/// Maps the slice, cancelling the request on failure so the caller may use the buffer again.
pub fn map_buffer(
    device: &wgpu::Device,
    slice: wgpu::BufferSlice<'_>,
    mode: wgpu::MapMode,
    deadline: Instant,
) -> Result<(), WaitError> {
    remaining(deadline)?;
    let (send, results) = mpsc::channel();
    slice.map_async(mode, move |result| {
        let _ = send.send(result);
    });
    let result = wait_for_gpu(device, deadline).and_then(|()| mapping_result(&results, deadline));
    if result.is_err() {
        slice.buffer().unmap();
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_poll_and_mapping_wait_share_a_deadline() {
        let (send, results) = mpsc::channel();
        let deadline = Instant::now();
        assert!(matches!(remaining(deadline), Err(WaitError::Timeout)));
        assert!(matches!(
            mapping_result(&results, deadline),
            Err(WaitError::Timeout)
        ));
        send.send(Ok(())).unwrap();
        assert!(mapping_result(&results, deadline).is_ok());
        drop(send);
        assert!(matches!(
            mapping_result(&results, deadline),
            Err(WaitError::CallbackDropped)
        ));
    }
}
