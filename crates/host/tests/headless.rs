use std::{
    fs,
    path::Path,
    process::{Command, Output},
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
    let summary = custom_log.split_once("frame stats: ").expect(&custom_log).1;
    assert!(summary.contains("frames,") && summary.contains("wall ms p50/p95/max"));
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
        assert!(summary.contains(&format!("\n  {stage}: ")), "{summary}");
    }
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

fn run_content(dir: &Path, entry: &Path, args: &[&str]) -> anyhow::Result<Output> {
    Ok(Command::new(env!("CARGO_BIN_EXE_host"))
        .current_dir(dir)
        .args(["--headless", "0", "--log", "host.log", "--entry"])
        .arg(entry)
        .args(args)
        .output()?)
}

fn assert_success(output: Output) {
    assert!(
        output.status.success(),
        "host exited with {}:\n{}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn headless_reports_no_webgpu_adapter() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let entry = dir.path().join("entry.js");
    fs::write(
        &entry,
        "console.log('WebGPU adapter:', String(await navigator.gpu.requestAdapter()));",
    )?;
    let output = run_content(dir.path(), &entry, &[])?;
    let log = fs::read_to_string(dir.path().join("host.log"))?;
    assert_success(output);
    assert!(log.contains("WebGPU adapter: null"), "{log}");
    Ok(())
}

#[test]
fn root_relative_urls_resolve_inside_the_content_root() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("content");
    let assets = root.join("assets");
    fs::create_dir_all(&assets)?;
    fs::create_dir(root.join("nested"))?;
    fs::write(assets.join("message.txt"), "content root")?;
    let image = include_bytes!("fixtures/alpha.png");
    fs::write(assets.join("image.png"), image)?;
    fs::write(dir.path().join("outside.png"), image)?;
    fs::write(dir.path().join("outside.js"), "throw new Error('escaped');")?;
    let entry = root.join("nested/index.html");
    fs::write(
        &entry,
        r#"
        <img id="markup" src="/assets/image.png">
        <script type="module">
          const response = await fetch('/assets/message.txt');
          if (await response.text() !== 'content root')
            throw new Error(`root-relative fetch failed: ${response.url}`);
          const image = new Image();
          image.src = '/assets/image.png';
          await image.decode();
          const markup = document.querySelector('#markup');
          await markup.decode();
          if (image.naturalWidth === 0 || image.currentSrc !== markup.currentSrc ||
              !image.currentSrc.endsWith('/content/assets/image.png'))
            throw new Error('root-relative images were not loaded');
          for (const url of ['/../outside.png', new URL('../../outside.png', location.href).href]) {
            await fetch(url).then(
              () => { throw new Error(`outside fetch worked: ${url}`); },
              error => { if (!String(error).includes('outside the content root')) throw error; },
            );
            image.src = url;
            await image.decode().then(
              () => { throw new Error(`outside image loaded: ${url}`); },
              error => { if (error.name !== 'EncodingError') throw error; },
            );
          }
          history.pushState('saved', '', '/nested/index.html?retained=1');
          history.replaceState('replaced', '', '/nested/index.html?retained=2');
          if (history.state !== 'replaced' || location.search !== '?retained=2')
            throw new Error('root-relative History URL was not applied');
          for (const url of ['/../outside.js', new URL('../../outside.js', location.href).href]) {
            let denied = false;
            try { location.assign(url); }
            catch (error) { denied = String(error).includes('outside the content root'); }
            if (!denied) throw new Error(`outside navigation was accepted: ${url}`);
          }
          window.location = '/next.js?arrival=1';
        </script>
        "#,
    )?;
    fs::write(
        root.join("next.js"),
        r#"
        if (location.search !== '?arrival=1' || history.length !== 3 ||
            await (await fetch('/assets/message.txt')).text() !== 'content root')
          throw new Error('content root or history was lost on navigation');
        console.log('root-relative navigation landed');
        "#,
    )?;
    assert_success(run_content(
        dir.path(),
        &entry,
        &["--content-root", "content"],
    )?);
    let log = fs::read_to_string(dir.path().join("host.log"))?;
    assert!(log.contains("root-relative navigation landed"), "{log}");
    Ok(())
}

#[test]
fn content_root_confines_fetch_import_and_navigation() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("content");
    let outside = dir.path().join("outside");
    fs::create_dir_all(root.join("nested"))?;
    fs::create_dir(&outside)?;
    fs::write(root.join("asset.txt"), "asset")?;
    fs::write(root.join("module.js"), "export default 'module';")?;
    fs::write(root.join("value.json"), "\"json\"")?;
    fs::write(outside.join("secret.txt"), "secret")?;
    fs::write(outside.join("module.js"), "export default 'outside';")?;
    fs::write(
        outside.join("page.js"),
        r#"
        if (await (await fetch('../content/asset.txt')).text() !== 'asset')
          throw new Error('widened root was lost on navigation');
        console.log('outside page ran');
        "#,
    )?;
    fs::write(
        root.join("nested/page.js"),
        r#"
        if (await (await fetch('../asset.txt')).text() !== 'asset')
          throw new Error('original content root was lost on navigation');
        await fetch('../../outside/secret.txt').then(
          () => { throw new Error('outside fetch worked after navigation'); },
          error => { if (!(error instanceof TypeError)) throw error; },
        );
        console.log('nested page ran');
        "#,
    )?;
    let entry = root.join("entry.js");
    fs::write(
        &entry,
        r#"
        import module from './module.js';
        import value from './value.json' with { type: 'json' };

        function equal(actual, expected) {
          if (actual !== expected) throw new Error(`expected ${expected}; got ${actual}`);
        }
        async function denied(read) {
          try { await read(); } catch (error) {
            if (!(error instanceof TypeError) || !String(error).includes('outside the content root')) throw error;
            return;
          }
          throw new Error('outside path was accepted');
        }
        equal(module, 'module');
        equal(value, 'json');
        equal(await (await fetch('./asset.txt')).text(), 'asset');
        equal((await fetch('./missing.txt')).status, 404);
        const secret = new URL('../outside/secret.txt', import.meta.url).href;
        if (location.hash === '#widened') {
          equal(await (await fetch(secret)).text(), 'secret');
          equal((await import('../outside/module.js')).default, 'outside');
          location.assign('../outside/page.js');
        } else {
          await denied(() => fetch('../outside/secret.txt'));
          await denied(() => fetch(secret));
          await denied(() => fetch('../outside/missing.txt'));
          await denied(() => import('../outside/module.js'));
          await denied(() => location.assign('../outside/page.js'));
          location.assign('./nested/page.js');
        }
        "#,
    )?;
    assert_success(run_content(dir.path(), &entry, &[])?);
    let log = fs::read_to_string(dir.path().join("host.log"))?;
    assert!(log.contains("nested page ran"), "{log}");
    assert_success(run_content(
        dir.path(),
        &entry,
        &["--content-root", ".", "--hash", "widened"],
    )?);
    let log = fs::read_to_string(dir.path().join("host.log"))?;
    assert!(log.contains("outside page ran"), "{log}");
    let output = run_content(dir.path(), &entry, &["--content-root", "outside"])?;
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("path is outside the content root"),
        "{stderr}"
    );
    Ok(())
}

#[test]
fn workers_inherit_the_content_root_for_script_loads() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("content");
    fs::create_dir_all(root.join("nested"))?;
    fs::write(dir.path().join("outside.js"), "postMessage('outside');")?;
    fs::write(root.join("helper.js"), "globalThis.asset = 'inside';")?;
    fs::write(
        root.join("nested/classic.js"),
        r#"
        importScripts('../helper.js');
        for (const path of ['../missing.js', '../../outside.js']) {
          try {
            importScripts(path);
            throw new Error(`unexpectedly loaded ${path}`);
          } catch (error) {
            if (error.name !== 'NetworkError') throw error;
          }
        }
        const child = new Worker('../../outside.js', { type: 'module' });
        child.onmessage = () => { throw new Error('nested worker escaped the root'); };
        child.onerror = event => {
          event.preventDefault();
          if (!event.message.includes('outside the content root')) throw new Error(event.message);
          postMessage(asset);
          close();
        };
        "#,
    )?;
    fs::write(
        root.join("nested/module.js"),
        r#"
        import '../helper.js';
        try {
          await import('../../outside.js');
          throw new Error('module worker escaped the root');
        } catch (error) {
          if (!String(error).includes('outside the content root')) throw error;
        }
        postMessage(asset);
        close();
        "#,
    )?;
    let entry = root.join("entry.js");
    fs::write(
        &entry,
        r#"
        for (const type of ['classic', 'module']) {
          const result = path => new Promise(resolve => {
            const worker = new Worker(path, { type });
            worker.onmessage = event => resolve(event.data);
            worker.onerror = event => { event.preventDefault(); resolve(event.message); };
          });
          const inside = await result(`./nested/${type}.js`);
          if (inside !== 'inside') throw new Error(inside);
          const outside = await result('../outside.js');
          if (!outside.includes('outside the content root')) throw new Error(outside);
          const missing = await result('./missing.js');
          if (!missing.includes('missing.js') || missing.includes('outside the content root'))
            throw new Error(missing);
        }
        console.log('worker root checks ran');
        "#,
    )?;
    assert_success(run_content(dir.path(), &entry, &[])?);
    let log = fs::read_to_string(dir.path().join("host.log"))?;
    assert!(log.contains("worker root checks ran"), "{log}");
    Ok(())
}

#[cfg(unix)]
#[test]
fn content_root_rejects_symlink_escapes() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("content");
    fs::create_dir(&root)?;
    let outside = dir.path().join("outside.js");
    fs::write(&outside, "export default 'outside';")?;
    std::os::unix::fs::symlink(outside, root.join("link.js"))?;
    let entry = root.join("entry.js");
    fs::write(
        &entry,
        r#"
        for (const read of [() => fetch('./link.js'), () => import('./link.js')]) {
          await read().then(
            () => { throw new Error('outside symlink was followed'); },
            error => {
              if (!(error instanceof TypeError) || !String(error).includes('outside the content root')) throw error;
            },
          );
        }
        "#,
    )?;
    assert_success(run_content(dir.path(), &entry, &[])?);
    Ok(())
}

#[test]
fn headless_exits_nonzero_on_uncaught_sync_and_async_errors() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let cases = [
        (
            "sync-throw.js",
            "throw new Error('sync boom');\n",
            "sync boom",
        ),
        (
            "top-level-reject.js",
            "await Promise.reject(new Error('top reject'));\n",
            "top reject",
        ),
        (
            "raf-throw.js",
            "requestAnimationFrame(() => { throw new Error('raf boom'); });\n",
            "raf boom",
        ),
        (
            "timer-throw.js",
            "setTimeout(() => { throw new Error('timer boom'); }, 0);\n",
            "timer boom",
        ),
        (
            "unhandled-rejection.js",
            "Promise.reject(new Error('async unhandled'));\n",
            "async unhandled",
        ),
    ];
    for (name, source, expected) in cases {
        let entry = dir.path().join(name);
        fs::write(&entry, source)?;
        let output = Command::new(env!("CARGO_BIN_EXE_host"))
            .current_dir(dir.path())
            .arg("--entry")
            .arg(&entry)
            .args(["--headless", "2"])
            .output()?;
        assert!(
            !output.status.success(),
            "{name} should exit non-zero\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains(expected),
            "{name} stderr should mention {expected:?}, got:\n{stderr}"
        );
    }

    let handled = dir.path().join("handled.js");
    fs::write(
        &handled,
        r#"
        addEventListener('error', event => event.preventDefault());
        addEventListener('unhandledrejection', event => event.preventDefault());
        requestAnimationFrame(() => { throw new Error('canceled raf'); });
        Promise.reject(new Error('canceled rejection'));
        "#,
    )?;
    let output = Command::new(env!("CARGO_BIN_EXE_host"))
        .current_dir(dir.path())
        .arg("--entry")
        .arg(&handled)
        .args(["--headless", "2"])
        .output()?;
    assert_success(output);
    Ok(())
}

#[test]
fn headless_distinguishes_interactive_loop_and_menu_from_hung_entry() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;

    let raf_entry = dir.path().join("interactive-raf.js");
    fs::write(
        &raf_entry,
        r#"
        let n = 0;
        function loop() {
          n += 1;
          setClearColor(((n % 200) + 1) / 255, 0.5, 0.25, 1);
          requestAnimationFrame(loop);
        }
        requestAnimationFrame(loop);
        await new Promise(() => {});
        "#,
    )?;
    let colors_path = dir.path().join("raf-colors.jsonl");
    let output = Command::new(env!("CARGO_BIN_EXE_host"))
        .current_dir(dir.path())
        .arg("--entry")
        .arg(&raf_entry)
        .args([
            "--headless",
            "3",
            "--startup-timeout",
            "500",
            "--dump-clear-colors",
        ])
        .arg(&colors_path)
        .output()?;
    assert_success(output);
    let colors: Vec<[f64; 4]> = fs::read_to_string(&colors_path)?
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;
    assert_eq!(
        colors.len(),
        3,
        "expected 3 headless frames after interactive loop"
    );
    assert_ne!(
        colors[2][0], colors[0][0],
        "rAF loop should advance across frames: {colors:?}"
    );

    let menu_entry = dir.path().join("interactive-menu.js");
    fs::write(
        &menu_entry,
        r#"
        document.body.innerHTML = `<button style="position:fixed;left:12px;top:12px;width:100px;height:40px;background:#2060a0">Start</button>`;
        const button = document.body.firstElementChild;
        await new Promise(resolve => button.addEventListener('click', resolve));
        "#,
    )?;
    let output = Command::new(env!("CARGO_BIN_EXE_host"))
        .current_dir(dir.path())
        .arg("--entry")
        .arg(&menu_entry)
        .args(["--headless", "2", "--startup-timeout", "500"])
        .output()?;
    assert_success(output);

    let loading_entry = dir.path().join("loading-screen.js");
    fs::write(
        &loading_entry,
        r#"
        let loading = true;
        document.body.innerHTML = `<div style="position:fixed;left:0;top:0;width:100px;height:40px;background:#888">Loading</div>`;
        function spin() {
          if (!loading) return;
          setClearColor(1, 0, 0, 1);
          requestAnimationFrame(spin);
        }
        requestAnimationFrame(spin);
        await new Promise(resolve => setTimeout(resolve, 350));
        loading = false;
        setClearColor(0, 1, 0, 1);
        "#,
    )?;
    let loading_colors = dir.path().join("loading-colors.jsonl");
    let output = Command::new(env!("CARGO_BIN_EXE_host"))
        .current_dir(dir.path())
        .arg("--entry")
        .arg(&loading_entry)
        .args([
            "--headless",
            "1",
            "--startup-timeout",
            "2000",
            "--dump-clear-colors",
        ])
        .arg(&loading_colors)
        .output()?;
    assert_success(output);
    let colors: Vec<[f64; 4]> = fs::read_to_string(&loading_colors)?
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;
    assert_eq!(
        colors,
        vec![[0.0, 1.0, 0.0, 1.0]],
        "loading screen must finish entry init before headless capture starts"
    );

    let hung_entry = dir.path().join("hung.js");
    fs::write(&hung_entry, "await new Promise(() => {});\n")?;
    let output = Command::new(env!("CARGO_BIN_EXE_host"))
        .current_dir(dir.path())
        .arg("--entry")
        .arg(&hung_entry)
        .args(["--headless", "2", "--startup-timeout", "200"])
        .output()?;
    assert!(
        !output.status.success(),
        "hung entry module must exit non-zero"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("did not finish within 200 ms"),
        "unexpected stderr for hung module:\n{stderr}"
    );
    Ok(())
}

#[test]
#[ignore = "requires a GPU or software Vulkan/DX12 adapter (e.g. lavapipe or WARP)"]
fn headless_captures_clear_color_and_record_pngs() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let entry = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/clear.js");
    let capture = dir.path().join("frame2.png");
    let output = Command::new(env!("CARGO_BIN_EXE_host"))
        .current_dir(dir.path())
        .arg("--entry")
        .arg(&entry)
        .args(["--headless", "4", "--capture-frame", "2", "--capture"])
        .arg(&capture)
        .output()?;
    assert_success(output);
    let image = image::open(&capture)?.to_rgba8();
    assert_eq!(image.dimensions(), (1280, 720));
    let pixel = image.get_pixel(640, 360).0;
    assert!(
        pixel[0].abs_diff(3) <= 1
            && pixel[1].abs_diff(64) <= 1
            && pixel[2].abs_diff(128) <= 1
            && pixel[3] == 255,
        "unexpected frame 2 pixel: {pixel:?}"
    );

    let record_dir = dir.path().join("frames");
    let output = Command::new(env!("CARGO_BIN_EXE_host"))
        .current_dir(dir.path())
        .arg("--entry")
        .arg(&entry)
        .args(["--headless", "2", "--record"])
        .arg(&record_dir)
        .output()?;
    assert_success(output);
    let first = image::open(record_dir.join("000000.png"))?.to_rgba8();
    let second = image::open(record_dir.join("000001.png"))?.to_rgba8();
    assert_eq!(first.get_pixel(10, 10).0[0], 1);
    assert_eq!(second.get_pixel(10, 10).0[0], 2);
    Ok(())
}

#[test]
#[ignore = "requires a GPU or software Vulkan/DX12 adapter (e.g. lavapipe or WARP)"]
fn headless_replays_gpu_commands_and_captures_dom_overlay() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let gpu_entry = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/gpu.js");
    let gpu_capture = dir.path().join("gpu.png");
    let output = Command::new(env!("CARGO_BIN_EXE_host"))
        .current_dir(dir.path())
        .arg("--content-root")
        .arg(&root)
        .arg("--entry")
        .arg(&gpu_entry)
        .args(["--headless", "2", "--capture"])
        .arg(&gpu_capture)
        .output()?;
    assert_success(output);
    let gpu_image = image::open(&gpu_capture)?.to_rgba8();
    let pixel = gpu_image.get_pixel(640, 360).0;
    assert!(
        pixel[0] <= 2 && pixel[1] >= 253 && pixel[2] <= 2 && pixel[3] == 255,
        "expected green clear color after GPU readback response, got {pixel:?}"
    );

    let menu_entry = dir.path().join("menu.js");
    fs::write(
        &menu_entry,
        r#"
        setClearColor(0, 0, 1, 1);
        document.body.innerHTML = `<div style="position:fixed;left:20px;top:20px;width:80px;height:60px;background:#e04020"></div>`;
        await new Promise(() => {});
        "#,
    )?;
    let menu_capture = dir.path().join("menu.png");
    let output = Command::new(env!("CARGO_BIN_EXE_host"))
        .current_dir(dir.path())
        .arg("--entry")
        .arg(&menu_entry)
        .args(["--headless", "1", "--startup-timeout", "500", "--capture"])
        .arg(&menu_capture)
        .output()?;
    assert_success(output);
    let menu_image = image::open(&menu_capture)?.to_rgba8();
    let box_pixel = menu_image.get_pixel(40, 40).0;
    let bg_pixel = menu_image.get_pixel(400, 400).0;
    assert!(
        box_pixel[0].abs_diff(0xe0) <= 2
            && box_pixel[1].abs_diff(0x40) <= 2
            && box_pixel[2].abs_diff(0x20) <= 2,
        "expected overlay box color at (40, 40), got {box_pixel:?}"
    );
    assert!(
        bg_pixel[0] <= 2 && bg_pixel[1] <= 2 && bg_pixel[2] >= 253,
        "expected blue background at (400, 400), got {bg_pixel:?}"
    );
    Ok(())
}

#[test]
#[ignore = "requires a GPU or software Vulkan/DX12 adapter (e.g. lavapipe or WARP)"]
fn headless_captures_images_on_the_first_frame() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let entry = dir.path().join("images.js");
    let setup = r#"
        setClearColor(0, 0, 1, 1);
        const canvas = document.createElement('canvas');
        canvas.width = canvas.height = 4;
        const ctx = canvas.getContext('2d');
        ctx.fillStyle = 'red';
        ctx.fillRect(0, 0, 4, 4);
        const url = canvas.toDataURL();
        "#;
    let capture = dir.path().join("first.png");
    for (markup, samples) in [
        (
            r#"<div style="position:fixed;width:40px;height:40px;background-image:url(${url})"></div>
               <img src="${url}" style="position:fixed;left:50px">"#,
            &[(15, 15), (52, 2)][..],
        ),
        (
            r#"<img src="${url}" style="position:fixed;right:0;bottom:0">"#,
            &[(1278, 718)][..],
        ),
    ] {
        fs::write(
            &entry,
            format!("{setup}\ndocument.body.innerHTML = `{markup}`;"),
        )?;
        let output = Command::new(env!("CARGO_BIN_EXE_host"))
            .current_dir(dir.path())
            .arg("--entry")
            .arg(&entry)
            .args(["--headless", "1", "--capture"])
            .arg(&capture)
            .output()?;
        assert_success(output);
        let pixels = image::open(&capture)?.to_rgba8();
        for &(x, y) in samples {
            assert_eq!(pixels.get_pixel(x, y).0, [255, 0, 0, 255], "({x}, {y})");
        }
    }
    Ok(())
}

#[test]
#[ignore = "requires a GPU or software Vulkan/DX12 adapter (e.g. lavapipe or WARP)"]
fn headless_captures_dom_images_and_css_backgrounds() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("content");
    fs::create_dir_all(root.join("page/styles"))?;
    let red = image::Rgba([255u8, 0, 0, 255]);
    let green = image::Rgba([0u8, 255, 0, 255]);
    let blue = image::Rgba([0u8, 0, 255, 255]);
    image::RgbaImage::from_fn(12, 4, |x, _| if (4..8).contains(&x) { red } else { green })
        .save(root.join("stripes.png"))?;
    image::RgbaImage::from_pixel(8, 4, green).save(root.join("page/styles/tile.png"))?;
    image::RgbaImage::from_pixel(8, 4, red).save(dir.path().join("outside.png"))?;
    fs::write(
        root.join("page/styles/menu.css"),
        r#"
        #contain { width: 40px; height: 40px; left: 80px;
          background: lime url(tile.png) center / contain no-repeat; background-color: blue; }
        #repeat { width: 40px; height: 40px; left: 140px;
          background-image: url(/stripes.png); background-size: 12px auto; background-repeat: repeat-x; }
        "#,
    )?;
    let entry = root.join("page/index.html");
    fs::write(
        &entry,
        r#"
        <link rel="stylesheet" href="styles/menu.css">
        <style>
          .overlay { position:fixed; top:20px; }
          #cover { left:20px; width:40px; height:40px; padding:4px; object-fit:cover; background:lime; }
          #data { left:200px; top:22px; }
          #blob { left:240px; width:32px; height:32px; object-fit:contain; }
          #broken { left:300px; width:32px; height:32px; }
          #removed { left:350px; width:32px; height:32px; }
          #blob-bg { left:410px; width:40px; height:40px; background-size:cover; }
          #marker { position:fixed; left:20px; top:20px; width:4px; height:4px; background:red; z-index:1; }
        </style>
        <img id="cover" class="overlay" src="/stripes.png">
        <div id="contain" class="overlay"></div>
        <div id="repeat" class="overlay"></div>
        <img id="data" class="overlay" width="16">
        <img id="blob" class="overlay" src="does-not-exist.png">
        <img id="broken" class="overlay" src="../../outside.png">
        <img id="removed" class="overlay" src="/stripes.png">
        <div id="blob-bg" class="overlay"></div>
        <div id="marker"></div>
        <script type="module">
          setClearColor(0, 0, 1, 1);
          const canvas = document.createElement('canvas');
          canvas.width = 8;
          canvas.height = 4;
          const ctx = canvas.getContext('2d');
          ctx.fillStyle = 'red';
          ctx.fillRect(0, 0, 8, 4);
          const data = document.querySelector('#data');
          data.setAttribute('src', canvas.toDataURL());
          const pending = new Promise(resolve => canvas.toBlob(resolve));
          ctx.fillStyle = 'lime';
          ctx.fillRect(0, 0, 8, 4);
          const blob = document.querySelector('#blob');
          const url = URL.createObjectURL(await pending);
          blob.src = url;
          const offscreen = new OffscreenCanvas(8, 4);
          const offscreenCtx = offscreen.getContext('2d');
          offscreenCtx.fillStyle = 'red';
          offscreenCtx.fillRect(0, 0, 8, 4);
          document.querySelector('#blob-bg').style.backgroundImage =
            'url("' + URL.createObjectURL(await offscreen.convertToBlob()) + '")';
          const removed = document.querySelector('#removed');
          removed.removeAttribute('src');
          await Promise.all([data.decode(), blob.decode(), document.querySelector('#cover').decode()]);
          URL.revokeObjectURL(url);
          await new Promise(resolve => setTimeout(resolve, 350));
        </script>
        "#,
    )?;
    let capture = root.join("images.png");
    let output = Command::new(env!("CARGO_BIN_EXE_host"))
        .current_dir(&root)
        .arg("--content-root")
        .arg(&root)
        .arg("--entry")
        .arg(&entry)
        .args(["--headless", "1", "--capture"])
        .arg(&capture)
        .output()?;
    assert_success(output);
    let pixels = image::open(capture)?.to_rgba8();
    for (x, y, color, what) in [
        (22, 22, red, "foreground sibling"),
        (22, 34, green, "image padding"),
        (31, 34, red, "cover crops image sides"),
        (56, 34, red, "cover fills content box"),
        (70, 34, blue, "cover stays inside its box"),
        (90, 25, blue, "background contain letterbox"),
        (90, 40, green, "linked stylesheet-relative image"),
        (146, 21, red, "content-root background"),
        (158, 21, red, "background repeats horizontally"),
        (158, 27, blue, "background does not repeat vertically"),
        (207, 26, red, "canvas data URL and intrinsic height"),
        (207, 31, blue, "intrinsic ratio ends the image"),
        (
            253,
            31,
            red,
            "canvas blob keeps its snapshot after drawing and revocation",
        ),
        (253, 23, blue, "object-fit contain letterbox"),
        (310, 33, blue, "image outside the content root is not read"),
        (360, 33, blue, "removed src leaves the scene visible"),
        (420, 33, red, "offscreen canvas blob background"),
    ] {
        let pixel = pixels.get_pixel(x, y).0;
        assert!(
            pixel
                .iter()
                .zip(color.0)
                .all(|(actual, expected)| actual.abs_diff(expected) <= 2),
            "{what} at ({x}, {y}): expected {color:?}, got {pixel:?}"
        );
    }
    Ok(())
}
