//! Managed daemon lifecycle through the public CLI, using isolated standalone fixtures.
#![cfg(unix)]

#[path = "app_server_daemon/support.rs"]
mod support;

use support::TestDaemon;
use support::signal;
use support::wait_for_exit;

use std::process::Command;
use std::process::Stdio;
use std::time::Duration;
use std::time::Instant;

use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use pretty_assertions::assert_eq;
use serde_json::Value;

#[test]
fn managed_daemon_restarts_from_deleted_working_directory() -> Result<()> {
    let daemon = TestDaemon::new()?;
    let project = daemon.home.path().join("project");
    std::fs::create_dir(&project)?;
    let started = daemon
        .command()
        .current_dir(&project)
        .args(["app-server", "daemon", "start"])
        .output()?;
    ensure!(
        started.status.success(),
        "{}",
        String::from_utf8_lossy(&started.stderr)
    );
    let old_pid = daemon.pid("app-server.pid")?;
    let old_updater_pid = daemon.pid("app-server-updater.pid")?;
    signal(old_updater_pid, libc::SIGTERM)?;
    wait_for_exit(old_updater_pid)?;

    // Delete the restart caller's cwd without changing the test process's cwd.
    let restarted = Command::new("/bin/sh")
        .args([
            "-c",
            "rmdir \"$1\" && exec \"$2\" app-server daemon restart",
            "restart",
        ])
        .arg(&project)
        .arg(&daemon.codex)
        .current_dir(&project)
        .env("CODEX_HOME", daemon.home.path())
        .output()?;
    ensure!(
        restarted.status.success(),
        "{}",
        String::from_utf8_lossy(&restarted.stderr)
    );
    let restarted: Value = serde_json::from_slice(&restarted.stdout)?;
    assert_eq!(restarted["status"], "restarted");
    assert_ne!(daemon.pid("app-server.pid")?, old_pid);
    assert_ne!(daemon.pid("app-server-updater.pid")?, old_updater_pid);
    assert_eq!(daemon.lifecycle("version")?["status"], "running");
    let updater_socket = daemon
        .home
        .path()
        .join("app-server-daemon/app-server-updater.sock");
    let deadline = Instant::now() + Duration::from_secs(30);
    while std::os::unix::net::UnixStream::connect(&updater_socket).is_err() {
        ensure!(
            Instant::now() < deadline,
            "replacement updater did not become ready"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

#[test]
fn bootstrap_updater_is_ready_in_deep_codex_home() -> Result<()> {
    let mut daemon = TestDaemon::new()?;
    let deep_home = tempfile::Builder::new()
        .prefix(&"deep-codex-home-".repeat(8))
        .tempdir_in("/tmp")?;
    for name in ["packages", "app-server-daemon"] {
        std::fs::rename(daemon.home.path().join(name), deep_home.path().join(name))?;
    }
    daemon.home = deep_home;
    let state = daemon.home.path().join("app-server-daemon");
    std::fs::write(
        state.join("settings.json"),
        br#"{"shutdownGraceSeconds":0}"#,
    )?;
    let socket = state.join("app-server-updater.sock");
    let result = daemon.lifecycle("bootstrap")?;
    assert_eq!(result["autoUpdateEnabled"], true);
    assert_eq!(result["status"], "bootstrapped");
    signal(daemon.pid("app-server-updater.pid")?, /*signal*/ 0)?;
    let target = socket.canonicalize()?;
    let _connection = std::os::unix::net::UnixStream::connect(target)?;
    assert_eq!(daemon.lifecycle("version")?["status"], "running");
    Ok(())
}

#[test]
fn bootstrap_reports_updater_bind_failure() -> Result<()> {
    let daemon = TestDaemon::new()?;
    let state = daemon.home.path().join("app-server-daemon");
    std::fs::write(
        state.join("settings.json"),
        br#"{"shutdownGraceSeconds":0}"#,
    )?;
    let socket = state.join("app-server-updater.sock");
    std::fs::write(&socket, b"not a socket")?;
    let result = daemon
        .command()
        .args(["app-server", "daemon", "bootstrap"])
        .output()?;
    assert!(!result.status.success());
    assert_eq!(std::fs::read(socket)?, b"not a socket");
    assert_eq!(daemon.lifecycle("version")?["status"], "running");
    Ok(())
}

#[test]
fn start_applies_feature_overrides_only_when_launching() -> Result<()> {
    let daemon = TestDaemon::new()?;
    let settings_path = daemon.home.path().join("app-server-daemon/settings.json");
    std::fs::write(
        &settings_path,
        br#"{"updater":{"autoUpdateEnabled":false}}"#,
    )?;
    let mut previous_pid = None;
    for (prefer_mxc, expected_status) in [(true, "started"), (false, "alreadyRunning")] {
        let output = daemon
            .command()
            .args(["app-server", "daemon", "start", "-c"])
            .arg(format!("features.prefer_mxc={prefer_mxc}"))
            .output()?;
        ensure!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let output: Value = serde_json::from_slice(&output.stdout)?;
        assert_eq!(output["status"], expected_status);
        let settings: Value = serde_json::from_slice(&std::fs::read(&settings_path)?)?;
        assert_eq!(
            settings["featureOverrides"],
            serde_json::json!({"prefer_mxc": true})
        );
        let pid = daemon.pid("app-server.pid")?;
        if let Some(previous_pid) = previous_pid {
            assert_eq!(pid, previous_pid);
        }
        previous_pid = Some(pid);
    }
    Ok(())
}

#[test]
fn explicit_restart_applies_feature_overrides_and_preserves_saved_settings() -> Result<()> {
    let daemon = TestDaemon::new()?;
    let settings_path = daemon.home.path().join("app-server-daemon/settings.json");
    std::fs::write(
        &settings_path,
        serde_json::to_vec(&serde_json::json!({
            "shutdownGraceSeconds": 0,
            "updater": { "autoUpdateEnabled": false },
            "featureOverrides": {
                "api_key_model_discovery": false,
                "auth_elicitation": true,
                "retired_toggle": true,
                "guardianv3.shadow_enabled": false,
                "connectors": true,
                "apps": true
            }
        }))?,
    )?;
    let mut previous_pid = None;
    // Start from a stopped daemon, change running settings, and restart again
    // with omitted flags. Every explicit restart replaces the process.
    for (args, discovery) in [
        (
            vec![
                "--enable",
                "api_key_model_discovery",
                "--disable",
                "connectors",
                "-c",
                "features.network_proxy.enabled=false",
                "-c",
                "features.send_message_to_user_async.root_agent=true",
            ],
            true,
        ),
        (vec!["--disable", "api_key_model_discovery"], false),
        (vec!["-c", "features.api_key_model_discovery=true"], true),
        (vec![], true),
    ] {
        let output = daemon
            .command()
            .args(["app-server", "daemon", "restart"])
            .args(args)
            .output()?;
        ensure!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let output: Value = serde_json::from_slice(&output.stdout)?;
        assert_eq!(output["status"], "restarted");
        let pid = output["pid"].as_u64().context("restarted daemon PID")?;
        assert_ne!(Some(pid), previous_pid);
        previous_pid = Some(pid);
        let settings: Value = serde_json::from_slice(&std::fs::read(&settings_path)?)?;
        assert_eq!(
            settings["featureOverrides"],
            serde_json::json!({
                "api_key_model_discovery": discovery,
                "auth_elicitation": true,
                "retired_toggle": true,
                "guardianv3.shadow_enabled": false,
                "apps": false,
                "network_proxy": false,
                "send_message_to_user_async": true
            })
        );
        assert_eq!(settings["updater"]["autoUpdateEnabled"], false);
    }
    // Non-toggle config keys must fail before stopping the daemon or saving settings.
    let saved_settings = std::fs::read(&settings_path)?;
    let mut errors = String::new();
    for action in ["start", "restart"] {
        let output = daemon
            .command()
            .args(["app-server", "daemon", action, "--enable", "tool_registry"])
            .output()?;
        assert!(!output.status.success());
        errors.push_str(&String::from_utf8(output.stderr)?);
        assert_eq!(std::fs::read(&settings_path)?, saved_settings);
        assert_eq!(Some(u64::from(daemon.pid("app-server.pid")?)), previous_pid);
    }
    insta::assert_snapshot!(
        errors,
        @"
        Error: daemon start requires a boolean feature toggle: tool_registry
        Error: daemon restart requires a boolean feature toggle: tool_registry
        "
    );
    assert_eq!(daemon.lifecycle("version")?["status"], "running");
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn managed_identity_survives_locale_and_timezone_changes() -> Result<()> {
    let daemon = TestDaemon::new()?;
    let mut original = Vec::new();
    let mut updater_pid = 0;
    let pid_file = daemon.home.path().join("app-server-daemon/app-server.pid");
    for (action, locale, timezone, expected_status) in [
        ("start", "C", "UTC0", "started"),
        ("version", "en_AU.UTF-8", "PST8PDT", "running"),
        ("restart", "en_AU.UTF-8", "PST8PDT", "restarted"),
        ("stop", "C", "UTC0", "stopped"),
    ] {
        let output = daemon
            .command()
            .args(["app-server", "daemon", action])
            .env("LC_ALL", locale)
            .env("TZ", timezone)
            .output()?;
        ensure!(
            output.status.success(),
            "daemon {action} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let output: Value = serde_json::from_slice(&output.stdout)?;
        assert_eq!(output["status"], expected_status);
        if action == "start" {
            updater_pid = daemon.pid("app-server-updater.pid")?;
            original = std::fs::read(&pid_file)?;
            let record: Value = serde_json::from_slice(&original)?;
            assert!(record["processIdentity"].is_object());
            // Older clients still receive the original, unnormalized ps value.
            let legacy = Command::new("ps")
                .args([
                    "-p",
                    &daemon.pid("app-server.pid")?.to_string(),
                    "-o",
                    "lstart=",
                ])
                .env("LC_ALL", locale)
                .env("TZ", timezone)
                .output()?;
            ensure!(legacy.status.success(), "failed to read legacy start time");
            assert_eq!(
                record["processStartTime"],
                String::from_utf8(legacy.stdout)?.trim()
            );
        } else if action == "version" {
            assert_eq!(output["backend"], "pid");
            assert_eq!(daemon.pid("app-server-updater.pid")?, updater_pid);
            assert_eq!(std::fs::read(&pid_file)?, original);

            // Finish startup promotion before deliberately restoring a legacy record.
            let updater_socket = daemon
                .home
                .path()
                .join("app-server-daemon/app-server-updater.sock");
            let deadline = Instant::now() + Duration::from_secs(30);
            while !updater_socket.exists() {
                ensure!(Instant::now() < deadline, "updater did not become ready");
                std::thread::sleep(Duration::from_millis(50));
            }
            let mut legacy: Value = serde_json::from_slice(&original)?;
            legacy
                .as_object_mut()
                .context("PID record object")?
                .remove("processIdentity");
            let legacy_bytes = serde_json::to_vec(&legacy)?;
            std::fs::write(&pid_file, &legacy_bytes)?;
            let result = daemon
                .command()
                .args(["app-server", "daemon", "version"])
                .env("LC_ALL", locale)
                .env("TZ", timezone)
                .output();
            let preserved = std::fs::read(&pid_file);
            // Restore the native identity before assertions so Drop can stop the daemon.
            std::fs::write(&pid_file, &original)?;
            let result = result?;
            assert!(!result.status.success());
            assert_eq!(preserved?, legacy_bytes);
            let stderr =
                String::from_utf8(result.stderr)?.replace(&legacy["pid"].to_string(), "[PID]");
            insta::assert_snapshot!(stderr, @"Error: cannot verify pid-managed process [PID]: legacy start time changed; PID record retained. Retry with the locale and timezone used to start the daemon. If the system clock changed, stop the original process before restarting the daemon");
        }
        if action == "restart" {
            assert_eq!(daemon.pid("app-server-updater.pid")?, updater_pid);
        }
    }
    assert!(!pid_file.exists());
    Ok(())
}

#[test]
fn package_ownership_check_does_not_start_an_updater() -> Result<()> {
    let daemon = TestDaemon::new()?;
    let output = daemon
        .command()
        .args([
            "app-server",
            "daemon",
            "pid-update-loop",
            "--check-package-ownership",
        ])
        .output()?;
    ensure!(
        output.status.success(),
        "ownership check failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let state = daemon.home.path().join("app-server-daemon");
    assert!(!state.join("app-server-updater.pid").exists());
    assert!(!state.join("daemon-updater.pid").exists());
    Ok(())
}

#[test]
fn managed_starts_ensure_one_updater_and_recover_a_missing_one() -> Result<()> {
    let daemon = TestDaemon::new()?;
    assert_eq!(daemon.lifecycle("start")?["status"], "started");
    let backend_pid = daemon.pid("app-server.pid")?;
    let updater_pid = daemon.pid("app-server-updater.pid")?;
    assert_ne!(backend_pid, updater_pid);

    assert_eq!(daemon.lifecycle("start")?["status"], "alreadyRunning");
    assert_eq!(daemon.pid("app-server.pid")?, backend_pid);
    assert_eq!(daemon.pid("app-server-updater.pid")?, updater_pid);

    signal(updater_pid, libc::SIGTERM)?;
    wait_for_exit(updater_pid)?;
    // A replacement updater also upgrades still-verifiable records left by an old CLI.
    let server_record_path = daemon.home.path().join("app-server-daemon/app-server.pid");
    let mut legacy: Value = serde_json::from_slice(&std::fs::read(&server_record_path)?)?;
    let native = legacy.as_object_mut().unwrap().remove("processIdentity");
    std::fs::write(&server_record_path, serde_json::to_vec(&legacy)?)?;
    assert_eq!(daemon.lifecycle("start")?["status"], "alreadyRunning");
    assert_eq!(daemon.pid("app-server.pid")?, backend_pid);
    let replacement_pid = daemon.pid("app-server-updater.pid")?;
    assert_ne!(replacement_pid, updater_pid);
    if let Some(native) = native {
        legacy["processIdentity"] = native;
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let record: Value = serde_json::from_slice(&std::fs::read(&server_record_path)?)?;
            if record == legacy {
                break;
            }
            ensure!(
                Instant::now() < deadline,
                "legacy record was not upgraded: {record}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    assert_eq!(daemon.lifecycle("restart")?["status"], "restarted");
    assert_ne!(daemon.pid("app-server.pid")?, backend_pid);
    assert_eq!(daemon.pid("app-server-updater.pid")?, replacement_pid);
    daemon.lifecycle("stop")?;
    assert!(
        !daemon
            .home
            .path()
            .join("app-server-daemon/app-server.pid")
            .exists()
    );
    assert_eq!(daemon.lifecycle("start")?["status"], "started");
    assert!(
        !daemon
            .home
            .path()
            .join("packages/app-server-daemon")
            .exists()
    );
    Ok(())
}

#[test]
fn managed_start_succeeds_when_updater_record_is_invalid() -> Result<()> {
    let daemon = TestDaemon::new()?;
    let state_dir = daemon.home.path().join("app-server-daemon");
    std::fs::create_dir_all(&state_dir)?;
    std::fs::write(state_dir.join("app-server-updater.pid"), "not a PID record")?;

    assert_eq!(daemon.lifecycle("start")?["status"], "started");
    let server_pid = daemon.pid("app-server.pid")?;
    assert_eq!(daemon.lifecycle("start")?["status"], "alreadyRunning");
    assert_eq!(daemon.pid("app-server.pid")?, server_pid);
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn wall_clock_shift_keeps_server_and_updater_managed() -> Result<()> {
    let daemon = TestDaemon::new()?;
    assert_eq!(daemon.lifecycle("start")?["status"], "started");
    let server_pid = daemon.pid("app-server.pid")?;
    let updater_pid = daemon.pid("app-server-updater.pid")?;
    for name in ["app-server.pid", "app-server-updater.pid"] {
        let path = daemon.home.path().join("app-server-daemon").join(name);
        let mut record: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
        record["processStartTime"] = "historical wall-clock start time".into();
        let replacement = path.with_extension("replacement");
        std::fs::write(&replacement, serde_json::to_vec(&record)?)?;
        std::fs::rename(replacement, path)?;
    }

    let version = daemon.lifecycle("version")?;
    assert_eq!(version["status"], "running");
    assert_eq!(version["backend"], "pid");
    assert_eq!(daemon.lifecycle("start")?["status"], "alreadyRunning");
    assert_eq!(daemon.pid("app-server.pid")?, server_pid);
    assert_eq!(daemon.pid("app-server-updater.pid")?, updater_pid);
    assert_eq!(daemon.lifecycle("restart")?["status"], "restarted");
    wait_for_exit(server_pid)?;
    assert_ne!(daemon.pid("app-server.pid")?, server_pid);
    assert_eq!(daemon.pid("app-server-updater.pid")?, updater_pid);
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn managed_daemon_and_updater_start_with_busybox_ps() -> Result<()> {
    let daemon = TestDaemon::new()?;
    // Simulate BusyBox rejecting the ps arguments, only for these CLI processes.
    std::os::unix::fs::symlink("/bin/false", daemon.home.path().join("ps"))?;
    let path = std::env::join_paths(std::iter::once(daemon.home.path().to_owned()).chain(
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
    ))?;
    for (action, expected) in [
        ("start", "started"),
        ("version", "running"),
        ("stop", "stopped"),
    ] {
        let output = daemon
            .command()
            .env("PATH", &path)
            .args(["app-server", "daemon", action])
            .output()?;
        ensure!(
            output.status.success(),
            "daemon {action} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let response: Value = serde_json::from_slice(&output.stdout)?;
        assert_eq!(response["status"], expected);
        if action == "start" {
            for name in ["app-server.pid", "app-server-updater.pid"] {
                let record =
                    std::fs::read(daemon.home.path().join("app-server-daemon").join(name))?;
                let record: Value = serde_json::from_slice(&record)?;
                assert_eq!(record["processStartTime"], "");
                assert!(record["processIdentity"].is_object());
            }
        }
    }
    Ok(())
}

#[test]
fn managed_start_keeps_updater_on_marker_mismatch_but_stops_it_for_pin() -> Result<()> {
    let daemon = TestDaemon::new()?;
    assert_eq!(daemon.lifecycle("start")?["status"], "started");
    let updater_pid = daemon.pid("app-server-updater.pid")?;
    let marker = daemon
        .home
        .path()
        .join("packages/standalone/auto-update-version");
    std::fs::write(&marker, "0.1.0-other-target")?;
    assert_eq!(daemon.lifecycle("start")?["status"], "alreadyRunning");
    assert_eq!(daemon.pid("app-server-updater.pid")?, updater_pid);
    std::thread::sleep(Duration::from_millis(250));
    let updater_state = Command::new("/bin/ps")
        .args(["-p", &updater_pid.to_string(), "-o", "stat="])
        .output()?;
    ensure!(
        updater_state.status.success()
            && !String::from_utf8_lossy(&updater_state.stdout)
                .trim()
                .starts_with('Z'),
        "updater exited during the latest marker transition"
    );

    std::fs::remove_file(marker)?;

    assert_eq!(daemon.lifecycle("start")?["status"], "alreadyRunning");
    wait_for_exit(updater_pid)?;
    assert!(
        !daemon
            .home
            .path()
            .join("app-server-daemon/app-server-updater.pid")
            .exists()
    );
    Ok(())
}

#[test]
fn restart_applies_saved_updater_preference() -> Result<()> {
    let daemon = TestDaemon::new()?;
    assert_eq!(daemon.lifecycle("start")?["status"], "started");
    let updater_pid = daemon.pid("app-server-updater.pid")?;
    let settings = daemon.home.path().join("app-server-daemon/settings.json");
    std::fs::write(
        &settings,
        serde_json::to_vec(&serde_json::json!({
            "updater": {"autoUpdateEnabled": false, "updateIntervalMinutes": 2},
        }))?,
    )?;
    assert_eq!(daemon.lifecycle("restart")?["status"], "restarted");
    wait_for_exit(updater_pid)?;
    assert!(daemon.pid("app-server-updater.pid").is_err());
    assert_eq!(daemon.lifecycle("bootstrap")?["autoUpdateEnabled"], false);
    assert!(daemon.pid("app-server-updater.pid").is_err());

    std::fs::write(
        &settings,
        serde_json::to_vec(&serde_json::json!({
            "updater": {"autoUpdateEnabled": true, "updateIntervalMinutes": 2},
        }))?,
    )?;
    assert_eq!(daemon.lifecycle("restart")?["status"], "restarted");
    assert_ne!(daemon.pid("app-server-updater.pid")?, updater_pid);

    std::fs::write(&settings, "{malformed")?;
    assert_eq!(daemon.lifecycle("stop")?["status"], "stopped");
    Ok(())
}

#[test]
fn unmanaged_app_server_does_not_launch_updater() -> Result<()> {
    let mut daemon = TestDaemon::new()?;
    daemon.unmanaged = Some(
        daemon
            .command()
            .args(["app-server", "--listen", "unix://"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?,
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    while !daemon
        .command()
        .args(["app-server", "daemon", "version"])
        .output()?
        .status
        .success()
    {
        ensure!(Instant::now() < deadline, "app server did not become ready");
        std::thread::sleep(Duration::from_millis(50));
    }

    let output = daemon.lifecycle("start")?;
    assert_eq!(output["status"], "alreadyRunning");
    assert_eq!(output["backend"], Value::Null);
    assert_eq!(daemon.lifecycle("update")?["status"], "unsupported");
    assert!(
        !daemon
            .home
            .path()
            .join("app-server-daemon/app-server-updater.pid")
            .exists()
    );
    Ok(())
}

#[test]
fn manual_update_rejects_an_unowned_installation() -> Result<()> {
    let daemon = TestDaemon::new()?;
    std::fs::remove_file(
        daemon
            .home
            .path()
            .join("packages/standalone/current/bin/codex"),
    )?;

    assert_eq!(daemon.lifecycle("update")?["status"], "unsupported");
    assert!(daemon.pid("app-server.pid").is_err());
    assert!(daemon.pid("app-server-updater.pid").is_err());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn task_worktrees_survive_cli_disconnect_on_shared_daemon() -> Result<()> {
    use codex_app_server_client::RemoteAppServerClient;
    use codex_app_server_client::RemoteAppServerConnectArgs;
    use codex_app_server_client::RemoteAppServerEndpoint;
    use codex_app_server_protocol::ClientRequest;
    use codex_app_server_protocol::RequestId;
    use codex_app_server_protocol::ThreadStartParams;
    use codex_app_server_protocol::ThreadStartResponse;
    use serde_json::json;

    let daemon = TestDaemon::new()?;
    let responses =
        app_test_support::create_mock_responses_server_repeating_assistant("Ready").await;
    app_test_support::MockResponsesConfig::new(&responses.uri()).write(daemon.home.path())?;
    let repo = daemon.home.path().canonicalize()?.join("project");
    std::fs::create_dir(&repo)?;
    let git = |args: &[&str]| -> Result<()> {
        let output = Command::new("git")
            .current_dir(&repo)
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "commit.gpgSign=false",
            ])
            .args(args)
            .output()?;
        ensure!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    };
    git(&["init", "--initial-branch=main"])?;
    std::fs::write(repo.join("tracked.txt"), "committed")?;
    git(&["add", "tracked.txt"])?;
    git(&["commit", "-m", "base"])?;
    std::fs::write(repo.join("tracked.txt"), "source edit")?;
    daemon.lifecycle("start")?;

    let socket_path = codex_app_server_client::app_server_control_socket_path(daemon.home.path())?;
    let client = RemoteAppServerClient::connect(RemoteAppServerConnectArgs {
        endpoint: RemoteAppServerEndpoint::UnixSocket { socket_path },
        client_name: "task-worktree-test".to_owned(),
        client_version: "0.0.0".to_owned(),
        required_human_approval: false,
        experimental_api: true,
        mcp_server_openai_form_elicitation: false,
        opt_out_notification_methods: Vec::new(),
        channel_capacity: 64,
    })
    .await?;
    let source: ThreadStartResponse = client
        .request_typed(ClientRequest::ThreadStart {
            request_id: RequestId::Integer(1),
            params: ThreadStartParams {
                cwd: Some(repo.to_string_lossy().into_owned()),
                environments: Some(serde_json::from_value(
                    json!([{"environmentId": "local", "cwd": repo}]),
                )?),
                ..Default::default()
            },
        })
        .await?;
    let task = |owner: &str, args: &[&str]| -> Result<Value> {
        let output = daemon
            .command()
            .env("CODEX_THREAD_ID", owner)
            .current_dir(&repo)
            .arg("task")
            .args(args)
            .output()?;
        ensure!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(serde_json::from_slice(&output.stdout)?)
    };

    let source_id = &source.thread.id;
    let attached = task(source_id, &["worktree-create", "--ref", "main"])?;
    assert_eq!(attached["type"], "created", "{attached:#}");
    let root = attached["worktree"]["workspaceRoot"]
        .as_str()
        .context("worktree path")?;
    assert_eq!(
        std::fs::read_to_string(std::path::Path::new(root).join("tracked.txt"))?,
        "committed"
    );
    let listed = task(source_id, &["worktree-list"])?;
    assert_eq!(listed["data"][0]["workspaceRoot"], root);
    let child = task(
        source_id,
        &[
            "create",
            "--worktree",
            "--ref",
            "main",
            "--prompt",
            "Say Ready",
        ],
    )?;
    let child_id = child["threadId"].as_str().context("child thread ID")?;
    let child_root = child["worktree"]["worktree"]["workspaceRoot"]
        .as_str()
        .context("child worktree path")?;
    assert_ne!(child_id, source_id);
    assert_ne!(child_root, root);
    assert_eq!(child["worktree"]["type"], "created", "{child:#}");
    assert_eq!(
        task(child_id, &["worktree-list"])?["data"][0]["workspaceRoot"],
        child_root
    );
    let summary = task(child_id, &["read", child_id, "--summary"])?;
    let cwd = summary["thread"]["cwd"].as_str().context("child cwd")?;
    assert_eq!(std::path::Path::new(cwd), std::path::Path::new(child_root));
    let delegated = task(
        source_id,
        &["send", child_id, "--prompt", "Signal Ready again"],
    )?;
    assert_eq!(delegated["threadId"], child_id);
    assert!(delegated["turn"]["id"].is_string());
    let forked = task(source_id, &["fork", child_id])?;
    assert_eq!(forked["sourceThreadId"], child_id);
    assert_ne!(forked["threadId"], child_id);
    assert_eq!(forked["environment"]["type"], "same-directory");
    let self_archive = daemon
        .command()
        .env("CODEX_THREAD_ID", source_id)
        .arg("task")
        .arg("archive")
        .arg(source_id.to_uppercase())
        .output()?;
    assert!(!self_archive.status.success());
    assert!(
        String::from_utf8_lossy(&self_archive.stderr).contains("cannot archive the calling task")
    );
    assert_eq!(
        std::fs::read_to_string(repo.join("tracked.txt"))?,
        "source edit"
    );
    client.shutdown().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn task_read_and_send_to_an_empty_thread_by_id() -> Result<()> {
    use codex_app_server_client::RemoteAppServerClient;
    use codex_app_server_client::RemoteAppServerConnectArgs;
    use codex_app_server_client::RemoteAppServerEndpoint;
    use codex_app_server_protocol::ClientRequest;
    use codex_app_server_protocol::RequestId;
    use codex_app_server_protocol::ThreadHistoryMode;
    use codex_app_server_protocol::ThreadSource;
    use codex_app_server_protocol::ThreadStartParams;
    use codex_app_server_protocol::ThreadStartResponse;
    use serde_json::json;

    let daemon = TestDaemon::new()?;
    let model = app_test_support::create_mock_responses_server_repeating_assistant("Ready").await;
    app_test_support::MockResponsesConfig::new(&model.uri()).write(daemon.home.path())?;
    let source_cwd = daemon.home.path().canonicalize()?;
    let target_cwd = source_cwd.join("delegation-target");
    std::fs::create_dir(&target_cwd)?;
    daemon.lifecycle("start")?;

    let socket_path = codex_app_server_client::app_server_control_socket_path(daemon.home.path())?;
    let client = RemoteAppServerClient::connect(RemoteAppServerConnectArgs {
        endpoint: RemoteAppServerEndpoint::UnixSocket { socket_path },
        client_name: "codex-tui".to_owned(),
        client_version: "0.0.0".to_owned(),
        required_human_approval: false,
        experimental_api: true,
        mcp_server_openai_form_elicitation: false,
        opt_out_notification_methods: Vec::new(),
        channel_capacity: 64,
    })
    .await?;
    let start = |request_id, cwd: &std::path::Path| {
        client.request_typed::<ThreadStartResponse>(ClientRequest::ThreadStart {
            request_id: RequestId::Integer(request_id),
            params: ThreadStartParams {
                cwd: Some(cwd.to_string_lossy().into_owned()),
                environments: Some(
                    serde_json::from_value(json!([{"environmentId": "local", "cwd": cwd}]))
                        .expect("local environment"),
                ),
                history_mode: Some(ThreadHistoryMode::Paginated),
                thread_source: Some(ThreadSource::User),
                ..Default::default()
            },
        })
    };
    let source = start(1, &source_cwd).await?.thread;
    let target = start(2, &target_cwd).await?.thread;
    let rollout_path = target.path.context("target rollout path")?;
    assert!(!rollout_path.exists());

    let task = |args: &[&str]| -> Result<Value> {
        let output = daemon
            .command()
            .env("CODEX_THREAD_ID", &source.id)
            .current_dir(&source_cwd)
            .arg("task")
            .args(args)
            .output()?;
        ensure!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(serde_json::from_slice(&output.stdout)?)
    };

    let target_id = target.id.as_str();
    let empty = task(&["read", target_id])?;
    assert_eq!(empty["thread"]["id"], target_id);
    assert_eq!(empty["thread"]["cwd"], json!(target_cwd));
    assert_eq!(empty["turnsPage"]["data"], json!([]));
    assert_eq!(empty["turnsPage"]["nextCursor"], Value::Null);
    assert!(!rollout_path.exists());

    let prompt = "Signal Ready from the new workspace";
    let sent = task(&["send", target_id, "--prompt", prompt])?;
    assert_eq!(sent["threadId"], target_id);
    let turn_id = sent["turn"]["id"].as_str().context("delegated turn ID")?;
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let read = task(&["read", target_id])?;
        let turn = &read["turnsPage"]["data"][0];
        if turn["id"] == turn_id && turn["status"] != "inProgress" {
            assert_eq!(turn["status"], "completed", "{turn:#}");
            let items = turn["items"].as_array().context("completed turn items")?;
            assert!(
                items.iter().any(|item| {
                    item["type"] == "functionCallOutput"
                        && item["name"] == "send_message_to_thread"
                        && item["kind"] == "delegation"
                }),
                "{turn:#}"
            );
            assert!(
                items
                    .iter()
                    .any(|item| item["type"] == "agentMessage" && item["text"] == "Ready"),
                "{turn:#}"
            );
            break;
        }
        ensure!(Instant::now() < deadline, "{read:#}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let expected_output = format!(
        "<codex_delegation>\n  <source_thread_id>{}</source_thread_id>\n  <input>{prompt}</input>\n</codex_delegation>",
        source.id
    );
    let requests = core_test_support::responses::received_responses_requests(&model).await;
    assert!(requests.iter().any(|request| {
        request
            .inputs_of_type("function_call_output")
            .iter()
            .any(|item| {
                item["name"] == "send_message_to_thread" && item["output"] == expected_output
            })
    }));
    client.shutdown().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scheduled_turns_run_on_the_daemon_and_resume_the_same_thread() -> Result<()> {
    let daemon = TestDaemon::new()?;
    let responses = app_test_support::create_mock_responses_server_repeating_assistant(
        r#"{"summary":"Ready","stop":true}"#,
    )
    .await;
    let project = daemon.home.path().canonicalize()?.join("scheduled-project");
    std::fs::create_dir(&project)?;
    for args in [
        &["init", "--initial-branch=main"][..],
        &["commit", "--allow-empty", "-m", "scheduled project"][..],
    ] {
        let status = Command::new("git")
            .current_dir(&project)
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "commit.gpgSign=false",
            ])
            .args(args)
            .status()?;
        ensure!(
            status.success(),
            "could not prepare scheduled worktree test repository"
        );
    }
    app_test_support::MockResponsesConfig::new(&responses.uri())
        .with_extra_config(&format!(
            "[projects.{}]\ntrust_level = \"trusted\"",
            serde_json::to_string(&project)?
        ))
        .write(daemon.home.path())?;
    daemon.lifecycle("start")?;

    let schedule = |args: &[&str]| -> Result<Value> {
        let output = daemon
            .command()
            .current_dir(daemon.home.path())
            .arg("schedule")
            .args(args)
            .output()?;
        ensure!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        if args.first() == Some(&"list") && !args.contains(&"--json") {
            assert!(output.stdout.starts_with(b"schedules:"), "{output:?}");
            Ok(serde_yaml::from_slice(&output.stdout)?)
        } else {
            Ok(serde_json::from_slice(&output.stdout)?)
        }
    };
    let wait = |schedule_id: String| async move {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(45);
        loop {
            let runs = schedule(&["runs", &schedule_id])?;
            let run = &runs["runs"][0];
            if matches!(
                run["status"].as_str(),
                Some("completed" | "interrupted" | "failed")
            ) {
                return Ok::<Value, anyhow::Error>(run.clone());
            }
            ensure!(tokio::time::Instant::now() < deadline, "{runs:#}");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };

    let at = (chrono::Utc::now() + chrono::Duration::seconds(8)).to_rfc3339();
    let first = schedule(&[
        "add",
        "--name",
        "First",
        "--prompt",
        "Say Ready",
        "--at",
        &at,
    ])?;
    let id = first["schedules"][0]["id"]
        .as_str()
        .context("schedule id")?;
    daemon.lifecycle("restart")?;
    let run = wait(id.to_string()).await?;
    assert_eq!(run["status"], "completed", "{run:#}");
    let thread_id = run["threadId"].as_str().context("thread id")?;
    let turn_id = run["turnId"].as_str().context("turn id")?;

    let uppercase_thread_id = thread_id.to_uppercase();
    let heartbeat = schedule(&[
        "add",
        "--name",
        "Heartbeat",
        "--prompt",
        "Say Ready again",
        "--every-seconds",
        "60",
        "--thread",
        &uppercase_thread_id,
    ])?;
    let id = heartbeat["schedules"][0]["id"]
        .as_str()
        .context("heartbeat id")?;
    schedule(&["run", id])?;
    let run = wait(id.to_string()).await?;
    assert_eq!(run["status"], "completed", "{run:#}");
    assert_eq!(run["threadId"], thread_id);
    assert_ne!(run["turnId"], turn_id);
    let stop = schedule(&[
        "add",
        "--name",
        "Stop",
        "--prompt",
        "Check whether it is ready",
        "--every-seconds",
        "60",
        "--thread",
        thread_id,
        "--stop-when",
        "It is ready",
    ])?;
    let stop_id = stop["schedules"][0]["id"]
        .as_str()
        .context("stop plan id")?;
    schedule(&["run", stop_id])?;
    let run = wait(stop_id.to_string()).await?;
    assert_eq!(run["status"], "completed", "{run:#}");
    let plans = schedule(&["list"])?;
    assert_eq!(plans, schedule(&["list", "--json"])?);
    assert_eq!(plans["schedules"][0]["id"], id);
    assert_eq!(
        plans["schedules"].as_array().context("active plans")?.len(),
        1
    );
    let all_plans = schedule(&["list", "--all"])?;
    assert_eq!(
        all_plans["schedules"]
            .as_array()
            .context("schedules")?
            .iter()
            .find(|plan| plan["id"] == stop_id)
            .context("stop plan")?["status"],
        "completed"
    );
    let worktree = schedule(&[
        "add",
        "--name",
        "Isolated",
        "--prompt",
        "Say Ready",
        "--cwd",
        project.to_str().context("worktree source directory")?,
        "--every-seconds",
        "60",
        "--worktree",
    ])?;
    let worktree_id = worktree["schedules"][0]["id"]
        .as_str()
        .context("worktree plan id")?;
    schedule(&["run", worktree_id])?;
    let run = wait(worktree_id.to_string()).await?;
    assert_eq!(run["status"], "completed", "{run:#}");
    let checkout = std::path::Path::new(run["workspacePath"].as_str().context("checkout path")?);
    assert_ne!(checkout, project);
    assert!(checkout.is_dir(), "{checkout:?}");
    let archive = daemon
        .command()
        .args(["task", "archive", thread_id])
        .output()?;
    ensure!(
        archive.status.success(),
        "{}",
        String::from_utf8_lossy(&archive.stderr)
    );
    schedule(&["run", id])?;
    let run = wait(id.to_string()).await?;
    assert_eq!(run["status"], "failed", "{run:#}");
    let schedules = schedule(&["list", "--all", "--json"])?;
    assert_eq!(
        schedules["schedules"]
            .as_array()
            .context("schedules")?
            .iter()
            .find(|plan| plan["id"] == id)
            .context("heartbeat plan")?["status"],
        "paused"
    );
    Ok(())
}

/// Two different providers share history, but only the owning runtime can
/// accept the first turn. Keep the original CI filter for both fixtures.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn task_read_and_send_to_an_empty_thread_by_id_across_profiles() -> Result<()> {
    use codex_app_server_client::RemoteAppServerClient;
    use codex_app_server_client::RemoteAppServerConnectArgs;
    use codex_app_server_client::RemoteAppServerEndpoint;
    use codex_app_server_protocol::ClientRequest;
    use codex_app_server_protocol::RequestId;
    use codex_app_server_protocol::ThreadStartParams;
    use codex_app_server_protocol::ThreadStartResponse;
    use serde_json::json;
    use std::os::unix::fs::DirBuilderExt;

    let daemon = TestDaemon::new()?;
    let home = daemon.home.path().canonicalize()?;
    let default =
        app_test_support::create_mock_responses_server_repeating_assistant("Default").await;
    let other = app_test_support::create_mock_responses_server_repeating_assistant("Profile").await;
    app_test_support::MockResponsesConfig::new(&other.uri())
        .with_model_provider("opencode-go")
        .write(&home)?;
    std::fs::rename(
        home.join("config.toml"),
        home.join("opencode-go.config.toml"),
    )?;
    app_test_support::MockResponsesConfig::new(&default.uri()).write(&home)?;
    daemon.lifecycle("start")?;
    let dir = home.join("profile-servers");
    std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
    let alias = dir.join("00000000-0000-4000-8000-000000000001.sock");
    let mut server = daemon
        .command()
        .current_dir(&home)
        .args([
            "app-server",
            "--profile",
            "opencode-go",
            "--exit-on-parent-close",
            "--listen",
        ])
        .arg(format!("unix://{}", alias.display()))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(30);
    while !alias.exists() {
        ensure!(
            server.try_wait()?.is_none() && Instant::now() < deadline,
            "profile startup failed"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let args = |socket_path| RemoteAppServerConnectArgs {
        endpoint: RemoteAppServerEndpoint::UnixSocket { socket_path },
        client_name: "codex-tui".into(),
        client_version: "0.0.0".into(),
        required_human_approval: true,
        experimental_api: true,
        mcp_server_openai_form_elicitation: false,
        opt_out_notification_methods: Vec::new(),
        channel_capacity: 64,
    };
    let a = RemoteAppServerClient::connect(args(
        codex_app_server_client::app_server_control_socket_path(&home)?,
    ))
    .await?;
    let b = RemoteAppServerClient::connect(args(
        codex_utils_absolute_path::AbsolutePathBuf::from_absolute_path(&alias)?,
    ))
    .await?;
    let start = || ClientRequest::ThreadStart {
        request_id: RequestId::Integer(1),
        params: ThreadStartParams {
            cwd: Some(home.to_string_lossy().into_owned()),
            environments: Some(
                serde_json::from_value(json!([{"environmentId":"local","cwd":home}])).unwrap(),
            ),
            history_mode: Some(codex_app_server_protocol::ThreadHistoryMode::Paginated),
            thread_source: Some(codex_app_server_protocol::ThreadSource::User),
            ..Default::default()
        },
    };
    let first = a.request_typed::<ThreadStartResponse>(start()).await?;
    let second = b.request_typed::<ThreadStartResponse>(start()).await?;
    assert_eq!(first.model_provider, "mock_provider");
    assert_eq!(second.model_provider, "opencode-go");
    let first = first.thread.id;
    let second = second.thread.id;
    let task = |source: &str, args: &[&str]| -> Result<Value> {
        let output = daemon
            .command()
            .env("CODEX_THREAD_ID", source)
            .current_dir(&home)
            .arg("task")
            .args(args)
            .output()?;
        ensure!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(serde_json::from_slice(&output.stdout)?)
    };
    let mut cursors = Vec::new();
    for (source, target, reply, model) in [
        (&first, &second, "Profile", &other),
        (&second, &first, "Default", &default),
    ] {
        let read = task(source, &["read", target])?;
        assert_eq!(read["thread"]["status"]["type"], "idle");
        let sent = task(source, &["send", target, "--prompt", "Report ready"])?;
        let turn = sent["turn"]["id"].as_str().context("accepted turn")?;
        let wait = task(source, &["wait", target, "--timeout-seconds", "20"])?;
        assert_eq!(wait["wake"]["turnId"], turn, "{wait}");
        let cursor = wait["polls"][0]["cursor"].as_str().context("poll cursor")?;
        cursors.push(format!("{target}={cursor}"));
        let read = task(source, &["read", target])?;
        assert_eq!(read["turnsPage"]["data"][0]["id"], turn);
        let items = read["turnsPage"]["data"][0]["items"]
            .as_array()
            .context("missing items")?;
        assert!(
            items
                .iter()
                .any(|item| item["type"] == "agentMessage" && item["text"] == reply)
        );
        let requests = core_test_support::responses::received_responses_requests(model).await;
        let marker = format!("<source_thread_id>{source}</source_thread_id>");
        assert_eq!(
            requests
                .iter()
                .filter(|r| r
                    .inputs_of_type("function_call_output")
                    .iter()
                    .any(|v| v["output"].as_str().is_some_and(|s| s.contains(&marker))))
                .count(),
            1
        );
    }
    let snapshot = task(
        "observer",
        &[
            "wait",
            &second,
            &first,
            "--after",
            &cursors[0],
            "--after",
            &cursors[1],
            "--timeout-seconds",
            "0",
        ],
    )?;
    let polls = snapshot["polls"].as_array().context("mixed polls")?;
    assert_eq!(polls.len(), 2, "{snapshot}");
    assert!(
        polls
            .iter()
            .all(|poll| poll["changed"] == false && poll["thread"]["status"]["type"] == "idle"),
        "{snapshot}"
    );
    let explicit = daemon
        .command()
        .arg("--remote")
        .arg(format!("unix://{}", alias.display()))
        .args(["task", "read", &first])
        .output()?;
    ensure!(
        explicit.status.success(),
        "explicit remote read failed: {}",
        String::from_utf8_lossy(&explicit.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&explicit.stdout)?["thread"]["status"]["type"],
        "notLoaded"
    );
    let physical = std::fs::read_link(&alias)?;
    b.shutdown().await?;
    drop(server.stdin.take());
    let deadline = Instant::now() + Duration::from_secs(15);
    while server.try_wait()?.is_none() {
        ensure!(Instant::now() < deadline, "profile server failed to stop");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!alias.is_symlink());
    assert_eq!(
        task(&second, &["read", &first])?["thread"]["status"]["type"],
        "idle"
    );
    // A wedged listener and a refused connection must not block a healthy read.
    use std::os::unix::fs::PermissionsExt;
    let listener = std::os::unix::net::UnixListener::bind(&physical)?;
    std::fs::set_permissions(&physical, std::fs::Permissions::from_mode(0o600))?;
    std::os::unix::fs::symlink(&physical, &alias)?;
    std::fs::set_permissions(&physical, std::fs::Permissions::from_mode(0o660))?;
    let unsafe_read = daemon.command().args(["task", "read", &first]).output()?;
    assert!(!unsafe_read.status.success());
    assert!(String::from_utf8_lossy(&unsafe_read.stderr).contains("unsafe profile server socket"));
    std::fs::set_permissions(&physical, std::fs::Permissions::from_mode(0o600))?;
    for live in [Some(listener), None] {
        assert_eq!(
            task(&second, &["read", &first])?["thread"]["status"]["type"],
            "idle"
        );
        drop(live);
    }
    assert_eq!(
        task(&second, &["read", &second])?["thread"]["status"]["type"],
        "notLoaded"
    );
    std::fs::remove_file(physical)?;
    std::fs::remove_file(alias)?;
    a.shutdown().await?;
    Ok(())
}
