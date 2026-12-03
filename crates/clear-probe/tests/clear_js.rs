use std::{
    fs, io,
    path::PathBuf,
    process::{self, Command},
    sync::atomic::{AtomicUsize, Ordering},
};

struct EmptyDir(PathBuf);

impl EmptyDir {
    fn new() -> io::Result<Self> {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir();
        loop {
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = root.join(format!("threejsc-clear-probe-{}-{id}", process::id()));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
    }
}

impl Drop for EmptyDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run(jitless: bool) {
    let cwd = EmptyDir::new().expect("create an empty working directory");
    let mut command = Command::new(env!("CARGO_BIN_EXE_threejsc-clear-probe"));
    command
        .current_dir(&cwd.0)
        .args(["--clear-js", "--frames", "257", "--print-v8-flags"]);
    if jitless {
        command.arg("--jitless");
    }
    let output = command.output().expect("launch the clear probe");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stdout}\n{stderr}");
    let flags: Vec<_> = stdout
        .lines()
        .filter(|line| matches!(*line, "--jitless" | "--no-jitless"))
        .collect();
    assert_eq!(flags, [if jitless { "--jitless" } else { "--no-jitless" }]);
    let frames: Vec<_> = stdout
        .lines()
        .filter_map(|line| line.strip_prefix("clear "))
        .collect();
    assert_eq!(frames.len(), 257);
    for (i, frame) in (1..=257).zip(frames) {
        let rgba: Vec<f64> = frame
            .split_whitespace()
            .map(|channel| channel.parse().expect("numeric clear channel"))
            .collect();
        assert_eq!(
            rgba,
            [f64::from(i % 256) / 255.0, 0.25, 0.5, 1.0],
            "frame {i}"
        );
    }
    let artifacts: Vec<_> = fs::read_dir(&cwd.0)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert!(
        artifacts.is_empty(),
        "working-directory artifacts: {artifacts:?}"
    );
}

#[test]
fn default_v8_presents_embedded_clear_js() {
    run(false);
}

#[test]
fn jitless_v8_presents_embedded_clear_js() {
    run(true);
}
