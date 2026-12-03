use std::{
    fmt, fs, io,
    path::{Component, Path, PathBuf},
};

#[derive(Clone)]
pub struct ContentRoot {
    lexical: PathBuf,
    canonical: PathBuf,
    canonical_lexical: PathBuf,
}

#[derive(Debug)]
pub enum Denied {
    OutsideRoot,
    Io(io::Error),
}

impl fmt::Display for Denied {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OutsideRoot => f.write_str("path is outside the content root"),
            Self::Io(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for Denied {}

impl ContentRoot {
    pub fn new(dir: &Path) -> Result<Self, Denied> {
        let absolute = std::path::absolute(dir).map_err(Denied::Io)?;
        let lexical = normalize(&absolute).ok_or(Denied::OutsideRoot)?;
        let canonical = fs::canonicalize(&lexical).map_err(Denied::Io)?;
        if !fs::metadata(&canonical).map_err(Denied::Io)?.is_dir() {
            return Err(Denied::Io(io::Error::new(
                io::ErrorKind::NotADirectory,
                "content root must be a directory",
            )));
        }
        let canonical_lexical = normalize(&canonical).ok_or(Denied::OutsideRoot)?;
        Ok(Self {
            lexical,
            canonical,
            canonical_lexical,
        })
    }

    pub fn directory(&self) -> &Path {
        &self.lexical
    }

    pub fn check(&self, path: &Path) -> Result<PathBuf, Denied> {
        let path = normalize(path).ok_or(Denied::OutsideRoot)?;
        if !has_root(&path, &self.lexical) && !has_root(&path, &self.canonical_lexical) {
            return Err(Denied::OutsideRoot);
        }
        match fs::canonicalize(&path) {
            Ok(canonical) => self.inside(canonical),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                for ancestor in path.ancestors().skip(1) {
                    match fs::canonicalize(ancestor) {
                        Ok(canonical) => {
                            self.inside(canonical)?;
                            break;
                        }
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                        Err(error) => return Err(Denied::Io(error)),
                    }
                }
                Err(Denied::Io(error))
            }
            Err(error) => Err(Denied::Io(error)),
        }
    }

    fn inside(&self, canonical: PathBuf) -> Result<PathBuf, Denied> {
        if canonical.starts_with(&self.canonical) {
            Ok(canonical)
        } else {
            Err(Denied::OutsideRoot)
        }
    }
}

#[cfg(not(windows))]
fn has_root(path: &Path, root: &Path) -> bool {
    path.starts_with(root)
}

#[cfg(windows)]
fn has_root(path: &Path, root: &Path) -> bool {
    let mut path = path.components();
    root.components().all(|component| {
        path.next()
            .is_some_and(|next| next.as_os_str().eq_ignore_ascii_case(component.as_os_str()))
    })
}

fn normalize(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() {
        return None;
    }
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            #[cfg(windows)]
            Component::Prefix(prefix) => {
                use std::{ffi::OsString, path::Prefix};

                match prefix.kind() {
                    Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => {
                        normalized.push(format!("{}:", char::from(drive.to_ascii_uppercase())));
                    }
                    Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => {
                        let mut unc = OsString::from(r"\\");
                        unc.push(server);
                        unc.push("\\");
                        unc.push(share);
                        normalized.push(unc);
                    }
                    _ => return None,
                }
            }
            #[cfg(windows)]
            Component::Normal(name) => {
                let spelling = name.to_string_lossy();
                if spelling.contains([':', '\\', '/']) || spelling.ends_with([' ', '.']) {
                    return None;
                }
                normalized.push(name);
            }
            _ => normalized.push(component.as_os_str()),
        }
    }
    Some(normalized)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_paths_before_reading_them() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path().join("content");
        fs::create_dir_all(dir.join("nested"))?;
        let file = dir.join("asset.txt");
        fs::write(&file, "asset")?;
        let outside = temp.path().join("secret.txt");
        fs::write(&outside, "secret")?;
        let root = ContentRoot::new(&dir)?;
        assert_eq!(root.check(&file)?, file.canonicalize()?);
        assert_eq!(
            root.check(&dir.join("nested/../asset.txt"))?,
            file.canonicalize()?
        );
        assert_eq!(root.check(&file.canonicalize()?)?, file.canonicalize()?);
        for path in [
            dir.join("../secret.txt"),
            outside,
            temp.path().join("not-present.txt"),
            PathBuf::from("asset.txt"),
        ] {
            assert!(matches!(root.check(&path), Err(Denied::OutsideRoot)));
        }
        assert!(matches!(
            root.check(&dir.join("missing.txt")),
            Err(Denied::Io(error)) if error.kind() == io::ErrorKind::NotFound
        ));
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn accepts_different_ascii_casing_of_the_root() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path().join("Content");
        fs::create_dir(&dir)?;
        let file = dir.join("asset.txt");
        fs::write(&file, "asset")?;
        let root = ContentRoot::new(&dir)?;
        let differently_cased = temp.path().join("cOnTeNt").join("asset.txt");
        assert_eq!(root.check(&differently_cased)?, file.canonicalize()?);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn checks_the_requested_root_alias_instead_of_rebasing_it() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path().join("content");
        let outside = temp.path().join("outside");
        let alias = temp.path().join("alias");
        fs::create_dir(&dir)?;
        fs::create_dir(&outside)?;
        fs::write(dir.join("asset.txt"), "asset")?;
        fs::write(outside.join("asset.txt"), "outside")?;
        std::os::unix::fs::symlink(&dir, &alias)?;
        let root = ContentRoot::new(&alias)?;
        assert_eq!(
            root.check(&alias.join("asset.txt"))?,
            dir.join("asset.txt").canonicalize()?
        );
        fs::remove_file(&alias)?;
        std::os::unix::fs::symlink(&outside, &alias)?;
        for name in ["asset.txt", "missing.txt"] {
            assert!(matches!(
                root.check(&alias.join(name)),
                Err(Denied::OutsideRoot)
            ));
        }
        Ok(())
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn rejects_a_symlink_outside_the_root() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path().join("content");
        fs::create_dir(&dir)?;
        let outside = temp.path().join("secret.txt");
        fs::write(&outside, "secret")?;
        let link = dir.join("link");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, &link)?;
        #[cfg(windows)]
        match std::os::windows::fs::symlink_file(&outside, &link) {
            Err(error) if error.raw_os_error() == Some(1314) => return Ok(()),
            result => result?,
        }
        assert!(matches!(
            ContentRoot::new(&dir)?.check(&link),
            Err(Denied::OutsideRoot)
        ));
        Ok(())
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn a_missing_file_through_an_outside_directory_link_is_denied() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path().join("content");
        let outside = temp.path().join("outside");
        fs::create_dir(&dir)?;
        fs::create_dir(&outside)?;
        let link = dir.join("link");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, &link)?;
        #[cfg(windows)]
        match std::os::windows::fs::symlink_dir(&outside, &link) {
            Err(error) if error.raw_os_error() == Some(1314) => return Ok(()),
            result => result?,
        }
        assert!(matches!(
            ContentRoot::new(&dir)?.check(&link.join("missing/secret.txt")),
            Err(Denied::OutsideRoot)
        ));
        Ok(())
    }
}
