//! A standalone profile server belongs to one local TUI. Only the private
//! rendezvous directory is shared. No provider credentials are copied into it.
use crate::AppServerTarget;
use codex_app_server_client::RemoteAppServerEndpoint;
use codex_app_server_client::verified_local_daemon_socket;
use codex_utils_absolute_path::AbsolutePathBuf;
use std::fs;
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Child;
use tokio::process::Command;
use uuid::Uuid;

const DIRECTORY: &str = "profile-servers";
const OPT_IN: &str = "CODEX_FORK_PROFILE_SERVER";

fn private(meta: &fs::Metadata) -> bool {
    // SAFETY: geteuid has no preconditions.
    meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o077 == 0
}

fn registry(home: &Path, create: bool) -> io::Result<PathBuf> {
    let path = home.join(DIRECTORY);
    if create
        && let Err(err) = fs::DirBuilder::new().mode(0o700).create(&path)
        && err.kind() != io::ErrorKind::AlreadyExists
    {
        return Err(err);
    }
    let meta = fs::symlink_metadata(&path)?;
    if !meta.is_dir() || !private(&meta) || meta.mode() & 0o500 != 0o500 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "unsafe profile server directory",
        ));
    }
    Ok(path)
}

fn verified(alias: &Path) -> io::Result<Option<AbsolutePathBuf>> {
    let Some(path) = verified_local_daemon_socket(alias)? else {
        return Ok(None);
    };
    let meta = match fs::symlink_metadata(path.as_path()) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        result => result?,
    };
    if !meta.file_type().is_socket() || !private(&meta) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "unsafe profile server socket",
        ));
    }
    Ok(Some(path))
}

// An unreadable registry must not be mistaken for an empty registry. Falling
// back to resume in another server could start a second copy of a live thread.
fn entries(home: &Path) -> io::Result<Vec<PathBuf>> {
    let dir = match registry(home, false) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        result => result?,
    };
    let mut aliases = Vec::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "sock")
            && path
                .file_stem()
                .and_then(|s| s.to_str())
                .is_some_and(|s| Uuid::try_parse(s).is_ok())
        {
            aliases.push(path);
        }
    }
    Ok(aliases)
}

pub(crate) fn sockets(home: &Path) -> io::Result<Vec<AbsolutePathBuf>> {
    entries(home)?
        .into_iter()
        .filter_map(|alias| verified(&alias).transpose())
        .collect()
}

// A killed server cannot drop its transport guard. Only touch the lock of
// this verified, dead UUID, never a lock found by scanning the shared directory.
fn remove_stale_lock(socket: &Path) {
    use std::os::unix::fs::OpenOptionsExt;
    let path = socket.with_extension("lock");
    if let Ok(file) = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
        && file.try_lock().is_ok()
        && let Ok(meta) = file.metadata()
        && meta.is_file()
        && let Ok(current) = fs::symlink_metadata(&path)
        && (meta.dev(), meta.ino()) == (current.dev(), current.ino())
    {
        let _ = fs::remove_file(path);
    }
}

async fn clean_stale(alias: &Path) {
    // Names are random and never reused. Only an explicit refusal proves a
    // published server is gone. A timeout or permission error proves nothing.
    if let Ok(Some(path)) = verified(alias) {
        if matches!(tokio::time::timeout(Duration::from_millis(100), tokio::net::UnixStream::connect(path.as_path())).await,
            Ok(Err(err)) if err.kind() == io::ErrorKind::ConnectionRefused)
        {
            remove_stale_lock(path.as_path());
            let _ = fs::remove_file(path.as_path());
            let _ = fs::remove_file(alias);
        }
    } else if let Ok(Some(path)) = verified_local_daemon_socket(alias)
        && matches!(fs::symlink_metadata(path.as_path()), Err(err) if err.kind() == io::ErrorKind::NotFound)
    {
        remove_stale_lock(path.as_path());
        let _ = fs::remove_file(alias);
    }
}

pub(super) struct ProfileServer {
    child: Child,
    alias: PathBuf,
}

impl ProfileServer {
    pub(super) async fn launch(
        cli: &crate::Cli,
        home: &Path,
        cwd: &Path,
        target: &mut AppServerTarget,
    ) -> io::Result<Option<Self>> {
        let Some(profile) = cli.config_profile_v2.as_ref() else {
            return Ok(None);
        };
        if std::env::var(OPT_IN).ok().as_deref() != Some(profile.to_string().as_str()) {
            return Ok(None);
        }
        let dir = registry(home, true)?;
        for alias in entries(home)? {
            clean_stale(&alias).await;
        }
        let alias = dir.join(format!("{}.sock", Uuid::new_v4()));
        let mut command = Command::new(std::env::current_exe()?);
        command
            .current_dir(cwd)
            .env("CODEX_HOME", home)
            .env_remove(OPT_IN)
            .env("CODEX_INTERNAL_APP_SERVER_REMOTE_CONTROL_DISABLED", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .args(["app-server", "--profile"])
            .arg(profile.to_string())
            .arg("--exit-on-parent-close")
            .arg("--listen")
            .arg(format!(
                "unix://{}",
                alias
                    .to_str()
                    .ok_or_else(|| io::Error::other("profile socket path must be UTF-8"))?
            ));
        if cli.strict_config {
            command.arg("--strict-config");
        }
        for entry in &cli.config_overrides.raw_overrides {
            command.arg("-c").arg(entry);
        }
        let mut server = Self {
            child: command.spawn()?,
            alias,
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(status) = server.child.try_wait()? {
                clean_stale(&server.alias).await;
                return Err(io::Error::other(format!(
                    "profile app-server exited during startup ({status})"
                )));
            }
            if let Some(socket_path) = verified(&server.alias)? {
                *target = AppServerTarget::LocalDaemon {
                    endpoint: RemoteAppServerEndpoint::UnixSocket { socket_path },
                    allow_embedded_fallback: false,
                };
                return Ok(Some(server));
            }
            if tokio::time::Instant::now() >= deadline {
                server.stop().await;
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "profile app-server did not publish its socket",
                ));
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    }

    pub(super) async fn stop(mut self) {
        drop(self.child.stdin.take());
        if tokio::time::timeout(Duration::from_secs(12), self.child.wait())
            .await
            .is_err()
        {
            let _ = self.child.kill().await;
        }
        clean_stale(&self.alias).await;
    }
}

#[test]
fn stale_lock_cleanup_respects_live_locks() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let socket = dir.path().join("physical");
    let lock = socket.with_extension("lock");
    let file = fs::File::create(&lock)?;
    file.try_lock()?;
    remove_stale_lock(&socket);
    assert!(lock.exists());
    drop(file);
    remove_stale_lock(&socket);
    assert!(!lock.exists());
    Ok(())
}
