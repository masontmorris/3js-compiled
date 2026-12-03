use std::process::Command;

fn run(jitless: bool) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_threejsc-clear-probe"));
    command.arg("--print-v8-flags");
    if jitless {
        command.arg("--jitless");
    }
    let output = command.output().expect("launch the probe");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stdout}\n{stderr}");
    let flags: Vec<_> = stdout
        .lines()
        .filter(|line| matches!(*line, "--jitless" | "--no-jitless"))
        .collect();
    assert_eq!(flags, [if jitless { "--jitless" } else { "--no-jitless" }]);
    assert!(
        stdout
            .lines()
            .any(|line| line == "Rust callback received 42")
    );
}

#[test]
fn default_v8_calls_rust() {
    run(false);
}

#[test]
fn jitless_v8_calls_rust() {
    run(true);
}
