use deno_core::{JsRuntime, RuntimeOptions};
use threejsc_clear_probe::{ClearColor, FRAME_CALLBACKS, clear_ext};

fn with_frame_callbacks(test: impl FnOnce(&mut JsRuntime)) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let _entered = runtime.enter();
    let mut js = JsRuntime::new(RuntimeOptions {
        extensions: vec![clear_ext::init()],
        ..Default::default()
    });
    js.execute_script("probe:frame-callbacks", FRAME_CALLBACKS)
        .unwrap();
    test(&mut js);
}

fn rgba(js: &JsRuntime) -> [f64; 4] {
    js.op_state().borrow().borrow::<ClearColor>().rgba()
}

#[test]
fn requeued_callbacks_wait_for_the_next_tick() {
    with_frame_callbacks(|js| {
        assert_eq!(rgba(js), [0.0, 0.0, 0.0, 1.0]);
        js.execute_script(
            "probe:setup",
            r#"
const tick = now => runAnimationFrameCallbacks(() => now, error => { throw error; }, () => {});
requestAnimationFrame(now => {
  setClearColor(now, 0.25, 0.5);
  requestAnimationFrame(now => setClearColor(now, 0.5, 0.25, 0.75));
});
"#,
        )
        .unwrap();
        js.execute_script("probe:first-tick", "tick(16.5)").unwrap();
        assert_eq!(rgba(js), [16.5, 0.25, 0.5, 1.0]);
        js.execute_script("probe:next-tick", "tick(33)").unwrap();
        assert_eq!(rgba(js), [33.0, 0.5, 0.25, 0.75]);
        js.execute_script("probe:empty-tick", "tick(50)").unwrap();
        assert_eq!(rgba(js), [33.0, 0.5, 0.25, 0.75]);
    });
}

#[test]
fn cancellation_reporting_and_checkpoints_preserve_callback_order() {
    with_frame_callbacks(|js| {
        js.execute_script(
            "probe:callback-order",
            r#"
const events = [];
let now = 100;
requestAnimationFrame(timestamp => {
  events.push(timestamp);
  Promise.resolve().then(() => {
    events.push("job");
    cancelAnimationFrame(duringFrame);
  });
  throw new Error("frame error");
});
const beforeFrame = requestAnimationFrame(() => events.push("ran before-frame cancellation"));
cancelAnimationFrame(beforeFrame);
const duringFrame = requestAnimationFrame(() => events.push("ran in-frame cancellation"));
requestAnimationFrame(timestamp => events.push(timestamp));
runAnimationFrameCallbacks(
  () => now++,
  error => events.push(error.message),
  () => Deno.core.ops.op_run_microtasks(),
);
if (JSON.stringify(events) !== JSON.stringify([100, "frame error", "job", 100]) || now !== 101) {
  throw new Error(JSON.stringify({ events, now }));
}
"#,
        )
        .unwrap();
    });
}
