//! The host-local rendezvous root for privileged app-server RPC sockets.
//!
//! Every listener uses this root, which sandboxes hide even before a daemon
//! starts. It must not depend on HOME, TMPDIR, CODEX_HOME, or command settings.

use std::ffi::CStr;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::path::PathBuf;

/// Returns the fixed executor-local directory that every sandbox must hide.
pub fn shared_daemon_socket_directory() -> io::Result<PathBuf> {
    // Resolve the system alias /tmp -> /private/tmp on macOS.
    let temporary_root = fs::canonicalize("/tmp")?;
    let uid = unsafe { libc::geteuid() };
    Ok(temporary_root.join(format!("codex-daemon-{uid}")))
}

/// Persistent daemon state must live beyond temporary-directory cleanup.
pub fn shared_daemon_data_directory() -> io::Result<PathBuf> {
    let uid = unsafe { libc::geteuid() };
    let mut storage = vec![0; 16 * 1024];
    loop {
        let mut record = std::mem::MaybeUninit::<libc::passwd>::uninit();
        let mut entry = std::ptr::null_mut();
        // SAFETY: the supplied buffer and record are valid for the call and
        // remain alive while the returned passwd entry is read.
        let status = unsafe {
            libc::getpwuid_r(
                uid,
                record.as_mut_ptr(),
                storage.as_mut_ptr(),
                storage.len(),
                &mut entry,
            )
        };
        match status {
            libc::ERANGE if storage.len() < 1024 * 1024 => storage.resize(storage.len() * 2, 0),
            0 if !entry.is_null() => {
                // SAFETY: getpwuid_r returned a passwd entry backed by storage.
                let directory = unsafe { (*entry).pw_dir };
                if directory.is_null() {
                    break;
                }
                // SAFETY: a passwd directory is a NUL-terminated POSIX pathname.
                let directory = unsafe { CStr::from_ptr(directory) };
                let home = Path::new(OsStr::from_bytes(directory.to_bytes()));
                if !home.is_absolute() {
                    break;
                }
                return Ok(fs::canonicalize(home)?.join(".codex-daemon-data"));
            }
            0 => break,
            error => return Err(io::Error::from_raw_os_error(error)),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "daemon user home is unavailable",
    ))
}

pub fn prepare_shared_daemon_data_directory() -> io::Result<PathBuf> {
    let directory = shared_daemon_data_directory()?;
    prepare_daemon_directory(&directory)?;
    Ok(directory)
}

/// Creates the reserved directory, rejecting symlinks and unsafe existing owners or modes.
pub fn prepare_shared_daemon_socket_directory() -> io::Result<PathBuf> {
    let directory = shared_daemon_socket_directory()?;
    prepare_daemon_directory(&directory)?;
    Ok(directory)
}

fn prepare_daemon_directory(directory: &Path) -> io::Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(directory) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let metadata = fs::symlink_metadata(directory)?;
    if !metadata.is_dir()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o777 != 0o700
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "app-server daemon directory must be a user-owned directory with mode 0700",
        ));
    }
    Ok(())
}
