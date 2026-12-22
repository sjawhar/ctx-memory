//! Durable whole-file replacement, and closing files to every user but their owner.

use std::ffi::{CStr, CString};
use std::fs;
use std::io::Write as _;
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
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

/// Checks that a private file can be created and hard-linked beside `path` without touching it.
pub(crate) fn check_private_create(path: &Path) -> Result<()> {
    let (temporary, file) = open_temporary(path, 0o600)?;
    let probe = temporary.with_extension("lnk");
    let linked = link_new(&temporary, &file, &probe);
    drop(file);
    linked
        .and_then(|()| fs::remove_file(&probe))
        .with_context(|| format!("testing temporary hard link {}", probe.display()))
        .map_err(|error| cleanup_temporary(&temporary, error))?;
    fs::remove_file(&temporary)
        .with_context(|| format!("removing temporary {}", temporary.display()))
}

fn link_new(temporary: &Path, file: &fs::File, path: &Path) -> std::io::Result<()> {
    if let Err(error) = fs::hard_link(temporary, path) {
        // A remote filesystem can report failure after making the link. Only accept the
        // destination if it names this open file, not a symlink or a competing writer's file.
        if !file
            .metadata()
            .ok()
            .zip(fs::symlink_metadata(path).ok())
            .is_some_and(|(staged, destination)| {
                staged.nlink() == 2
                    && staged.dev() == destination.dev()
                    && staged.ino() == destination.ino()
            })
        {
            return Err(error);
        }
    }
    Ok(())
}

/// Writes a private file without replacing an existing destination. The complete file becomes
/// visible in one operation, even if another writer created the destination in the meantime.
pub(crate) fn create_private(
    path: &Path,
    write: impl FnOnce(&mut fs::File) -> Result<()>,
) -> Result<()> {
    let (temporary, mut file) = open_temporary(path, 0o600)?;
    let staged = write(&mut file).and_then(|()| file.sync_all().context("syncing private capture"));
    let published = staged.and_then(|()| {
        link_new(&temporary, &file, path)
            .with_context(|| format!("publishing new private file {}", path.display()))
    });
    drop(file);
    published.map_err(|error| cleanup_temporary(&temporary, error))?;
    if let Err(error) = fs::remove_file(&temporary) {
        eprintln!(
            "warning: removing temporary {} after publication: {error}",
            temporary.display()
        );
    }
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if let Err(error) = fs::File::open(parent).and_then(|directory| directory.sync_all()) {
        // The capture is already visible; do not report that publication failed.
        eprintln!(
            "warning: syncing {} after publication: {error}",
            parent.display()
        );
    }
    Ok(())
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
/// as they are, so a user that may list one learns no more than the names of its files. A path
/// that is not there, or that is a link, is nothing to close.
///
/// Each component under `path` is opened relative to its parent's descriptor and never through
/// a link ([`open_at`] with `O_NOFOLLOW`), and a file's mode is changed through its own
/// descriptor once `fstat` says it is a regular file ([`close_file_at`]). So a directory or a
/// file swapped for a link while the walk runs closes nothing the link names, and one swapped
/// for a FIFO is opened without waiting on a writer and left as it is.
#[must_use]
pub fn close_to_others(path: &Path) -> Vec<(PathBuf, std::io::Error)> {
    let mut failed = Vec::new();
    let Ok(name) = CString::new(path.as_os_str().as_bytes()) else {
        return failed;
    };
    match open_at(libc::AT_FDCWD, &name, libc::O_NOFOLLOW | libc::O_NONBLOCK) {
        Ok(opened) => close_opened(opened, path, &mut failed),
        Err(error) if not_there_or_a_link(&error) => {}
        Err(error) => failed.push((path.to_owned(), error)),
    }
    failed
}

/// Closes `opened`, which is `path`, to every user but its owner: each file under it, when it
/// is a directory, and itself when it is a regular file.
fn close_opened(opened: OwnedFd, path: &Path, failed: &mut Vec<(PathBuf, std::io::Error)>) {
    let file = fs::File::from(opened);
    match file.metadata() {
        Ok(metadata) if metadata.is_dir() => close_under(&OwnedFd::from(file), path, failed),
        Ok(metadata) if metadata.is_file() => {
            if let Err(error) = close_file(&file, metadata.permissions().mode()) {
                failed.push((path.to_owned(), error));
            }
        }
        Ok(_) => {}
        Err(error) => failed.push((path.to_owned(), error)),
    }
}

/// Closes each file under the directory `dir`, which is `path`, to every user but its owner.
fn close_under(dir: &OwnedFd, path: &Path, failed: &mut Vec<(PathBuf, std::io::Error)>) {
    let entries = match entries(dir) {
        Ok(entries) => entries,
        Err(error) => {
            failed.push((path.to_owned(), error));
            return;
        }
    };
    for (name, kind) in entries {
        let child = path.join(std::ffi::OsStr::from_bytes(name.to_bytes()));
        let closed = match kind {
            libc::DT_DIR => open_directory_at(dir.as_raw_fd(), &name)
                .map(|opened| close_under(&opened, &child, failed)),
            libc::DT_REG => close_file_at(dir.as_raw_fd(), &name).map(|_| ()),
            // A file system that gives no kind: what opens decides.
            libc::DT_UNKNOWN => {
                open_at(dir.as_raw_fd(), &name, libc::O_NOFOLLOW | libc::O_NONBLOCK)
                    .map(|opened| close_opened(opened, &child, failed))
            }
            // A link, a FIFO, a socket or a device names no file of this state to close.
            _ => continue,
        };
        match closed {
            Ok(()) => {}
            Err(error) if not_there_or_a_link(&error) => {}
            Err(error) => failed.push((child, error)),
        }
    }
}

/// Opens the directory `name` names under the directory `dir`, without following a link.
fn open_directory_at(dir: RawFd, name: &CStr) -> std::io::Result<OwnedFd> {
    open_at(dir, name, libc::O_DIRECTORY | libc::O_NOFOLLOW)
}

/// Closes the file `name` names under the directory `dir` to every user but its owner, and
/// answers whether it changed its mode: it opens it without following a link and without
/// waiting on a FIFO's writer, and changes the mode of what it opened only when `fstat` says
/// that is a regular file.
fn close_file_at(dir: RawFd, name: &CStr) -> std::io::Result<bool> {
    let file = fs::File::from(open_at(dir, name, libc::O_NOFOLLOW | libc::O_NONBLOCK)?);
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Ok(false);
    }
    close_file(&file, metadata.permissions().mode())
}

/// Closes the regular file `file`, whose mode is `mode`, to every user but its owner, through
/// its own descriptor; answers whether it changed the mode.
fn close_file(file: &fs::File, mode: u32) -> std::io::Result<bool> {
    let open_to_others = mode & 0o077 != 0;
    if open_to_others {
        file.set_permissions(fs::Permissions::from_mode(mode & 0o7700))?;
    }
    Ok(open_to_others)
}

/// Opens `name` read-only relative to the directory `dir` (or the working directory, for
/// `AT_FDCWD`), with `flags` beside `O_RDONLY | O_CLOEXEC`.
fn open_at(dir: RawFd, name: &CStr, flags: libc::c_int) -> std::io::Result<OwnedFd> {
    // `name` is a NUL-terminated string that outlives the call.
    let descriptor =
        unsafe { libc::openat(dir, name.as_ptr(), flags | libc::O_RDONLY | libc::O_CLOEXEC) };
    if descriptor == -1 {
        return Err(std::io::Error::last_os_error());
    }
    // `descriptor` is the descriptor `openat` just opened, which nothing else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(descriptor) })
}

/// Whether `error` says an entry is not there, or is no longer what it was listed as: a link
/// `O_NOFOLLOW` would not follow (`ELOOP`), or anything but a directory where one was listed
/// (`ENOTDIR`, which Linux answers for a link opened with `O_DIRECTORY | O_NOFOLLOW`).
fn not_there_or_a_link(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::NotFound
        || matches!(error.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR))
}

/// The names in the directory `dir` but `.` and `..`, each with the kind `readdir` gives it.
fn entries(dir: &OwnedFd) -> std::io::Result<Vec<(CString, u8)>> {
    // `dir` is an open descriptor this call does not close; `fdopendir` takes this copy of it.
    let copy = unsafe { libc::fcntl(dir.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    if copy == -1 {
        return Err(std::io::Error::last_os_error());
    }
    // `copy` is a descriptor of a directory this call owns.
    let stream = unsafe { libc::fdopendir(copy) };
    if stream.is_null() {
        let error = std::io::Error::last_os_error();
        // `fdopendir` failed, so `copy` is still this call's to close.
        unsafe { libc::close(copy) };
        return Err(error);
    }
    let mut names = Vec::new();
    let read = loop {
        // `readdir` answers null both at the end and on an error; only errno tells them apart,
        // and the `errno` crate reads and writes it on every platform this builds for.
        errno::set_errno(errno::Errno(0));
        // `stream` is the open stream `fdopendir` gave.
        let entry = unsafe { libc::readdir(stream) };
        if entry.is_null() {
            let error = std::io::Error::from(errno::errno());
            break if error.raw_os_error() == Some(0) {
                Ok(())
            } else {
                Err(error)
            };
        }
        // `entry` is the entry `readdir` gave, valid until the next call on `stream`.
        let (name, kind) = unsafe { (CStr::from_ptr((*entry).d_name.as_ptr()), (*entry).d_type) };
        if name.to_bytes() != b"." && name.to_bytes() != b".." {
            names.push((name.to_owned(), kind));
        }
    };
    // `stream` is the stream `fdopendir` gave; closing it closes `copy`.
    unsafe { libc::closedir(stream) };
    read.map(|()| names)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::Path;

    use super::{close_file_at, close_to_others, link_new, open_directory_at, write_private};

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

    /// A scratch directory for one test, open as a descriptor the walk would hold.
    fn scratch(label: &str) -> Result<(std::path::PathBuf, fs::File)> {
        let root = std::env::temp_dir().join(format!("ctx-atomic-{label}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("state"))?;
        let state = fs::File::open(root.join("state"))?;
        Ok((root, state))
    }

    #[test]
    fn a_failed_link_call_only_accepts_the_same_inode() -> Result<()> {
        let (root, _) = scratch("link-already-created")?;
        let staged = root.join("staged");
        let file = fs::File::create(&staged)?;
        let linked = root.join("linked");
        let symlink = root.join("symlink");
        fs::hard_link(&staged, &linked)?;
        std::os::unix::fs::symlink(&staged, &symlink)?;

        // Both syscalls encounter existing names, but only one already has the desired link.
        let already_linked = link_new(&staged, &file, &linked);
        let not_linked = link_new(&staged, &file, &symlink);
        fs::remove_dir_all(&root)?;

        already_linked?;
        let error = not_linked
            .err()
            .context("accepted a symlink to the staged file")?;
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        Ok(())
    }

    /// The walk holds a directory's descriptor and opens each entry it listed by name. An entry
    /// listed as a file and swapped for a link to a file elsewhere before it is opened, the race
    /// this checks deterministically by opening the link itself, closes nothing: the open does
    /// not follow the link. Control: the same file opened by its own name is closed.
    #[test]
    fn a_file_swapped_for_a_link_after_the_listing_closes_nothing_it_names() -> Result<()> {
        use std::os::fd::AsRawFd as _;
        let (root, state) = scratch("file-swap")?;
        let elsewhere = root.join("elsewhere.json");
        write_private(&elsewhere, b"{}\n")?;
        fs::set_permissions(&elsewhere, fs::Permissions::from_mode(0o644))?;
        std::os::unix::fs::symlink(&elsewhere, root.join("state/swapped.json"))?;
        std::os::unix::fs::symlink(&elsewhere, root.join("own.json"))?;

        let swapped = close_file_at(state.as_raw_fd(), c"swapped.json");
        let swapped_mode = mode(&elsewhere)?;
        let own = close_file_at(fs::File::open(&root)?.as_raw_fd(), c"elsewhere.json");
        let own_mode = mode(&elsewhere)?;
        let _ = fs::remove_dir_all(&root);

        let error = swapped.err().context("a link was opened")?;
        assert_eq!(error.raw_os_error(), Some(libc::ELOOP), "{error}");
        assert_eq!(swapped_mode, 0o644);
        assert!(own?);
        assert_eq!(own_mode, 0o600);
        Ok(())
    }

    /// A directory listed under the state and swapped for a link to a directory elsewhere
    /// before the walk enters it, the race this checks by opening the link itself, is not
    /// entered: the open does not follow the link, so no file the link reaches is closed.
    /// Control: the directory the link names opens by its own name.
    #[test]
    fn a_directory_swapped_for_a_link_after_the_listing_is_not_entered() -> Result<()> {
        use std::os::fd::AsRawFd as _;
        let (root, state) = scratch("directory-swap")?;
        fs::create_dir_all(root.join("elsewhere"))?;
        std::os::unix::fs::symlink(root.join("elsewhere"), root.join("state/swapped"))?;

        let swapped = open_directory_at(state.as_raw_fd(), c"swapped");
        let own = open_directory_at(fs::File::open(&root)?.as_raw_fd(), c"elsewhere");
        let _ = fs::remove_dir_all(&root);

        let error = swapped.err().context("a link to a directory was opened")?;
        assert!(
            matches!(error.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)),
            "{error}"
        );
        assert!(own.is_ok(), "{own:?}");
        Ok(())
    }

    /// An entry listed as a file and swapped for a FIFO before it is opened, the race this
    /// checks by opening a FIFO by name, is opened without waiting on a writer, and its mode is
    /// left as it is: only a regular file is closed. Control: a regular file is closed.
    #[test]
    fn a_file_swapped_for_a_fifo_is_neither_waited_on_nor_closed() -> Result<()> {
        use std::os::fd::AsRawFd as _;
        let (root, state) = scratch("fifo-swap")?;
        let fifo = root.join("state/swapped.json");
        let path = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes())?;
        // `path` is a NUL-terminated string that outlives the call.
        anyhow::ensure!(
            unsafe { libc::mkfifo(path.as_ptr(), 0o644) } == 0,
            "making a FIFO: {}",
            std::io::Error::last_os_error()
        );
        fs::set_permissions(&fifo, fs::Permissions::from_mode(0o644))?;
        let plain = root.join("state/plain.json");
        write_private(&plain, b"{}\n")?;
        fs::set_permissions(&plain, fs::Permissions::from_mode(0o644))?;

        let descriptor = state.as_raw_fd();
        let (done, answered) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ =
                done.send(close_file_at(descriptor, c"swapped.json").map_err(|e| e.to_string()));
        });
        let swapped = answered.recv_timeout(std::time::Duration::from_secs(5));
        let fifo_mode = mode(&fifo)?;
        let closed = close_file_at(descriptor, c"plain.json");
        let plain_mode = mode(&plain)?;
        drop(state);
        let _ = fs::remove_dir_all(&root);

        let swapped = swapped.context("opening the FIFO waited on a writer")?;
        assert_eq!(swapped, Ok(false));
        assert_eq!(fifo_mode, 0o644);
        assert!(closed?);
        assert_eq!(plain_mode, 0o600);
        Ok(())
    }
}
