use std::{
    fs,
    path::Path,
    process::Command,
    thread,
    time::{Duration, Instant},
};

#[test]
fn clear_js_submits_the_expected_frame_colors() -> anyhow::Result<()> {
    const FRAMES: u32 = 257;
    let entry = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/clear.js");
    let dir = std::env::temp_dir().join(format!("threejsc-headless-clear-{}", std::process::id()));
    fs::create_dir(&dir)?;
    let mut host = Command::new(env!("CARGO_BIN_EXE_host"))
        .current_dir(&dir)
        .arg("--entry")
        .arg(entry)
        .arg("--headless")
        .arg(FRAMES.to_string())
        .args(["--dump-clear-colors", "colors.jsonl"])
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(60);
    let status = loop {
        if let Some(status) = host.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = host.kill();
            host.wait()?;
            anyhow::bail!("headless host did not exit within 60 seconds");
        }
        thread::sleep(Duration::from_millis(20));
    };
    anyhow::ensure!(status.success(), "headless host exited with {status}");
    anyhow::ensure!(
        !dir.join("host.log").exists(),
        "host.log should not be created without --log"
    );
    anyhow::ensure!(
        !dir.join("frames.csv").exists(),
        "frames.csv should not be created without --frames-csv"
    );

    let output = fs::read_to_string(dir.join("colors.jsonl"))?;
    let colors: Vec<[f64; 4]> = output
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;
    anyhow::ensure!(
        colors.len() == FRAMES as usize,
        "got {} clear colors, expected {FRAMES}",
        colors.len()
    );
    for (frame, color) in (1..=FRAMES).zip(colors) {
        let expected = [f64::from(frame % 256) / 255.0, 0.25, 0.5, 1.0];
        anyhow::ensure!(
            color
                .iter()
                .zip(expected)
                .all(|(got, want)| (got - want).abs() <= f64::EPSILON),
            "frame {frame}: got {color:?}, expected {expected:?}"
        );
    }
    fs::remove_dir_all(dir)?;
    Ok(())
}

#[test]
fn headless_omits_default_log_and_csv_files() -> anyhow::Result<()> {
    let entry = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/clear.js");
    let dir =
        std::env::temp_dir().join(format!("threejsc-headless-no-logs-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir(&dir)?;
    let output = Command::new(env!("CARGO_BIN_EXE_host"))
        .current_dir(&dir)
        .arg("--entry")
        .arg(entry)
        .args(["--headless", "2"])
        .output()?;
    let entries: Vec<_> = fs::read_dir(&dir)?
        .map(|entry| entry.map(|e| e.file_name()))
        .collect::<Result<_, _>>()?;
    fs::remove_dir_all(&dir)?;
    anyhow::ensure!(
        output.status.success(),
        "headless host exited with {}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    anyhow::ensure!(
        entries.is_empty(),
        "expected no files in working directory without log flags, found {entries:?}"
    );
    Ok(())
}

#[test]
fn headless_writes_log_only_when_flag_is_passed() -> anyhow::Result<()> {
    let dir = std::env::temp_dir().join(format!(
        "threejsc-headless-opt-in-log-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir(&dir)?;
    let entry = dir.join("entry.js");
    fs::write(&entry, "console.log('opt-in log line');\n")?;
    let output = Command::new(env!("CARGO_BIN_EXE_host"))
        .current_dir(&dir)
        .arg("--entry")
        .arg(&entry)
        .args(["--headless", "1", "--log", "custom.log"])
        .output()?;
    let custom_log = fs::read_to_string(dir.join("custom.log")).ok();
    let default_log_exists = dir.join("host.log").exists();
    let frames_csv_exists = dir.join("frames.csv").exists();
    fs::remove_dir_all(&dir)?;
    anyhow::ensure!(
        output.status.success(),
        "headless host exited with {}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let custom_log = custom_log.ok_or_else(|| anyhow::anyhow!("custom.log was not created"))?;
    anyhow::ensure!(
        custom_log.contains("opt-in log line"),
        "expected log line in custom.log, got: {custom_log}"
    );
    anyhow::ensure!(!default_log_exists, "host.log should not be created");
    anyhow::ensure!(!frames_csv_exists, "frames.csv should not be created");
    Ok(())
}

#[test]
fn headless_rejects_frames_csv_flag() -> anyhow::Result<()> {
    let entry = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/clear.js");
    let dir = std::env::temp_dir().join(format!(
        "threejsc-headless-reject-csv-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir(&dir)?;
    let output = Command::new(env!("CARGO_BIN_EXE_host"))
        .current_dir(&dir)
        .arg("--entry")
        .arg(entry)
        .args(["--headless", "1", "--frames-csv", "frames.csv"])
        .output()?;
    let entries: Vec<_> = fs::read_dir(&dir)?
        .map(|entry| entry.map(|e| e.file_name()))
        .collect::<Result<_, _>>()?;
    fs::remove_dir_all(&dir)?;
    anyhow::ensure!(
        !output.status.success(),
        "expected --frames-csv with --headless to fail"
    );
    anyhow::ensure!(
        entries.is_empty(),
        "expected no files created on rejected flag, found {entries:?}"
    );
    Ok(())
}
