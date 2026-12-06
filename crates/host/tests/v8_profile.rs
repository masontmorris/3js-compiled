use std::{fs, path::Path, process::Command};

#[test]
fn unchanged_clear_example_runs_in_both_v8_profiles() {
    let entry = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/clear.js");
    let dir = std::env::temp_dir().join(format!("threejsc-v8-profile-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let runs = [false, true].map(|jitless| {
        let mut host = Command::new(env!("CARGO_BIN_EXE_host"));
        host.current_dir(&dir).arg("--entry").arg(&entry).args([
            "--headless",
            "3",
            "--print-v8-flags",
            "--log",
            "host.log",
        ]);
        if jitless {
            host.arg("--jitless");
        }
        (host.output(), fs::read_to_string(dir.join("host.log")))
    });
    fs::remove_dir_all(&dir).unwrap();
    for ((run, log), expected) in runs.into_iter().zip(["--no-jitless", "--jitless"]) {
        let run = run.expect("launch the host");
        assert!(
            run.status.success(),
            "{expected}: {}",
            String::from_utf8_lossy(&run.stderr)
        );
        let stdout = String::from_utf8_lossy(&run.stdout);
        let flags: Vec<_> = stdout
            .lines()
            .filter(|line| matches!(*line, "--no-jitless" | "--jitless"))
            .collect();
        assert_eq!(flags, [expected]);
        let log = log.expect("read the host log");
        // The log names the build before the first frame stats block, so the header is not the
        // first line.
        let header = log
            .lines()
            .position(|line| line.starts_with("frame stats: "));
        assert!(
            header.is_some(),
            "{expected}: expected the frame stats header: {log}"
        );
        let header = header.unwrap_or(0);
        // Only the line that names the build may come before the header. Anything else is page
        // output the log should not hold.
        for line in log.lines().take(header) {
            assert!(
                line.starts_with("host version "),
                "{expected}: unexpected output before the frame stats header: {log}"
            );
        }
        let mut lines = log.lines().skip(header + 1);
        for stage in [
            "js_callbacks",
            "overlay_style_layout",
            "overlay_paint",
            "overlay_bridge_upload",
            "gpu_decode_encode_submit",
            "surface_acquire",
            "present",
            "gpu_wait_readback",
            "frame",
            "frame_interval",
        ] {
            assert!(
                lines
                    .next()
                    .is_some_and(|line| line.starts_with(&format!("  {stage}: "))),
                "{expected}: expected {stage} in frame stats: {log}"
            );
        }
        assert!(
            lines.next().is_none(),
            "{expected}: unexpected page output: {log}"
        );
    }
}
