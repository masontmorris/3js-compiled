use deno_core::v8;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut jitless = false;
    let mut print_flags = false;
    for arg in std::env::args_os().skip(1) {
        match arg.to_str() {
            Some("--jitless") => jitless = true,
            Some("--print-v8-flags") => print_flags = true,
            _ => return Err("usage: threejsc-clear-probe [--jitless] [--print-v8-flags]".into()),
        }
    }
    if jitless {
        v8::V8::set_flags_from_string("--jitless");
    }
    if print_flags {
        v8::V8::set_flags_from_string("--print-flag-values");
    }
    let value = threejsc_clear_probe::run_callback()?;
    println!("Rust callback received {value}");
    Ok(())
}
