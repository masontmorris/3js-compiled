use anyhow::{Context, Result, bail};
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
    collections::{HashMap, HashSet},
    pin::pin,
    rc::Rc,
    sync::{Arc, Mutex},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use crate::platform::{self, content_root::ContentRoot};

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
    object_urls: ObjectUrlOwner,
}

impl Worker {
    fn terminate(&self) {
        self.object_urls.close();
        self.stop.lock().unwrap().terminate();
    }
}

struct Script {
    url: ModuleSpecifier,
    content_root: ContentRoot,
    source: Option<String>,
    module: bool,
    name: String,
}

#[derive(Serialize)]
struct ObjectUrl<B> {
    bytes: B,
    mime: String,
}

struct StoredObjectUrl {
    owner: u64,
    blob: Arc<ObjectUrl<Vec<u8>>>,
}

#[derive(Default)]
struct ObjectUrlRegistry {
    next: u64,
    urls: HashMap<String, StoredObjectUrl>,
    owners: HashMap<u64, HashSet<String>>,
}

impl ObjectUrlRegistry {
    fn revoke(&mut self, url: &str) {
        if let Some(StoredObjectUrl { owner, .. }) = self.urls.remove(url) {
            self.owners.get_mut(&owner).unwrap().remove(url);
        }
    }
}

#[derive(Clone)]
struct ObjectUrlOwner {
    registry: Arc<Mutex<ObjectUrlRegistry>>,
    id: u64,
}

impl ObjectUrlOwner {
    fn new(registry: Arc<Mutex<ObjectUrlRegistry>>) -> Self {
        let id = {
            let mut state = registry.lock().unwrap();
            state.next += 1;
            let id = state.next;
            state.owners.insert(id, HashSet::new());
            id
        };
        Self { registry, id }
    }

    fn put(&self, url: String, blob: Arc<ObjectUrl<Vec<u8>>>) {
        let mut state = self.registry.lock().unwrap();
        if state.owners.contains_key(&self.id) {
            state.revoke(&url);
            state.owners.get_mut(&self.id).unwrap().insert(url.clone());
            state.urls.insert(
                url,
                StoredObjectUrl {
                    owner: self.id,
                    blob,
                },
            );
        }
    }

    fn close(&self) {
        let mut state = self.registry.lock().unwrap();
        if let Some(urls) = state.owners.remove(&self.id) {
            for url in urls {
                state.urls.remove(&url);
            }
        }
    }
}

pub struct Workers {
    next: u32,
    threads: HashMap<u32, Worker>,
    events: mpsc::UnboundedSender<Event>,
    inbox: Inbox<Event>,
    object_urls: ObjectUrlOwner,
}

impl Default for Workers {
    fn default() -> Self {
        Self::new(ObjectUrlOwner::new(Default::default()))
    }
}

impl Workers {
    fn new(object_urls: ObjectUrlOwner) -> Self {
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
        let object_urls = ObjectUrlOwner::new(Arc::clone(&self.object_urls.registry));
        let worker_urls = object_urls.clone();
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
                    worker_urls.clone(),
                ) && worker_stop.lock().unwrap().sender.is_some()
                {
                    outbox.error(WorkerError::new(&error, &script.url));
                }
                worker_urls.close();
                outbox.send(Event::Closed { id });
            })
            .inspect_err(|_| object_urls.close())?;
        self.next = id;
        self.threads.insert(
            id,
            Worker {
                messages,
                stop,
                thread,
                object_urls,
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
            worker.object_urls.close();
        }
    }

    pub fn shutdown(&mut self) -> Result<()> {
        self.shutdown_until(Instant::now() + SHUTDOWN)
    }

    fn shutdown_until(&mut self, deadline: Instant) -> Result<()> {
        self.object_urls.close();
        for worker in self.threads.values() {
            worker.terminate();
        }
        while !self.threads.is_empty() {
            self.reap();
            if self.threads.is_empty() {
                break;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                // A thread in a native call may not reach a V8 interrupt before exit.
                let stalled = self.threads.len();
                self.threads.clear();
                bail!("timed out shutting down {stalled} web worker(s)");
            }
            thread::sleep(left.min(Duration::from_millis(1)));
        }
        Ok(())
    }
}

impl Drop for Workers {
    fn drop(&mut self) {
        if let Err(error) = self.shutdown() {
            eprintln!("{error:#}");
        }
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
    let content_root = state.borrow::<ContentRoot>().clone();
    state.borrow_mut::<Workers>().reap();
    state
        .borrow_mut::<Workers>()
        .spawn(Script {
            url,
            content_root,
            source,
            module,
            name,
        })
        .map_err(|error| JsErrorBox::generic(format!("{error:#}")))
}

#[op2(fast)]
fn op_worker_terminate(state: &mut OpState, id: u32) {
    if let Some(worker) = state.borrow::<Workers>().threads.get(&id) {
        worker.terminate();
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
    state.borrow::<Workers>().object_urls.put(url, blob);
}

#[op2]
#[serde]
fn op_object_url_get(state: &mut OpState, #[string] url: &str) -> Option<ObjectUrl<ToJsBuffer>> {
    let blob = state
        .borrow::<Workers>()
        .object_urls
        .registry
        .lock()
        .unwrap()
        .urls
        .get(url)
        .map(|entry| Arc::clone(&entry.blob))?;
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
        .registry
        .lock()
        .unwrap()
        .revoke(url);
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

#[op2(reentrant)]
fn op_worker_run_classic<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    source: v8::Local<'s, v8::String>,
    url: v8::Local<'s, v8::String>,
) -> Option<v8::Local<'s, v8::Array>> {
    v8::tc_scope!(let scope, scope);
    let origin = v8::ScriptOrigin::new(
        scope,
        url.into(),
        0,
        0,
        false,
        0,
        None,
        false,
        false,
        false,
        None,
    );
    let script = v8::Script::compile(scope, source, Some(&origin));
    if let Some(script) = script {
        return if script.run(scope).is_some() {
            None
        } else {
            let thrown = scope.exception()?;
            Some(v8::Array::new_with_elements(scope, &[thrown]))
        };
    }
    let thrown = scope.exception()?;
    let message = scope.message()?;
    let filename = message
        .get_script_resource_name(scope)
        .unwrap_or(url.into());
    let lineno = v8::Number::new(scope, message.get_line_number(scope).unwrap_or(0) as f64);
    let colno = v8::Number::new(scope, message.get_start_column() as f64 + 1.0);
    Some(v8::Array::new_with_elements(
        scope,
        &[thrown, filename, lineno.into(), colno.into()],
    ))
}

fn read_script(url: &ModuleSpecifier, content_root: &ContentRoot) -> Result<String> {
    let path = url
        .to_file_path()
        .ok()
        .context("worker scripts must use file: or blob: URLs")?;
    let path = content_root
        .check(&path)
        .with_context(|| format!("load worker script {url}"))?;
    let bytes = std::fs::read(path).with_context(|| format!("read worker script {url}"))?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

#[op2]
#[string]
fn op_worker_import(state: &mut OpState, #[string] url: &str) -> Result<String, JsErrorBox> {
    let url = ModuleSpecifier::parse(url).map_err(JsErrorBox::from_err)?;
    read_script(&url, state.borrow::<ContentRoot>())
        .map_err(|error| JsErrorBox::generic(format!("{error:#}")))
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
        op_worker_run_classic,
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
    object_urls: ObjectUrlOwner,
) -> Result<()> {
    let Script {
        url,
        content_root,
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
    let result = runtime.block_on(async {
        let mut js = JsRuntime::try_new(RuntimeOptions {
            module_loader: Some(Rc::new(platform::Loader::new(content_root.clone()))),
            extensions: vec![scope_ext::init(), main_ext::init()],
            ..Default::default()
        })
        .context("initialize the web worker JavaScript runtime")?;
        {
            let mut control = stop.lock().unwrap();
            if control.sender.is_none() {
                return Ok(());
            }
            control.isolate = Some(js.v8_isolate().thread_safe_handle());
        }
        js.op_state().borrow_mut().put(Scope {
            inbox: Rc::new(AsyncMutex::new(inbox)),
            stop,
            outbox,
            start: Instant::now(),
        });
        js.op_state().borrow_mut().put(Workers::new(object_urls));
        js.op_state().borrow_mut().put(content_root.clone());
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
            if *module {
                let id = match source {
                    Some(source) => {
                        js.load_main_es_module_from_code(url, source.clone())
                            .await?
                    }
                    None => js.load_main_es_module(url).await?,
                };
                let evaluation = js.mod_evaluate(id);
                js.execute_script("host:worker-start", "__workerStart();")?;
                js.with_event_loop_future(Box::pin(evaluation), Default::default())
                    .await?;
            } else {
                let source = match source {
                    Some(source) => source.clone(),
                    None => read_script(url, content_root)?,
                };
                let entry = js.execute_script("host:worker-start", "__workerStart")?;
                let start = {
                    deno_core::scope!(scope, js);
                    let entry = v8::Local::new(scope, entry)
                        .try_cast::<v8::Function>()
                        .ok()
                        .context("worker bootstrap did not install its entrypoint")?;
                    let entry = v8::Global::new(scope, entry);
                    let source = v8::String::new(scope, &source).context("create worker source")?;
                    let source = v8::Global::new(scope, v8::Local::<v8::Value>::from(source));
                    JsRuntime::scoped_call_with_args(scope, &entry, &[source])
                };
                start.await?;
            }
            js.run_event_loop(Default::default()).await?;
            Ok(())
        };
        let result = match select(stopped, pin!(worker)).await {
            futures_util::future::Either::Left(_) => Ok(()),
            futures_util::future::Either::Right((result, _)) => result,
        };
        let shutdown = js
            .op_state()
            .borrow_mut()
            .borrow_mut::<Workers>()
            .shutdown();
        result.and(shutdown)
    });
    runtime.shutdown_timeout(SHUTDOWN);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shutdown_interrupts_a_running_worker_and_joins_its_thread() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut workers = Workers::default();
        let id = workers.spawn(Script {
            url: ModuleSpecifier::parse("blob:null/worker")?,
            content_root: ContentRoot::new(dir.path())?,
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
        workers.shutdown()?;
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

    #[test]
    fn shutdown_reports_a_worker_stuck_in_native_code() {
        let mut workers = Workers::default();
        let (release, blocked) = std::sync::mpsc::channel();
        let (done, finished) = std::sync::mpsc::channel();
        let thread = thread::spawn(move || {
            blocked.recv_timeout(Duration::from_secs(5)).unwrap();
            done.send(()).unwrap();
        });
        let (sender, mut stopped) = oneshot::channel();
        let (messages, _) = mpsc::unbounded();
        let object_urls = ObjectUrlOwner::new(workers.object_urls.registry.clone());
        workers.threads.insert(
            1,
            Worker {
                messages,
                stop: Arc::new(Mutex::new(Stop {
                    sender: Some(sender),
                    isolate: None,
                })),
                thread,
                object_urls,
            },
        );
        let error = workers.shutdown_until(Instant::now()).unwrap_err();
        assert_eq!(error.to_string(), "timed out shutting down 1 web worker(s)");
        assert_eq!(stopped.try_recv().unwrap(), Some(()));
        assert!(workers.threads.is_empty());
        release.send(()).unwrap();
        finished.recv_timeout(Duration::from_secs(5)).unwrap();
    }
}
