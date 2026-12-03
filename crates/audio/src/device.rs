//! Output devices: `--audio-device <name>`, and following the system's default device as it changes.

use std::{
    io,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use cpal::traits::{DeviceTrait, HostTrait};
use web_audio_api::context::AudioContext;
use web_audio_api::media_devices::{MediaDeviceInfoKind, enumerate_devices_sync};

use crate::shutdown;

/// The engine's sink id for the output device named `name`, or `"none"`, which renders with no device at all. The name
/// is the one Windows shows, such as `Speakers (Steam Streaming Speakers)`, or the engine's whole label, which adds
/// the device type and interface. A name that matches no output, or several, is an error.
pub fn sink_for(name: &str) -> Result<String, String> {
    if name == "none" {
        return Ok("none".into());
    }
    let outputs: Vec<_> = enumerate_devices_sync()
        .into_iter()
        .filter(|d| d.kind() == MediaDeviceInfoKind::AudioOutput)
        .collect();
    let names = |label: &str| {
        label == name
            || label
                .strip_prefix(name)
                .is_some_and(|rest| rest.starts_with(" [") || rest.starts_with(" via "))
    };
    let matches: Vec<_> = outputs.iter().filter(|d| names(d.label())).collect();
    match matches.as_slice() {
        [device] => Ok(device.device_id().to_owned()),
        _ => {
            let labels: Vec<_> = outputs.iter().map(|d| format!("{:?}", d.label())).collect();
            Err(format!(
                "{} audio outputs match {name:?}, not one; the outputs are {}",
                matches.len(),
                labels.join(", ")
            ))
        }
    }
}

fn default_output() -> Option<String> {
    cpal::default_host()
        .default_output_device()?
        .description()
        .ok()
        .map(|d| d.to_string())
}

type Contexts = Mutex<Vec<Weak<AudioContext>>>;
type Stop = Vec<Arc<AudioContext>>;

/// Owns the default-device watcher and the shutdown of its followed streams.
pub struct Followed {
    contexts: Arc<Contexts>,
    stop: Option<Sender<Stop>>,
    stopping: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Followed {
    fn spawn<F>(period: Duration, init: impl FnOnce() -> F + Send + 'static) -> io::Result<Self>
    where
        F: FnMut(&Contexts, &AtomicBool),
    {
        let contexts = Arc::new(Contexts::default());
        let registered = contexts.clone();
        let (stop, stopped) = mpsc::channel();
        let stopping = Arc::new(AtomicBool::new(false));
        let requested = stopping.clone();
        let thread = thread::Builder::new()
            .name("audio-default-device".into())
            .spawn(move || watch(period, &stopped, &registered, &requested, init()))?;
        Ok(Self {
            contexts,
            stop: Some(stop),
            stopping,
            thread: Some(thread),
        })
    }

    pub fn registration(&self) -> impl Fn(&Arc<AudioContext>) + use<> {
        let contexts = Arc::downgrade(&self.contexts);
        move |context| {
            if let Some(contexts) = contexts.upgrade() {
                contexts.lock().unwrap().push(Arc::downgrade(context));
            }
        }
    }

    /// Stops polling and waits for the followed streams to close. If a native backend call
    /// stalls, the watcher is detached and still owns the requested stream cleanup.
    pub fn close(&mut self, timeout: Duration) -> io::Result<()> {
        if let Some(stop) = self.stop.take() {
            self.stopping.store(true, Ordering::Release);
            let contexts = self
                .contexts
                .lock()
                .unwrap()
                .iter()
                .filter_map(Weak::upgrade)
                .collect();
            let _ = stop.send(contexts);
        }
        if let Some(thread) = self.thread.take() {
            shutdown::join(thread, timeout, "audio-default-device")?;
        }
        Ok(())
    }
}

impl Drop for Followed {
    fn drop(&mut self) {
        if let Err(error) = self.close(shutdown::TIMEOUT) {
            eprintln!("{error}");
        }
    }
}

fn watch(
    period: Duration,
    stopped: &Receiver<Stop>,
    contexts: &Contexts,
    stopping: &AtomicBool,
    mut poll: impl FnMut(&Contexts, &AtomicBool),
) {
    loop {
        match stopped.recv_timeout(period) {
            Ok(contexts) => {
                for context in contexts {
                    context.close_sync();
                    context.set_render_observer(None);
                }
                return;
            }
            Err(RecvTimeoutError::Disconnected) => return,
            Err(RecvTimeoutError::Timeout) if !stopping.load(Ordering::Acquire) => {
                poll(contexts, stopping)
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
}

/// Polls the default output device every `period` and moves every followed context to a new default. `log` gets one
/// line per move, and one per failure until the default changes again. A default whose move failed for any context is
/// retried each poll for the contexts not yet on it.
pub fn follow_default(
    period: Duration,
    log: impl Fn(String) + Send + 'static,
) -> io::Result<Followed> {
    Followed::spawn(period, move || {
        let mut applied = default_output();
        let mut reported = None;
        move |contexts: &Contexts, stopping: &AtomicBool| {
            let next = default_output();
            if next == applied || next.is_none() {
                return;
            }
            let report = reported != next;
            reported.clone_from(&next);
            let label = next.clone().unwrap_or_default();
            let Ok(sink) = sink_for(&label) else {
                if report {
                    log(format!(
                        "audio: the default output changed to {label:?}, which has no sink id"
                    ));
                }
                return;
            };
            // A move can wait seconds on a stopped stream, so the list is not held while contexts register.
            let targets: Vec<_> = {
                let mut contexts = contexts.lock().unwrap();
                contexts.retain(|c| c.strong_count() > 0);
                contexts.iter().filter_map(Weak::upgrade).collect()
            };
            let mut moved = true;
            for context in &targets {
                if stopping.load(Ordering::Acquire) {
                    return;
                }
                if context.sink_id() == sink {
                    continue;
                }
                match context.set_sink_id_sync(sink.clone()) {
                    Ok(()) => log(format!(
                        "audio: moved a context to the new default output {label:?}"
                    )),
                    Err(e) => {
                        moved = false;
                        if report {
                            log(format!(
                                "audio: could not move a context to the new default output {label:?}: {e}"
                            ));
                        }
                    }
                }
            }
            if moved {
                applied = next;
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use web_audio_api::context::{AudioContextOptions, AudioContextState, BaseAudioContext};

    struct Notify(Sender<()>);

    impl Drop for Notify {
        fn drop(&mut self) {
            let _ = self.0.send(());
        }
    }

    #[test]
    fn close_wakes_and_joins_a_sleeping_follower() -> io::Result<()> {
        let (started, ready) = mpsc::channel();
        let (finished, done) = mpsc::channel();
        let mut follower = Followed::spawn(Duration::from_secs(60), move || {
            let finished = Notify(finished);
            started.send(()).unwrap();
            move |_: &Contexts, _: &AtomicBool| {
                let _ = &finished;
                panic!("the follower polled instead of stopping");
            }
        })?;
        ready.recv_timeout(shutdown::TIMEOUT).unwrap();
        let context = Arc::new(AudioContext::new(AudioContextOptions {
            sink_id: "none".into(),
            ..AudioContextOptions::default()
        }));
        follower.registration()(&context);
        follower.close(shutdown::TIMEOUT)?;
        done.try_recv().unwrap();
        assert_eq!(context.state(), AudioContextState::Closed);
        Ok(())
    }

    #[test]
    fn close_times_out_during_an_in_flight_poll() -> io::Result<()> {
        let (started, ready) = mpsc::channel();
        let (release, blocked) = mpsc::channel();
        let (finished, done) = mpsc::channel();
        let mut follower = Followed::spawn(Duration::ZERO, move || {
            let finished = Notify(finished);
            move |_: &Contexts, _: &AtomicBool| {
                let _ = &finished;
                started.send(()).unwrap();
                blocked.recv_timeout(shutdown::TIMEOUT).unwrap();
            }
        })?;
        ready.recv_timeout(shutdown::TIMEOUT).unwrap();
        let error = follower.close(Duration::ZERO).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        release.send(()).unwrap();
        done.recv_timeout(shutdown::TIMEOUT).unwrap();
        Ok(())
    }
}
