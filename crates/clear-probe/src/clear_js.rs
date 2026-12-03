use crate::{ClearColor, FRAME_CALLBACKS, clear_ext};
use deno_core::{JsRuntime, ModuleSpecifier, RuntimeOptions};
use std::{error::Error, io};

const CLEAR_JS: &str = include_str!("../../../examples/clear.js");

pub trait ClearPresenter {
    fn present_clear(&mut self, rgba: [f64; 4]) -> Result<(), Box<dyn Error>>;
}

#[derive(Default)]
pub struct RecordingPresenter {
    frames: Vec<[f64; 4]>,
}

impl RecordingPresenter {
    pub fn frames(&self) -> &[[f64; 4]] {
        &self.frames
    }
}

impl ClearPresenter for RecordingPresenter {
    fn present_clear(&mut self, rgba: [f64; 4]) -> Result<(), Box<dyn Error>> {
        self.frames.push(rgba);
        Ok(())
    }
}

pub struct ClearProbe {
    js: JsRuntime,
}

impl ClearProbe {
    /// Loads the embedded entry. Keep the probe on one thread with an entered Tokio runtime.
    pub async fn load() -> Result<Self, Box<dyn Error>> {
        let mut js = JsRuntime::try_new(RuntimeOptions {
            extensions: vec![clear_ext::init()],
            ..Default::default()
        })?;
        js.execute_script("probe:frame-callbacks", FRAME_CALLBACKS)?;
        let specifier = ModuleSpecifier::parse("probe:/examples/clear.js")?;
        let id = js
            .load_main_es_module_from_code(&specifier, CLEAR_JS)
            .await?;
        let evaluation = js.mod_evaluate(id);
        js.run_event_loop(Default::default()).await?;
        evaluation.await?;
        Ok(Self { js })
    }

    /// Runs the queued callbacks at the caller's elapsed timestamp, then presents their color.
    pub fn tick(
        &mut self,
        now_ms: f64,
        presenter: &mut impl ClearPresenter,
    ) -> Result<(), Box<dyn Error>> {
        if !now_ms.is_finite() || now_ms < 0.0 {
            return Err(
                io::Error::new(io::ErrorKind::InvalidInput, "invalid frame timestamp").into(),
            );
        }
        self.js.execute_script(
            "probe:tick",
            format!(
                "runAnimationFrameCallbacks(() => {now_ms}, error => {{ throw error; }}, () => Deno.core.ops.op_run_microtasks());"
            ),
        )?;
        let rgba = self.js.op_state().borrow().borrow::<ClearColor>().rgba();
        presenter.present_clear(rgba)
    }
}
