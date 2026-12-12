use anyhow::{Context, Result};
use std::env;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process;

/// Release the allocator's free pages back to the kernel. Only glibc's
/// `malloc_trim` does this; other targets leave it to their allocator.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub fn trim_allocator() {
    // SAFETY: `malloc_trim` is a plain libc allocator call with no preconditions
    // and no memory effects beyond returning free pages.
    unsafe {
        libc::malloc_trim(0);
    }
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
pub fn trim_allocator() {}

pub fn get_home() -> Result<PathBuf> {
    dirs::home_dir().context("finding the user HOME directory")
}

/// Create a directory (and parents) with the XDG spec's 0700.
pub fn create_dir_private(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}

/// `$XDG_CACHE_HOME/wayrun` (or `~/.cache/wayrun`), not created.
pub fn cache_root() -> Option<PathBuf> {
    Some(dirs::cache_dir()?.join("wayrun"))
}

/// `$XDG_CACHE_HOME/wayrun` (or `~/.cache/wayrun`), created on demand.
pub fn cache_dir() -> Option<PathBuf> {
    let dir = cache_root()?;
    create_dir_private(&dir).ok()?;
    Some(dir)
}

/// The first `$PATH` entry holding an executable `name`; a name containing a
/// slash is a path itself. Symlinks resolve to the target whose exec bit decides.
pub fn which_in(path: impl AsRef<OsStr>, name: &str) -> Option<PathBuf> {
    let executable = |candidate: &Path| {
        fs::metadata(candidate)
            .map(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    };
    if name.contains('/') {
        let candidate = PathBuf::from(name);
        return executable(&candidate).then_some(candidate);
    }
    env::split_paths(&path)
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(|dir| dir.join(name))
        .find(|candidate| executable(candidate))
}

/// Create `path` only when it is absent; `O_EXCL` keeps the test atomic, so an
/// editor's atomic save is never truncated.
pub fn write_if_absent(path: &Path, contents: &str) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        create_dir_private(parent)?;
    }
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    file.write_all(contents.as_bytes())
}

/// The staging name [`write_atomic`] writes through, so anything cleaning up
/// after it (a `.tmp` a crash left behind) does not spell the rule its own way.
pub fn tmp_path(path: &Path) -> PathBuf {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".{}.tmp", process::id()));
    PathBuf::from(tmp)
}

/// Write the pid-suffixed staging file, then rename: a reader only ever sees a
/// whole file, and two cores never share one staging name.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_atomic_with(path, |file| file.write_all(bytes))
}

/// [`write_atomic`] for a body a closure writes, so a caller holding large
/// pieces streams them instead of assembling the bytes first.
pub fn write_atomic_with(
    path: &Path,
    write: impl FnOnce(&mut fs::File) -> io::Result<()>,
) -> io::Result<()> {
    StagedWrite::write(path, write)?.commit()
}

pub(crate) struct StagedWrite {
    destination: PathBuf,
    temporary: Option<PathBuf>,
}

impl StagedWrite {
    pub(crate) fn write(
        path: &Path,
        write: impl FnOnce(&mut fs::File) -> io::Result<()>,
    ) -> io::Result<Self> {
        let temporary = tmp_path(path);
        let mut file = fs::File::create(&temporary)?;
        let staged = Self {
            destination: path.to_path_buf(),
            temporary: Some(temporary),
        };
        write(&mut file)?;
        Ok(staged)
    }

    pub(crate) fn path(&self) -> &Path {
        self.temporary
            .as_deref()
            .expect("only commit clears the staging path")
    }

    pub(crate) fn commit(mut self) -> io::Result<()> {
        fs::rename(self.path(), &self.destination)?;
        self.temporary = None;
        Ok(())
    }
}

impl Drop for StagedWrite {
    fn drop(&mut self) {
        if let Some(path) = &self.temporary {
            let _ = fs::remove_file(path);
        }
    }
}

/// Flatpak apps live in `<installation>/exports/share`, which only reaches
/// `XDG_DATA_DIRS` from a login shell; runs before GLib caches the dirs.
pub fn ensure_flatpak_data_dirs() {
    let mut dirs: Vec<String> = crate::system::xdg::data_dirs()
        .iter()
        .map(|dir| dir.display().to_string())
        .collect();
    let mut exports: Vec<String> = Vec::new();
    if let Some(user) = crate::system::xdg::data_home() {
        exports.push(user.join("flatpak/exports/share").display().to_string());
    }
    exports.push("/var/lib/flatpak/exports/share".to_string());
    exports.retain(|dir| Path::new(dir).is_dir() && !dirs.contains(dir));
    if exports.is_empty() {
        return;
    }
    exports.append(&mut dirs);
    // SAFETY: `main` calls this before any other thread exists.
    unsafe {
        env::set_var("XDG_DATA_DIRS", exports.join(":"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_dirs_are_created_0700() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/private");
        create_dir_private(&path).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
    }

    #[test]
    fn which_in_scans_the_path_and_checks_the_exec_bit() {
        let dir = tempfile::tempdir().unwrap();
        let write = |path: &Path, mode: u32| {
            fs::write(path, "#!/bin/sh\n").unwrap();
            let mut perms = fs::metadata(path).unwrap().permissions();
            perms.set_mode(mode);
            fs::set_permissions(path, perms).unwrap();
        };
        let tool = dir.path().join("tool");
        write(&tool, 0o755);
        let plain = dir.path().join("plain");
        write(&plain, 0o644);
        let path = dir.path().to_str().unwrap();

        assert_eq!(which_in(path, "tool").as_deref(), Some(tool.as_path()));
        assert_eq!(which_in(path, "plain"), None, "the exec bit decides");
        assert_eq!(which_in(path, "missing"), None);
        assert_eq!(
            which_in(path, tool.to_str().unwrap()).as_deref(),
            Some(tool.as_path()),
            "a name with a slash is a path"
        );
        assert_eq!(which_in(path, plain.to_str().unwrap()), None);

        let first = tempfile::tempdir().unwrap();
        write(&first.path().join("tool"), 0o755);
        let joined = format!("{}:{}", first.path().display(), dir.path().display());
        assert_eq!(
            which_in(&joined, "tool").as_deref(),
            Some(first.path().join("tool").as_path()),
            "the first entry wins"
        );
    }

    #[test]
    fn writing_a_missing_file_never_truncates_an_existing_one() {
        let dir = env::temp_dir().join(format!("wayrun-write-if-absent-{}", process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("x.toml");

        write_if_absent(&path, "first").unwrap();
        assert!(write_if_absent(&path, "second").is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "first");

        let _ = fs::remove_dir_all(&dir);
    }
}
