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

fn run_content(dir: &Path, entry: &Path, args: &[&str]) -> anyhow::Result<Output> {
    Ok(Command::new(env!("CARGO_BIN_EXE_host"))
        .current_dir(dir)
        .args(["--headless", "0", "--entry"])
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
