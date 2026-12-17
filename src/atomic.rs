//! Durable whole-file replacement.

use std::fs;
use std::io::Write as _;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{anyhow, Context as _, Result};

static NEXT_TEMP_FILE: AtomicUsize = AtomicUsize::new(0);

/// Creates the temporary file beside `path` that replaces it, with `mode` before the umask.
fn open_temporary(path: &Path, mode: u32) -> Result<(PathBuf, fs::File)> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("{} has no parent directory", path.display()))?;
    let name = path
        .file_name()
        .ok_or_else(|| anyhow!("{} has no file name", path.display()))?
        .to_string_lossy();
    for _ in 0..128 {
        let sequence = NEXT_TEMP_FILE.fetch_add(1, Ordering::Relaxed);
        let temporary = parent.join(format!(".{name}.{}.{}.tmp", std::process::id(), sequence));
        match fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(mode)
            .open(&temporary)
        {
            Ok(file) => return Ok((temporary, file)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("creating temporary {}", temporary.display()));
            }
        }
    }
    Err(anyhow!(
        "could not allocate a temporary replacement for {}",
        path.display()
    ))
}

fn cleanup_temporary(temporary: &Path, error: anyhow::Error) -> anyhow::Error {
    match fs::remove_file(temporary) {
        Ok(()) => error,
        Err(cleanup) => error.context(format!(
            "removing temporary {} after failed replacement: {cleanup}",
            temporary.display()
        )),
    }
}

/// Replaces `path` only after its complete new contents are durable.
///
/// # Errors
///
/// Returns an error when its parent or temporary file cannot be created, bytes cannot be
/// written and synced, the replacement cannot be renamed, or the parent directory cannot be
/// synced.
pub fn write_replace(path: &Path, bytes: &[u8]) -> Result<()> {
    replace(path, bytes, 0o666)
}

/// Replaces `path` as [`write_replace`] does, with a file only its owner can read or write: the
/// fetch's own state, which can name what the deployment excludes and which no session reads.
///
/// # Errors
///
/// Returns an error as [`write_replace`] does.
pub fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    replace(path, bytes, 0o600)
}

fn replace(path: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("{} has no parent directory", path.display()))?;
    fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    let (temporary, mut file) = open_temporary(path, mode)?;
    let write_result: Result<()> = (|| {
        file.write_all(bytes)
            .with_context(|| format!("writing temporary {}", temporary.display()))?;
        file.sync_all()
            .with_context(|| format!("syncing temporary {}", temporary.display()))
    })();
    drop(file);
    if let Err(error) = write_result {
        return Err(cleanup_temporary(&temporary, error));
    }
    if let Err(error) =
        fs::rename(&temporary, path).with_context(|| format!("replacing {}", path.display()))
    {
        return Err(cleanup_temporary(&temporary, error));
    }
    fs::File::open(parent)
        .with_context(|| format!("opening {} for sync", parent.display()))?
        .sync_all()
        .with_context(|| format!("syncing {}", parent.display()))
}

/// Closes `path`, or each file under it when it is a directory, to every user but its owner, as
/// [`write_private`] writes one, and answers each it could not close with why. Directories stay
/// as they are, so a user that may list one learns no more than the names of its files. A link
/// is not followed, and a path that is not there is nothing to close.
#[must_use]
pub fn close_to_others(path: &Path) -> Vec<(PathBuf, std::io::Error)> {
    let mut failed = Vec::new();
    close_under(path, &mut failed);
    failed
}

fn close_under(path: &Path, failed: &mut Vec<(PathBuf, std::io::Error)>) {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
        Err(error) => {
            failed.push((path.to_owned(), error));
            return;
        }
    };
    if metadata.is_dir() {
        match fs::read_dir(path) {
            Ok(entries) => {
                for entry in entries {
                    match entry {
                        Ok(entry) => close_under(&entry.path(), failed),
                        Err(error) => failed.push((path.to_owned(), error)),
                    }
                }
            }
            Err(error) => failed.push((path.to_owned(), error)),
        }
    } else if metadata.is_file() {
        let mode = metadata.permissions().mode();
        if mode & 0o077 != 0 {
            if let Err(error) = close_file(path, mode) {
                failed.push((path.to_owned(), error));
            }
        }
    }
}

/// Closes the file at `path`, whose mode is `mode`, to every user but its owner, through a
/// descriptor opened without following a link: a link put in its place between the read of its
/// mode and this call is opened as the link it is, not as whatever it names, so a user who can
/// write the directory cannot have the owner of this process change another file's mode.
fn close_file(path: &Path, mode: u32) -> std::io::Result<()> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    file.set_permissions(fs::Permissions::from_mode(mode & 0o7700))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::Path;

    use super::{close_to_others, write_private};

    use anyhow::{Context as _, Result};

    fn mode(path: &Path) -> Result<u32> {
        Ok(fs::metadata(path)
            .with_context(|| format!("reading {}", path.display()))?
            .permissions()
            .mode()
            & 0o7777)
    }

    /// A link in place of a file is closed as the link it is, not as the file it names: a user
    /// who can write a directory of the fetch's state cannot have this process close a file
    /// elsewhere. A link to a file names no file of this state to close, so nothing changes.
    /// Control: a plain file of that state is closed.
    #[test]
    fn a_link_in_place_of_a_state_file_closes_nothing_it_names() -> Result<()> {
        let root = std::env::temp_dir().join(format!("ctx-atomic-{}", std::process::id()));
        fs::create_dir_all(root.join("state"))?;
        let elsewhere = root.join("elsewhere.json");
        write_private(&elsewhere, b"{}\n")?;
        fs::set_permissions(&elsewhere, fs::Permissions::from_mode(0o644))?;
        let linked = root.join("state/linked.json");
        std::os::unix::fs::symlink(&elsewhere, &linked)?;
        let plain = root.join("state/plain.json");
        write_private(&plain, b"{}\n")?;
        fs::set_permissions(&plain, fs::Permissions::from_mode(0o644))?;

        let failed = close_to_others(&root.join("state"));
        let modes = (mode(&plain)?, mode(&elsewhere)?);
        let _ = fs::remove_dir_all(&root);

        assert!(failed.is_empty(), "{failed:?}");
        assert_eq!(modes, (0o600, 0o644));
        Ok(())
    }
}
