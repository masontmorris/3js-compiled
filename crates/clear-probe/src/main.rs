use deno_core::v8;
use threejsc_clear_probe::{ClearProbe, RecordingPresenter};

const USAGE: &str =
    "usage: threejsc-clear-probe [--jitless] [--print-v8-flags] [--clear-js --frames N]";

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut jitless = false;
    let mut print_flags = false;
    let mut clear_js = false;
    let mut frames = None;
    let mut args = std::env::args_os().skip(1);
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--jitless") => jitless = true,
            Some("--print-v8-flags") => print_flags = true,
            Some("--clear-js") => clear_js = true,
            Some("--frames") => {
                let count = args.next().ok_or(USAGE)?;
                frames = Some(count.to_str().ok_or(USAGE)?.parse::<u32>()?);
            }
            _ => return Err(USAGE.into()),
        }
    }
    if clear_js != frames.is_some() {
        return Err(USAGE.into());
    }
    if jitless {
        v8::V8::set_flags_from_string("--jitless");
    }
    if print_flags {
        v8::V8::set_flags_from_string("--print-flag-values");
    }
    if let Some(frames) = frames {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let _entered = runtime.enter();
        let mut probe = runtime.block_on(ClearProbe::load())?;
        let mut presenter = RecordingPresenter::default();
        for frame in 0..frames {
            probe.tick(f64::from(frame) * (1000.0 / 60.0), &mut presenter)?;
        }
        for [r, g, b, a] in presenter.frames() {
            println!("clear {r} {g} {b} {a}");
        }
    } else {
        let value = threejsc_clear_probe::run_callback()?;
        println!("Rust callback received {value}");
    }
    Ok(())
}
