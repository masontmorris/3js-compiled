use deno_core::{JsRuntime, OpState, RuntimeOptions, extension, op2};

mod clear_js;

pub use clear_js::{ClearPresenter, ClearProbe, RecordingPresenter};

pub const FRAME_CALLBACKS: &str = include_str!("frame-callbacks.js");

pub struct ClearColor([f64; 4]);

impl Default for ClearColor {
    fn default() -> Self {
        Self([0.0, 0.0, 0.0, 1.0])
    }
}

impl ClearColor {
    pub fn rgba(&self) -> [f64; 4] {
        self.0
    }
}

#[op2(fast)]
fn op_clear(state: &mut OpState, r: f64, g: f64, b: f64, a: f64) {
    state.borrow_mut::<ClearColor>().0 = [r, g, b, a];
}

extension!(
    clear_ext,
    ops = [op_clear],
    state = |state| state.put(ClearColor::default())
);

#[derive(Default)]
struct Callback(Option<i32>);

#[op2(nofast)]
fn op_smoke_callback(state: &mut OpState, value: i32) {
    state.borrow_mut::<Callback>().0 = Some(value);
}

extension!(
    smoke_ext,
    ops = [op_smoke_callback],
    state = |state| state.put(Callback::default())
);

pub fn run_callback() -> Result<i32, Box<dyn std::error::Error>> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let _entered = runtime.enter();
    let mut js = JsRuntime::try_new(RuntimeOptions {
        extensions: vec![smoke_ext::init()],
        ..Default::default()
    })?;
    js.execute_script("probe:callback", "Deno.core.ops.op_smoke_callback(42);")?;
    let value = js.op_state().borrow().borrow::<Callback>().0;
    value.ok_or_else(|| std::io::Error::other("script did not call Rust").into())
}
