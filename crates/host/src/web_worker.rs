use anyhow::{Context, Result};
use deno_core::{
    JsRuntime, ModuleSpecifier, OpState, RuntimeOptions, ToJsBuffer,
    error::{CoreError, CoreErrorKind, JsError},
    extension, op2, v8,
};
use deno_error::JsErrorBox;
use futures_channel::{mpsc, oneshot};
use futures_util::{StreamExt, future::select, lock::Mutex as AsyncMutex};
use serde::{Deserialize, Serialize};
use std::{
    cell::RefCell,
    collections::HashMap,
    pin::pin,
    rc::Rc,
    sync::{Arc, Mutex},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use crate::platform;

const BOOTSTRAP: &str = "threejsc:/platform/worker_scope.js";
const SHUTDOWN: Duration = Duration::from_millis(500);

type Inbox<T> = Rc<AsyncMutex<mpsc::UnboundedReceiver<T>>>;

#[derive(Deserialize, Serialize)]
struct WorkerError {
    message: String,
    filename: String,
    lineno: i64,
    colno: i64,
}

impl WorkerError {
    fn new(error: &anyhow::Error, url: &ModuleSpecifier) -> Self {
        let js = error
            .downcast_ref::<Box<JsError>>()
            .map(Box::as_ref)
            .or_else(|| {
                let error = error.downcast_ref::<CoreError>()?;
                match &*error.0 {
                    CoreErrorKind::Js(js) => Some(js.as_ref()),
                    _ => None,
                }
            });
        let frame = js.and_then(|error| error.frames.first());
        Self {
            message: js.map_or_else(
                || format!("{error:#}"),
                |error| error.exception_message.clone(),
            ),
            filename: frame
                .and_then(|frame| frame.file_name.clone())
                .unwrap_or_else(|| url.to_string()),
            lineno: frame
                .and_then(|frame| frame.line_number)
                .unwrap_or_default(),
            colno: frame
                .and_then(|frame| frame.column_number)
                .unwrap_or_default(),
        }
    }
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum Event {
    Message { id: u32, data: ToJsBuffer },
    Error { id: u32, error: WorkerError },
    Closed { id: u32 },
}

#[derive(Clone)]
struct Outbox {
    id: u32,
    events: mpsc::UnboundedSender<Event>,
}

impl Outbox {
    fn send(&self, event: Event) {
        let _ = self.events.unbounded_send(event);
    }

    fn error(&self, error: WorkerError) {
        self.send(Event::Error { id: self.id, error });
    }
}

struct Stop {
    sender: Option<oneshot::Sender<()>>,
    isolate: Option<v8::IsolateHandle>,
}

impl Stop {
    fn close(&mut self) {
        if let Some(sender) = self.sender.take() {
            let _ = sender.send(());
        }
    }

    fn terminate(&mut self) {
        self.close();
        if let Some(isolate) = self.isolate.take() {
            isolate.terminate_execution();
        }
    }
}

struct Worker {
    messages: mpsc::UnboundedSender<Vec<u8>>,
    stop: Arc<Mutex<Stop>>,
    thread: JoinHandle<()>,
}

struct Script {
    url: ModuleSpecifier,
    source: Option<String>,
    module: bool,
    name: String,
}

#[derive(Serialize)]
struct ObjectUrl<B> {
    bytes: B,
    mime: String,
}

type ObjectUrls = Arc<Mutex<HashMap<String, Arc<ObjectUrl<Vec<u8>>>>>>;

pub struct Workers {
    next: u32,
    threads: HashMap<u32, Worker>,
    events: mpsc::UnboundedSender<Event>,
    inbox: Inbox<Event>,
    object_urls: ObjectUrls,
}

impl Default for Workers {
    fn default() -> Self {
        Self::new(ObjectUrls::default())
    }
}

impl Workers {
    fn new(object_urls: ObjectUrls) -> Self {
        let (events, inbox) = mpsc::unbounded();
        Self {
            next: 0,
            threads: HashMap::new(),
            events,
            inbox: Rc::new(AsyncMutex::new(inbox)),
            object_urls,
        }
    }

    fn spawn(&mut self, script: Script) -> Result<u32> {
        let id = self.next.checked_add(1).context("too many workers")?;
        let (messages, inbox) = mpsc::unbounded();
        let (sender, stopped) = oneshot::channel();
        let stop = Arc::new(Mutex::new(Stop {
            sender: Some(sender),
            isolate: None,
        }));
        let worker_stop = Arc::clone(&stop);
        let object_urls = Arc::clone(&self.object_urls);
        let outbox = Outbox {
            id,
            events: self.events.clone(),
        };
        let thread = thread::Builder::new()
            .name("web worker".into())
            .spawn(move || {
                if let Err(error) = run(
                    &script,
                    inbox,
                    stopped,
                    worker_stop.clone(),
                    outbox.clone(),
                    object_urls,
                ) && worker_stop.lock().unwrap().sender.is_some()
                {
                    outbox.error(WorkerError::new(&error, &script.url));
                }
                outbox.send(Event::Closed { id });
            })?;
        self.next = id;
        self.threads.insert(
            id,
            Worker {
                messages,
                stop,
                thread,
            },
        );
        Ok(id)
    }

    fn reap(&mut self) {
        for (_, worker) in self
            .threads
            .extract_if(|_, worker| worker.thread.is_finished())
        {
            let _ = worker.thread.join();
        }
    }

    pub fn shutdown(&mut self) {
        for worker in self.threads.values() {
            worker.stop.lock().unwrap().terminate();
        }
        let deadline = Instant::now() + SHUTDOWN;
        while !self.threads.is_empty() {
            self.reap();
            if Instant::now() >= deadline {
                // A thread in a native call may not reach a V8 interrupt before exit.
                self.threads.clear();
                break;
            }
            if !self.threads.is_empty() {
                thread::sleep(Duration::from_millis(1));
            }
        }
    }
}

impl Drop for Workers {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[op2]
fn op_worker_spawn(
    state: &mut OpState,
    #[string] url: &str,
    #[string] source: Option<String>,
    module: bool,
    #[string] name: String,
) -> Result<u32, JsErrorBox> {
    let url = ModuleSpecifier::parse(url).map_err(JsErrorBox::from_err)?;
    state.borrow_mut::<Workers>().reap();
    state
        .borrow_mut::<Workers>()
        .spawn(Script {
            url,
            source,
            module,
            name,
        })
        .map_err(|error| JsErrorBox::generic(format!("{error:#}")))
}

#[op2(fast)]
fn op_worker_terminate(state: &mut OpState, id: u32) {
    if let Some(worker) = state.borrow::<Workers>().threads.get(&id) {
        worker.stop.lock().unwrap().terminate();
    }
}

#[op2(fast)]
fn op_worker_post(state: &mut OpState, id: u32, #[buffer] data: &[u8]) {
    if let Some(worker) = state.borrow::<Workers>().threads.get(&id) {
        let _ = worker.messages.unbounded_send(data.to_vec());
    }
}

#[op2]
#[serde]
async fn op_worker_next(state: Rc<RefCell<OpState>>) -> Option<Event> {
    let inbox = Rc::clone(&state.borrow().borrow::<Workers>().inbox);
    let event = inbox.lock().await.next().await;
    state.borrow_mut().borrow_mut::<Workers>().reap();
    event
}

#[op2(fast)]
fn op_object_url_put(
    state: &mut OpState,
    #[string] url: String,
    #[buffer] bytes: &[u8],
    #[string] mime: String,
) {
    let blob = Arc::new(ObjectUrl {
        bytes: bytes.to_vec(),
        mime,
    });
    state
        .borrow::<Workers>()
        .object_urls
        .lock()
        .unwrap()
        .insert(url, blob);
}

#[op2]
#[serde]
fn op_object_url_get(state: &mut OpState, #[string] url: &str) -> Option<ObjectUrl<ToJsBuffer>> {
    let blob = state
        .borrow::<Workers>()
        .object_urls
        .lock()
        .unwrap()
        .get(url)
        .cloned()?;
    Some(ObjectUrl {
        bytes: blob.bytes.clone().into(),
        mime: blob.mime.clone(),
    })
}

#[op2(fast)]
fn op_object_url_revoke(state: &mut OpState, #[string] url: &str) {
    state
        .borrow::<Workers>()
        .object_urls
        .lock()
        .unwrap()
        .remove(url);
}

extension!(
    main_ext,
    ops = [
        op_worker_spawn,
        op_worker_terminate,
        op_worker_post,
        op_worker_next,
        op_object_url_put,
        op_object_url_get,
        op_object_url_revoke
    ]
);

struct Scope {
    inbox: Inbox<Vec<u8>>,
    stop: Arc<Mutex<Stop>>,
    outbox: Outbox,
    start: Instant,
}

#[op2]
#[serde]
async fn op_worker_receive(state: Rc<RefCell<OpState>>) -> Option<ToJsBuffer> {
    let inbox = Rc::clone(&state.borrow().borrow::<Scope>().inbox);
    inbox.lock().await.next().await.map(Into::into)
}

#[op2(fast)]
fn op_worker_send(state: &mut OpState, #[buffer] data: &[u8]) {
    let scope = state.borrow::<Scope>();
    if scope.stop.lock().unwrap().sender.is_some() {
        scope.outbox.send(Event::Message {
            id: scope.outbox.id,
            data: data.to_vec().into(),
        });
    }
}

#[op2(fast)]
fn op_worker_close(state: &mut OpState) {
    state.borrow::<Scope>().stop.lock().unwrap().close();
}

#[op2]
fn op_worker_error(state: &mut OpState, #[serde] error: WorkerError) {
    state.borrow::<Scope>().outbox.error(error);
}

fn read_script(url: &ModuleSpecifier) -> Result<String> {
    let path = url
        .to_file_path()
        .ok()
        .context("worker scripts must use file: or blob: URLs")?;
    let bytes = std::fs::read(path).with_context(|| format!("read worker script {url}"))?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

#[op2]
#[string]
fn op_worker_import(#[string] url: &str) -> Result<String, JsErrorBox> {
    let url = ModuleSpecifier::parse(url).map_err(JsErrorBox::from_err)?;
    read_script(&url).map_err(|error| JsErrorBox::generic(format!("{error:#}")))
}

#[op2(fast)]
fn op_worker_now(state: &mut OpState) -> f64 {
    state.borrow::<Scope>().start.elapsed().as_secs_f64() * 1000.0
}

#[op2(fast)]
fn op_worker_log(#[string] text: &str) {
    eprintln!("{text}");
}

extension!(
    scope_ext,
    ops = [
        op_worker_receive,
        op_worker_send,
        op_worker_close,
        op_worker_error,
        op_worker_import,
        op_worker_now,
        op_worker_log
    ]
);

fn run(
    script: &Script,
    inbox: mpsc::UnboundedReceiver<Vec<u8>>,
    stopped: oneshot::Receiver<()>,
    stop: Arc<Mutex<Stop>>,
    outbox: Outbox,
    object_urls: ObjectUrls,
) -> Result<()> {
    let Script {
        url,
        source,
        module,
        name,
    } = script;
    if stop.lock().unwrap().sender.is_none() {
        return Ok(());
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let mut js = JsRuntime::new(RuntimeOptions {
            module_loader: Some(Rc::new(platform::Loader::new())),
            extensions: vec![scope_ext::init(), main_ext::init()],
            ..Default::default()
        });
        {
            let mut control = stop.lock().unwrap();
            if control.sender.is_none() {
                return Ok(());
            }
            control.isolate = Some(js.v8_isolate().thread_safe_handle());
        }
        js.op_state().borrow_mut().put(Scope {
            inbox: Rc::new(AsyncMutex::new(inbox)),
            stop: Arc::clone(&stop),
            outbox: outbox.clone(),
            start: Instant::now(),
        });
        js.op_state().borrow_mut().put(Workers::new(object_urls));
        let worker = async {
            let config = serde_json::json!({"href": url.as_str(), "name": name, "module": module});
            js.execute_script(
                "host:worker-config",
                format!("globalThis.__workerConfig = {config};"),
            )?;
            let id = js
                .load_side_es_module(&ModuleSpecifier::parse(BOOTSTRAP)?)
                .await?;
            let evaluation = js.mod_evaluate(id);
            js.with_event_loop_future(Box::pin(evaluation), Default::default())
                .await?;
            let entry_evaluation = if *module {
                let id = match source {
                    Some(source) => {
                        js.load_main_es_module_from_code(url, source.clone())
                            .await?
                    }
                    None => js.load_main_es_module(url).await?,
                };
                Some(js.mod_evaluate(id))
            } else {
                let source = match source {
                    Some(source) => source.clone(),
                    None => read_script(url)?,
                };
                if let Err(error) = js.execute_script(url.to_string(), source) {
                    if stop.lock().unwrap().sender.is_none() {
                        return Ok(());
                    }
                    outbox.error(WorkerError::new(&error.into(), url));
                }
                None
            };
            js.execute_script("host:worker-start", "__workerStart();")?;
            if let Some(evaluation) = entry_evaluation {
                js.with_event_loop_future(Box::pin(evaluation), Default::default())
                    .await?;
            }
            js.run_event_loop(Default::default()).await?;
            Ok(())
        };
        let result = match select(stopped, pin!(worker)).await {
            futures_util::future::Either::Left(_) => Ok(()),
            futures_util::future::Either::Right((result, _)) => result,
        };
        js.op_state()
            .borrow_mut()
            .borrow_mut::<Workers>()
            .shutdown();
        result
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shutdown_interrupts_a_running_worker_and_joins_its_thread() -> Result<()> {
        let mut workers = Workers::default();
        let id = workers.spawn(Script {
            url: ModuleSpecifier::parse("blob:null/worker")?,
            source: Some("postMessage('running'); for (;;) {}".into()),
            module: false,
            name: String::new(),
        })?;
        let inbox = Rc::clone(&workers.inbox);
        let start = Instant::now();
        loop {
            if let Ok(event) = inbox.try_lock().unwrap().try_recv() {
                assert!(matches!(event, Event::Message { id: actual, .. } if actual == id));
                break;
            }
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "worker did not start"
            );
            thread::sleep(Duration::from_millis(1));
        }
        let started = Instant::now();
        workers.shutdown();
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(
            matches!(
                inbox.try_lock().unwrap().try_recv(),
                Ok(Event::Closed { id: actual }) if actual == id
            ),
            "worker did not exit before the shutdown deadline"
        );
        assert!(workers.threads.is_empty());
        Ok(())
    }
}
