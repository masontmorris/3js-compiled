use std::process::Command;

/// The stdout of `git` with `args`, run from the host crate directory, or `None` when git is
/// missing, the tree has no git metadata, or the command fails.
fn git(args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .args(args)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!text.is_empty()).then_some(text)
}

/// Watches `path` for changes. A path that does not exist yet is watched through its directory, so
/// a ref git writes later still rebuilds this crate, and no absent file is registered as a
/// dependency of its own.
fn watch(path: &str) {
    let path = std::path::Path::new(path);
    let watched = if path.exists() {
        path
    } else {
        match path.parent().filter(|parent| parent.exists()) {
            Some(parent) => parent,
            None => return,
        }
    };
    println!("cargo:rerun-if-changed={}", watched.display());
}

fn main() {
    // Git resolves its own files, so this watches the right HEAD and ref in a worktree too,
    // where `.git` is a file that points elsewhere.
    if let Some(head) = git(&["rev-parse", "--path-format=absolute", "--git-path", "HEAD"]) {
        watch(&head);
        if let Ok(text) = std::fs::read_to_string(&head)
            && let Some(name) = text.strip_prefix("ref: ").map(str::trim)
            && let Some(path) = git(&["rev-parse", "--path-format=absolute", "--git-path", name])
        {
            watch(&path);
        }
        // While the refs are loose there is no packed-refs to watch, and packing them deletes the
        // ref watched above, so an absent packed-refs needs no watch of its own.
        if let Some(packed) = git(&[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "packed-refs",
        ]) && std::path::Path::new(&packed).exists()
        {
            println!("cargo:rerun-if-changed={packed}");
        }
    }
    let hash = git(&["rev-parse", "--short", "HEAD"]).unwrap_or_else(|| "unknown".to_string());
    println!("cargo:rustc-env=THREEJSC_GIT_HASH={hash}");
}
