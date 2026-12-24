use std::process::Command;

#[test]
fn fish_completion_command_installs_dynamic_entrypoint() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let output = Command::new(codex_utils_cargo_bin::cargo_bin("codex")?)
        .args(["completion", "fish"])
        .env("CODEX_HOME", home.path())
        .env_remove("COMPLETE")
        .output()?;
    assert!(output.status.success());
    let script = String::from_utf8(output.stdout)?;
    assert_eq!(script.lines().count(), 1);
    assert_eq!(script, "COMPLETE=fish command codex | source\n");
    Ok(())
}

#[test]
fn fish_completes_commands_and_options_without_initializing_storage() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    for (words, expected) in [
        (&["codex", "res"][..], "resume"),
        (&["codex", "resume", "--la"][..], "--last"),
        (&["codex", "fork", "--la"][..], "--last"),
    ] {
        let output = Command::new(codex_utils_cargo_bin::cargo_bin("codex")?)
            .env("CODEX_HOME", home.path())
            .env_remove("CODEX_SQLITE_HOME")
            .env("COMPLETE", "fish")
            .arg("--")
            .args(words)
            .output()?;
        assert!(output.status.success(), "{output:?}");
        let candidates = String::from_utf8(output.stdout)?;
        assert!(
            candidates
                .lines()
                .any(|line| line.split('\t').next() == Some(expected)),
            "{words:?}: {candidates}"
        );
    }
    assert_eq!(std::fs::read_dir(home.path())?.count(), 0);
    Ok(())
}
