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
    let log = fs::read_to_string(dir.join("host.log")).unwrap_or_default();
    anyhow::ensure!(
        status.success(),
        "headless host exited with {status}\n{log}"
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
