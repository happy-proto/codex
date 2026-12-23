import hashlib
import json
import os
import pty
import shutil
import signal
import subprocess
import sys
import tarfile
import tempfile
import time
import tomllib
import unittest
from datetime import UTC, datetime, timedelta
from pathlib import Path
from unittest import mock

import release


class VersionTests(unittest.TestCase):
    def test_config_schema_references_resolve(self):
        root = Path(__file__).resolve().parents[2]
        schema = json.loads((root / "codex-rs/core/config.schema.json").read_text())
        pending = [schema]
        while pending:
            node = pending.pop()
            if isinstance(node, list):
                pending.extend(node)
            elif isinstance(node, dict):
                pending.extend(node.values())
                ref = node.get("$ref", "")
                if ref.startswith("#/definitions/"):
                    self.assertIn(ref.removeprefix("#/definitions/"), schema["definitions"])

    def test_repository_workspace_versions_match_lockfile(self):
        root = Path(__file__).resolve().parents[2] / "codex-rs"
        workspace = tomllib.loads((root / "Cargo.toml").read_text())["workspace"]
        packages = tomllib.loads((root / "Cargo.lock").read_text())["package"]
        locked = {
            (package["name"], package["version"])
            for package in packages
            if "source" not in package
        }
        for pattern in workspace["members"]:
            for member in root.glob(pattern):
                package = tomllib.loads((member / "Cargo.toml").read_text())["package"]
                version = package.get("version", "0.0.0")
                if isinstance(version, dict):
                    version = workspace["package"]["version"]
                with self.subTest(package=package["name"]):
                    self.assertIn((package["name"], version), locked)

    def test_plan_uses_the_recorded_alpha_without_an_upstream_mirror_branch(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            tag = "rust-v0.163.0-alpha.11"
            (root / "scripts/fork").mkdir(parents=True)
            (root / "scripts/fork/upstream-tag").write_text(tag + "\n")
            with mock.patch.object(release, "ROOT", root):
                release.run("git", "init", "-b", "main")
                release.run("git", "config", "user.name", "Test")
                release.run("git", "config", "user.email", "test@example.com")
                release.run("git", "add", ".")
                release.run("git", "commit", "-m", "Upstream baseline")
                baseline = release.output("git", "rev-parse", "HEAD")
                release.run("git", "tag", tag)
                release.run("git", "commit", "--allow-empty", "-m", "Personal changes")
                source = release.output("git", "rev-parse", "HEAD")
                with mock.patch.object(
                    release, "selected_version", return_value="0.163.0-alpha.11.fork.1"
                ):
                    metadata = release.plan()
                    self.assertEqual(metadata["upstream_commit"], baseline)
                    self.assertEqual(metadata["source_commit"], source)
                    # A recorded tag outside the source ancestry must still fail.
                    release.run("git", "checkout", "--orphan", "unrelated")
                    release.run("git", "commit", "-m", "Unrelated history")
                    with self.assertRaises(subprocess.CalledProcessError):
                        release.plan()

    def test_verified_plan_supports_shallow_checkout_and_checks_identity(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            upstream = root / "upstream"
            upstream.mkdir()
            tag = "rust-v0.163.0-alpha.11"
            (upstream / "scripts/fork").mkdir(parents=True)
            (upstream / "scripts/fork/upstream-tag").write_text(tag + "\n")
            version = "0.163.0-alpha.11.fork.1"
            with (
                mock.patch.object(release, "ROOT", upstream),
                mock.patch.dict(os.environ, {"CODEX_FORK_VERSION": version}),
            ):
                release.run("git", "init", "-b", "main")
                release.run("git", "config", "user.name", "Test")
                release.run("git", "config", "user.email", "test@example.com")
                release.run("git", "add", ".")
                release.run("git", "commit", "-m", "Upstream baseline")
                release.run("git", "tag", tag)
                release.run("git", "commit", "--allow-empty", "-m", "Personal changes")
                identity = release.plan()
                identity.pop("target")
                shallow = root / "shallow"
                release.run(
                    "git",
                    "clone",
                    "--depth=1",
                    "--no-tags",
                    upstream.as_uri(),
                    str(shallow),
                )
                with mock.patch.object(release, "ROOT", shallow):
                    self.assertEqual(
                        release.output("git", "rev-parse", "--is-shallow-repository"),
                        "true",
                    )
                    for target in release.TARGETS:
                        self.assertEqual(
                            release.plan(target, json.dumps(identity)),
                            {**identity, "target": target},
                        )
                    for field in (
                        "source_commit", "upstream_tag", "version", "upstream_commit"
                    ):
                        with self.subTest(field=field), self.assertRaises(ValueError):
                            release.plan(
                                release.TARGET, json.dumps({**identity, field: "wrong"})
                            )
                    with self.assertRaises(subprocess.CalledProcessError):
                        release.plan()

    def test_xz_package_preserves_binary_contents_and_executable_mode(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            package = root / "package"
            (package / "bin").mkdir(parents=True)
            binary = package / "bin/codex"
            binary.write_bytes(b"binary contents\x00\xff")
            binary.chmod(0o755)
            archive = release.archive_package(package, root)
            with tarfile.open(archive, "r:xz") as handle:
                member = handle.getmember("./bin/codex")
                self.assertEqual(handle.extractfile(member).read(), binary.read_bytes())
                self.assertEqual(member.mode & 0o777, 0o755)

    def test_timed_cargo_preserves_arguments_and_failure_status(self):
        with tempfile.TemporaryDirectory() as directory:
            cargo = Path(directory) / "cargo"
            cargo.write_text(
                "#!/usr/bin/env python3\n"
                "import json, sys\nprint(json.dumps(sys.argv[1:]))\nsys.exit(7)\n"
            )
            cargo.chmod(0o755)
            result = subprocess.run(
                [
                    str(release.ROOT / "scripts/fork/cargo-timed.sh"),
                    "build",
                    "--release",
                ],
                env={**os.environ, "PATH": f"{directory}:{os.environ['PATH']}"},
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(
                json.loads(result.stdout), ["build", "--release", "--timings"]
            )
            self.assertEqual(result.returncode, 7)

    def test_initialization_keeps_input_open_until_the_response(self):
        with tempfile.TemporaryDirectory() as directory:
            cli = Path(directory) / "fake-app-server"
            cli.write_text(
                """#!/usr/bin/env python3
import json, select, sys
request = json.loads(sys.stdin.readline())
if select.select([sys.stdin], [], [], 0.05)[0] and sys.stdin.read() == "":
    sys.exit(0)
print(json.dumps({"id": request["id"], "result": {"userAgent": "codex_cli_rs/1.2.3"}}), flush=True)
sys.stdin.read()
"""
            )
            cli.chmod(0o755)
            release.initialize_app_server(cli, os.environ.copy(), "1.2.3")

    def test_package_builder_receives_repository_root_without_compilation(self):
        with mock.patch.dict(os.environ):
            os.environ.pop("CODEX_REPO_ROOT", None)
            result = release.run(
                sys.executable,
                "scripts/build_codex_package.py",
                "--help",
                capture_output=True,
                text=True,
            )
        self.assertIn("--package-version", result.stdout)

    def test_initialization_validates_the_packaged_server_version(self):
        with tempfile.TemporaryDirectory() as directory:
            cli = Path(directory) / "fake-app-server"
            cli.write_text(
                "#!/usr/bin/env python3\n"
                "import json, sys\n"
                "request = json.loads(sys.stdin.readline())\n"
                'result = {"userAgent": "codex_cli_rs/1.2.3-alpha.4.fork.2 (test)"}\n'
                'print(json.dumps({"id": request["id"], "result": result}), flush=True)\n'
                "sys.stdin.read()\n"
            )
            cli.chmod(0o755)
            release.initialize_app_server(
                cli, os.environ.copy(), "1.2.3-alpha.4.fork.2"
            )
            with self.assertRaisesRegex(ValueError, "app-server version mismatch"):
                release.initialize_app_server(
                    cli, os.environ.copy(), "1.2.3-alpha.4.fork.3"
                )

    def test_alpha_version_has_numbered_fork_marker(self):
        self.assertEqual(
            release.fork_version("rust-v0.162.0-alpha.14"), "0.162.0-alpha.14.fork.1"
        )

    def test_stable_and_untrusted_tags_are_rejected(self):
        for tag in [
            "rust-v0.162.0",
            "rust-v0.162.0-beta.1",
            "../alpha.1",
            "rust-v0.162.0-alpha.1.fork",
        ]:
            with self.subTest(tag=tag), self.assertRaises(ValueError):
                release.fork_version(tag)

    def test_revision_is_numeric_and_resets_for_each_alpha(self):
        existing = [
            {"tag_name": tag}
            for tag in [
                "fork-v0.162.0-alpha.14.fork.1",
                "fork-v0.162.0-alpha.14.fork.2",
                "fork-v0.162.0-alpha.14.fork.10",
                "fork-v0.162.0-alpha.14.2.fork.30",
                "fork-v0.162.0-alpha.15.fork.50",
                "fork-v0.162.0-alpha.14.fork.invalid",
            ]
        ]
        self.assertEqual(
            release.next_version("rust-v0.162.0-alpha.14", existing),
            "0.162.0-alpha.14.fork.11",
        )
        self.assertEqual(
            release.next_version("rust-v0.162.0-alpha.16", existing),
            "0.162.0-alpha.16.fork.1",
        )

    def test_pinned_version_must_match_alpha_and_positive_revision(self):
        for version in [
            "0.163.0-alpha.5.fork.0",
            "0.163.0-alpha.5.fork.01",
            "0.163.0-alpha.4.fork.1",
        ]:
            with (
                mock.patch.dict(os.environ, CODEX_FORK_VERSION=version),
                self.assertRaises(ValueError),
            ):
                release.selected_version()


class RetentionTests(unittest.TestCase):
    @staticmethod
    def item(number, published_at, draft=False):
        return {
            "tag_name": f"fork-v0.164.0-alpha.3.fork.{number}",
            "draft": draft,
            "published_at": None if draft else published_at,
            "created_at": published_at,
        }

    def test_only_ten_latest_published_versions_survive_even_when_all_are_recent(self):
        now = datetime(2026, 10, 10, tzinfo=UTC)
        existing = [
            self.item(i, (now - timedelta(hours=i)).isoformat())
            for i in range(12, 0, -1)
        ]
        existing[0]["tag_name"] = "fork-v0.164.0-alpha.2.fork.99"
        keep, expired = release.expired_releases(existing)
        self.assertEqual(expired, existing[:2])
        self.assertEqual(keep, {item["tag_name"] for item in existing[2:]})

    def test_fewer_than_ten_old_versions_are_kept_and_other_tags_are_untouched(self):
        existing = [self.item(i, "2020-01-01T00:00:00Z") for i in range(1, 5)]
        existing.append({"tag_name": "rust-v0.164.0-alpha.3"})
        keep, expired = release.expired_releases(existing)
        self.assertEqual(keep, {item["tag_name"] for item in existing[:4]})
        self.assertEqual(expired, [])

    def test_recent_draft_is_removed_without_displacing_ten_old_published_versions(
        self,
    ):
        now = datetime(2026, 10, 10, tzinfo=UTC)
        existing = [self.item(i, "2020-01-01T00:00:00Z") for i in range(1, 11)]
        existing.append(self.item(11, now.isoformat(), draft=True))
        keep, expired = release.expired_releases(existing)
        self.assertEqual(expired, [existing[-1]])
        self.assertEqual(keep, {item["tag_name"] for item in existing[:10]})

    def test_orphaned_fork_tags_are_removed_without_age_lookups(self):
        published = self.item(3, "2020-01-01T00:00:00Z")
        tags = [
            "fork-v0.164.0-alpha.3.fork.1",
            "fork-v0.164.0-alpha.3.fork.2",
            published["tag_name"],
            "fork-v-unrelated",
        ]
        refs = [{"ref": f"refs/tags/{tag}"} for tag in tags]
        with (
            mock.patch.object(release, "releases", return_value=[published]),
            mock.patch.object(release, "api", return_value=[refs]),
            mock.patch.object(release, "run") as write,
        ):
            release.prune(apply=True)
        self.assertEqual(
            write.call_args_list,
            [
                mock.call(
                    "gh",
                    "api",
                    f"repos/{release.REPO}/git/refs/tags/{tag}",
                    "--method",
                    "DELETE",
                )
                for tag in tags[:2]
            ],
        )

    def test_draft_without_a_tag_can_be_cleaned_up(self):
        existing = [self.item(1, "2026-10-10T00:00:00Z", draft=True)]
        with (
            mock.patch.object(release, "releases", return_value=existing),
            mock.patch.object(release, "api", return_value=[[]]),
            mock.patch.object(release, "run") as write,
        ):
            release.prune(apply=True)
        write.assert_called_once_with(
            "gh",
            "release",
            "delete",
            existing[0]["tag_name"],
            "--repo",
            release.REPO,
            "--yes",
        )


class PublicationTests(unittest.TestCase):
    def test_new_draft_without_tag_can_publish_verified_package(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            dist = root / "fork-dist"
            dist.mkdir()
            archive = b"verified package bytes"
            metadata = {
                "tag": "fork-v0.162.0-alpha.14.fork.1",
                "version": "0.162.0-alpha.14.fork.1",
                "source_commit": "a" * 40,
                "upstream_tag": "rust-v0.162.0-alpha.14",
                "upstream_commit": "b" * 40,
                "asset": "package.tar.xz",
                "sha256": hashlib.sha256(archive).hexdigest(),
            }
            (dist / "fork-release.json").write_text(json.dumps(metadata))
            (dist / metadata["asset"]).write_bytes(archive)
            tags = {}
            calls = []

            def api(path, *args):
                if path == f"repos/{release.REPO}":
                    return {"default_branch": "main"}
                if path.endswith("heads/main"):
                    return {"object": {"sha": metadata["source_commit"]}}
                if "POST" in args and path.endswith("git/refs"):
                    tags[metadata["tag"]] = metadata["source_commit"]
                    return {}
                if "PATCH" in args:
                    if metadata["tag"] not in tags:
                        raise ValueError("GitHub cannot update a missing draft tag")
                    tags[metadata["tag"]] = metadata["source_commit"]
                    return {}
                raise AssertionError((path, args))

            def run(*args, **kwargs):
                calls.append(args)
                if args[:3] == ("gh", "release", "edit"):
                    notes = Path(args[args.index("--notes-file") + 1]).read_text()
                    self.assertIn("ad-hoc", notes)
                    self.assertNotIn("固定自签名", notes)
                if args[:3] == ("gh", "release", "download"):
                    destination = Path(args[args.index("--dir") + 1])
                    (destination / metadata["asset"]).write_bytes(archive)

            def query(args, **kwargs):
                if args[:3] == ["gh", "release", "view"]:
                    return subprocess.CompletedProcess(
                        args,
                        0,
                        stdout=json.dumps(
                            {
                                "isDraft": True,
                                "targetCommitish": metadata["source_commit"],
                            }
                        ),
                    )
                return subprocess.CompletedProcess(
                    args, 1, stderr="gh: Not Found (HTTP 404)"
                )

            with (
                mock.patch.object(release, "ROOT", root),
                mock.patch.object(release, "api", side_effect=api),
                mock.patch.object(release, "run", side_effect=run),
                mock.patch.object(release.subprocess, "run", side_effect=query),
            ):
                release.publish()
            self.assertEqual(tags[metadata["tag"]], metadata["source_commit"])
            self.assertEqual(calls[-1][:3], ("gh", "release", "edit"))
            self.assertIn("--draft=false", calls[-1])

    def test_published_version_cannot_be_overwritten(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "fork-dist").mkdir()
            metadata = {
                "tag": "fork-v0.163.0-alpha.5.fork.1",
                "source_commit": "a" * 40,
            }
            (root / "fork-dist/fork-release.json").write_text(json.dumps(metadata))
            with (
                mock.patch.object(release, "ROOT", root),
                mock.patch.object(
                    release,
                    "api",
                    side_effect=[
                        {"default_branch": "main"},
                        {"object": {"sha": "a" * 40}},
                    ],
                ),
                mock.patch.object(release, "run") as write,
                mock.patch.object(
                    release.subprocess,
                    "run",
                    return_value=subprocess.CompletedProcess(
                        [],
                        0,
                        stdout=json.dumps(
                            {"isDraft": False, "targetCommitish": "a" * 40}
                        ),
                    ),
                ),
                self.assertRaises(ValueError),
            ):
                release.publish()
            write.assert_not_called()

    def test_both_platform_packages_are_verified_and_recorded(self):
        with tempfile.TemporaryDirectory() as directory:
            dist = Path(directory)
            for target in release.TARGETS:
                package = dist / target
                package.mkdir()
                contents = target.encode()
                asset = f"codex-package-{target}.tar.xz"
                metadata = {
                    "target": target,
                    "version": "0.163.0-alpha.5.fork.1",
                    "tag": "fork-v0.163.0-alpha.5.fork.1",
                    "source_commit": "a" * 40,
                    "upstream_tag": "rust-v0.163.0-alpha.5",
                    "upstream_commit": "b" * 40,
                    "asset": asset,
                    "sha256": hashlib.sha256(contents).hexdigest(),
                }
                (package / asset).write_bytes(contents)
                (package / "fork-release.json").write_text(json.dumps(metadata))
                (package / "install.sh").write_text("installer")
            result = release.collect_packages(dist)
            self.assertEqual(set(result["packages"]), set(release.TARGETS))
            for target in release.TARGETS:
                self.assertEqual(
                    (dist / result["packages"][target]["asset"]).read_bytes(),
                    target.encode(),
                )
            (dist / release.TARGETS[1] / "fork-release.json").unlink()
            with self.assertRaisesRegex(ValueError, "Both platform packages"):
                release.collect_packages(dist)

    def test_platform_packages_must_share_the_same_identity(self):
        with tempfile.TemporaryDirectory() as directory:
            dist = Path(directory)
            for index, target in enumerate(release.TARGETS):
                directory = dist / target
                directory.mkdir()
                (directory / "fork-release.json").write_text(
                    json.dumps(
                        {
                            "target": target,
                            "version": f"0.163.0-alpha.5.fork.{index + 1}",
                            "tag": "test",
                            "source_commit": "a" * 40,
                            "upstream_tag": "test",
                            "upstream_commit": "b" * 40,
                        }
                    )
                )
            with self.assertRaisesRegex(ValueError, "different build identities"):
                release.collect_packages(dist)

    def test_superseded_build_does_not_modify_releases(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "fork-dist").mkdir()
            (root / "fork-dist/fork-release.json").write_text(
                json.dumps({"source_commit": "a" * 40})
            )
            with (
                mock.patch.object(release, "ROOT", root),
                mock.patch.object(
                    release,
                    "api",
                    side_effect=[
                        {"default_branch": "main"},
                        {"object": {"sha": "b" * 40}},
                    ],
                ),
                mock.patch.object(release, "run") as write,
                mock.patch.object(release.subprocess, "run") as query,
            ):
                release.publish()
            write.assert_not_called()
            query.assert_not_called()


class MacosSigningTests(unittest.TestCase):
    def test_adhoc_signing_needs_no_credentials_and_signs_all_binaries(self):
        with (
            mock.patch.dict(os.environ, {}, clear=True),
            mock.patch.object(release, "run") as command,
        ):
            release.sign_macos(Path("package"))
        self.assertEqual(command.call_count, 4)
        self.assertEqual(
            {Path(call.args[-1]).name for call in command.call_args_list},
            {"codex", "codex-code-mode-host", "codex-exec-server", "rg"},
        )
        for call in command.call_args_list:
            self.assertEqual(
                call.args[:4],
                ("rcodesign", "sign", "--code-signature-flags", "runtime"),
            )
            self.assertNotIn("--pem-file", call.args)
            self.assertNotIn("--binary-identifier", call.args)


class PackageBuildTests(unittest.TestCase):
    def test_macos_signing_follows_current_upstream_package_layout(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            dist = root / "fork-dist"
            dist.mkdir()
            archive = dist / "package.tar.xz"
            archive.write_bytes(b"package")
            metadata = {
                "source_commit": "a" * 40,
                "version": "0.166.0-alpha.4.fork.1",
            }
            with (
                mock.patch.object(release, "ROOT", root),
                mock.patch.object(release, "plan", return_value=metadata),
                mock.patch.object(release.sys, "platform", "linux"),
                mock.patch.object(release, "smoke") as native_smoke,
                mock.patch.object(release, "archive_package", return_value=archive),
                mock.patch.object(release, "run") as command,
                mock.patch.dict(os.environ),
            ):
                entitlements = (
                    root
                    / ".github/scripts/macos-signing/codex-code-mode-host.entitlements.plist"
                )
                entitlements.parent.mkdir(parents=True)
                entitlements.write_text("entitlements")
                release.build(release.TARGET)
            binary = str(dist / "package/bin/codex-code-mode-host")
            command.assert_any_call(
                "rcodesign",
                "sign",
                "--code-signature-flags",
                "runtime",
                "--entitlements-xml-path",
                str(entitlements),
                binary,
            )
            native_smoke.assert_not_called()
            builder = command.call_args_list[0].args
            self.assertIn(str(root / "scripts/fork/cargo-cross.sh"), builder)
            self.assertIn("llvm-strip", builder)
            command.assert_any_call(
                "rcodesign",
                "sign",
                "--code-signature-flags",
                "runtime",
                str(dist / "package/bin/codex-exec-server"),
            )

    def test_native_macos_build_signs_and_smokes_with_apple_tools(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            archive = root / "package.tar.xz"
            archive.write_bytes(b"package")
            entitlements = root / ".github/scripts/macos-signing/codex.entitlements.plist"
            entitlements.parent.mkdir(parents=True)
            entitlements.write_text("entitlements")
            with (
                mock.patch.object(release, "ROOT", root),
                mock.patch.object(release.sys, "platform", "darwin"),
                mock.patch.object(
                    release,
                    "plan",
                    return_value={"source_commit": "a" * 40, "version": "1.0.0"},
                ),
                mock.patch.object(release, "run") as command,
                mock.patch.object(release, "smoke") as native_smoke,
                mock.patch.object(release, "archive_package", return_value=archive),
                mock.patch.dict(os.environ),
            ):
                release.build(release.TARGET)
            package = root / "fork-dist/package"
            builder = command.call_args_list[0].args
            self.assertIn(str(root / "scripts/fork/cargo-timed.sh"), builder)
            self.assertNotIn("--strip-tool", builder)
            command.assert_any_call(
                "codesign",
                "--force",
                "--sign",
                "-",
                "--options",
                "runtime",
                "--entitlements",
                str(entitlements),
                str(package / "bin/codex"),
            )
            native_smoke.assert_called_once_with(package)

    def test_macos_signing_failure_does_not_produce_a_distribution_manifest(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)

            def command(*args):
                if args[0] == "rcodesign":
                    raise subprocess.CalledProcessError(1, args)

            with (
                mock.patch.object(release, "ROOT", root),
                mock.patch.object(release.sys, "platform", "linux"),
                mock.patch.object(
                    release,
                    "plan",
                    return_value={"source_commit": "a" * 40, "version": "1.0.0"},
                ),
                mock.patch.object(release, "run", side_effect=command),
                mock.patch.object(release, "smoke"),
                mock.patch.object(release, "archive_package") as archive,
                mock.patch.dict(os.environ),
            ):
                with self.assertRaises(subprocess.CalledProcessError):
                    release.build(release.TARGET)
                archive.assert_not_called()
                self.assertFalse((root / "fork-dist/fork-release.json").exists())

    def test_smoke_rejects_package_without_standalone_exec_server(self):
        with tempfile.TemporaryDirectory() as directory:
            package = Path(directory)
            (package / "codex-package.json").write_text(
                json.dumps({"version": "1.0.0"})
            )

            def run_binary(*args, **kwargs):
                if args[0] == str(package / "bin/codex-exec-server"):
                    raise FileNotFoundError(args[0])
                return subprocess.CompletedProcess(args, 0, stdout="codex-cli 1.0.0")

            with (
                mock.patch.object(release, "run", side_effect=run_binary),
                mock.patch.object(release, "initialize_app_server") as initialize,
                self.assertRaises(FileNotFoundError),
            ):
                release.smoke(package)
            initialize.assert_not_called()


class InstallerTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.home = self.root / "codex-home"
        self.bin = self.root / "visible-bin"
        self.network = self.root / "network"
        self.network.mkdir()
        tools = self.root / "tools"
        tools.mkdir()
        self.tools = tools
        # 隔离 axel 和 gh 后，GNU tar 仍需通过 PATH 调用 xz。
        if xz := shutil.which("xz"):
            (tools / "xz").symlink_to(xz)
        self.executable(
            tools / "gh",
            """#!/bin/sh
[ "$*" = 'auth token --hostname github.com' ] || exit 2
[ -n "${FAKE_GH_TOKEN:-}" ] || exit 1
printf '%s\\n' "$FAKE_GH_TOKEN"
""",
        )
        self.executable(
            tools / "uname",
            (
                '#!/bin/sh\ncase "$1" in -s) echo Darwin;; -m) echo arm64;; esac\n'
                if sys.platform == "darwin"
                else '#!/bin/sh\ncase "$1" in -s) echo Linux;; -m) echo x86_64;; esac\n'
            ),
        )
        self.executable(
            tools / "curl",
            """#!/usr/bin/env python3
import os, pathlib, shutil, sys
args = sys.argv[1:]
url = next(arg for arg in args if arg.startswith("https://"))
headers = []
for i, arg in enumerate(args):
    if arg in ("-H", "--header"):
        value = args[i + 1]
        headers.extend(pathlib.Path(value[1:]).read_text().splitlines() if value.startswith("@") else [value])
with (pathlib.Path(os.environ["FAKE_NETWORK"]) / "requests.jsonl").open("a") as log:
    import json
    log.write(json.dumps({"url": url, "headers": headers, "args": args}) + "\\n")
if url.endswith((".tar.xz", ".tar.gz")) and os.environ.get("FAIL_PACKAGE_DOWNLOAD") == "1":
    print("curl: (22) The requested URL returned error: 503", file=sys.stderr)
    sys.exit(22)
if url.endswith((".tar.xz", ".tar.gz")) and os.environ.get("FAIL_AXEL") == "1":
    output = pathlib.Path(args[args.index("-o") + 1])
    assert not output.exists(), "axel partial file was not removed"
    assert not pathlib.Path(str(output) + ".st").exists(), "axel state was not removed"
if "/releases?" in url and os.environ.get("REQUIRE_GH_AUTH") == "1":
    if headers != ["Authorization: Bearer " + os.environ["FAKE_GH_TOKEN"]]:
        print("curl: (22) The requested URL returned error: 403", file=sys.stderr)
        sys.exit(22)
filename = "releases.json" if "/releases?" in url else url.rsplit("/", 1)[1]
shutil.copyfile(pathlib.Path(os.environ["FAKE_NETWORK"]) / filename, args[args.index("-o") + 1])
""",
        )
        self.env = {
            **os.environ,
            # 不让宿主机的可选下载器影响 curl 路径的安装契约。
            "PATH": os.pathsep.join(
                [str(tools)]
                + [
                    entry
                    for entry in os.environ["PATH"].split(os.pathsep)
                    if not (Path(entry) / "axel").exists()
                ]
            ),
            "CODEX_HOME": str(self.home),
            "CODEX_INSTALL_DIR": str(self.bin),
            "FAKE_NETWORK": str(self.network),
        }
        self.env.pop("CODEX_RELEASE", None)
        self.target = release.TARGET if sys.platform == "darwin" else release.TARGETS[1]
        self.version = "0.162.0-alpha.14.fork.1"
        self.tag = f"fork-v{self.version}"
        (self.network / "releases.json").write_text(
            json.dumps(
                [
                    {"tag_name": "fork-v9.0.0-alpha.1.fork", "draft": True},
                    {"tag_name": self.tag, "draft": False},
                ]
            )
        )

    def executable(self, path, text):
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)
        path.chmod(0o755)

    def prepare_build(self, commit, compression="xz", legacy=False):
        package = self.root / f"package-{commit}"
        package.mkdir()
        (package / "codex-package.json").write_text(
            json.dumps({"version": self.version, "target": self.target})
        )
        self.executable(
            package / "bin/codex", f"#!/bin/sh\necho 'codex-cli {self.version}'\n"
        )
        for binary in [
            "bin/codex-code-mode-host",
            "bin/codex-exec-server",
            "codex-path/rg",
            "codex-resources/bwrap",
        ]:
            self.executable(package / binary, "#!/bin/sh\nexit 0\n")
        # Changing source without changing the software version changes the actual package.
        (package / "source.txt").write_text(commit)
        archive = self.root / f"archive.tar.{compression}"
        with tarfile.open(archive, f"w:{compression}") as handle:
            handle.add(package, arcname=".")
        digest = hashlib.sha256(archive.read_bytes()).hexdigest()
        asset = f"codex-package-{self.target}{'-' + digest if legacy else ''}.tar.{compression}"
        (self.network / asset).write_bytes(archive.read_bytes())
        manifest = {
            "version": self.version,
            "source_commit": commit * 40,
            "sha256": digest,
            "asset": asset,
        }
        if not legacy:
            manifest["packages"] = {self.target: {"asset": asset, "sha256": digest}}
        (self.network / "fork-release.json").write_text(json.dumps(manifest))
        return manifest

    def install(self, *args, succeeds=True):
        result = subprocess.run(
            ["sh", str(Path(__file__).with_name("install.sh")), *args],
            check=False,
            env=self.env,
            capture_output=True,
            text=True,
            timeout=15,
        )
        if succeeds:
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        else:
            self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        return result

    def selected(self):
        return (self.home / "packages/standalone/current").resolve()

    def enable_axel(self):
        self.executable(
            self.tools / "axel",
            """#!/usr/bin/env python3
import json, os, pathlib, shutil, sys
args = sys.argv[1:]
network = pathlib.Path(os.environ["FAKE_NETWORK"])
url = next(arg for arg in args if arg.startswith("https://"))
output = pathlib.Path(args[args.index("-o") + 1])
with (network / "axel.jsonl").open("a") as log:
    log.write(json.dumps({"url": url, "args": args}) + "\\n")
if os.environ.get("FAIL_AXEL") == "1":
    output.write_bytes(b"partial")
    pathlib.Path(str(output) + ".st").write_bytes(b"resume state")
    print("axel: connection failed", file=sys.stderr)
    sys.exit(1)
shutil.copyfile(network / url.rsplit("/", 1)[1], output)
if os.environ.get("CORRUPT_AXEL") == "1":
    output.write_bytes(b"corrupted download")
""",
        )

    def test_axel_downloads_only_package_with_default_connections(self):
        self.enable_axel()
        manifest = self.prepare_build("a")
        result = self.install()
        requests = [
            json.loads(line)
            for line in (self.network / "axel.jsonl").read_text().splitlines()
        ]
        self.assertEqual(len(requests), 1)
        self.assertTrue(requests[0]["url"].endswith(manifest["asset"]))
        self.assertIn("-q", requests[0]["args"])
        self.assertNotIn("-n", requests[0]["args"])
        self.assertFalse(
            any(arg.startswith("--num-connections") for arg in requests[0]["args"])
        )
        self.assertEqual(result.stderr, "")
        self.assertFalse(
            any(
                json.loads(line)["url"].endswith((".tar.xz", ".tar.gz"))
                for line in (self.network / "requests.jsonl").read_text().splitlines()
            )
        )

    def test_axel_failure_falls_back_to_curl(self):
        self.enable_axel()
        self.prepare_build("a")
        self.env["FAIL_AXEL"] = "1"
        result = self.install()
        self.assertIn("axel: connection failed", result.stderr)
        self.assertIn("retrying with curl", result.stderr)
        self.assertIn("✓ Installed", result.stdout)

    def test_axel_corruption_preserves_selected_package(self):
        self.prepare_build("a")
        self.install()
        old = self.selected()
        self.enable_axel()
        self.prepare_build("b")
        self.env["CORRUPT_AXEL"] = "1"
        result = self.install(succeeds=False)
        self.assertIn("Package checksum mismatch", result.stderr)
        self.assertEqual(self.selected(), old)

    def test_axel_interactive_progress_goes_to_terminal(self):
        self.enable_axel()
        self.prepare_build("a")
        master, slave = pty.openpty()
        try:
            result = subprocess.run(
                ["sh", str(Path(__file__).with_name("install.sh"))],
                env=self.env,
                stdout=subprocess.PIPE,
                stderr=slave,
                text=True,
                timeout=15,
                check=False,
            )
            self.assertEqual(result.returncode, 0, result.stdout)
        finally:
            os.close(slave)
            os.close(master)
        request = json.loads((self.network / "axel.jsonl").read_text())
        self.assertIn("-a", request["args"])
        self.assertNotIn("-q", request["args"])

    def test_noninteractive_install_has_compact_output_and_silent_downloads(self):
        self.prepare_build("a")
        result = self.install()
        self.assertIn(f"✓ Installed {self.version} (aaaaaaaa)", result.stdout)
        self.assertIn("Restart Codex to use the new version.", result.stdout)
        self.assertNotIn("a" * 40, result.stdout)
        self.assertNotIn("Background upgrades", result.stdout)
        self.assertEqual(result.stderr, "")
        requests = [
            json.loads(line)
            for line in (self.network / "requests.jsonl").read_text().splitlines()
        ]
        for request in requests:
            self.assertTrue(
                "-s" in request["args"] or "-fsS" in request["args"], request
            )

    def test_current_build_skips_download_and_restart_message(self):
        self.prepare_build("a")
        self.install()
        old = self.selected()
        (self.network / "requests.jsonl").unlink()
        result = self.install()
        self.assertIn(f"Already up to date: {self.version} (aaaaaaaa)", result.stdout)
        self.assertNotIn("Restart", result.stdout)
        self.assertNotIn("Installed", result.stdout)
        self.assertEqual(self.selected(), old)
        requests = (self.network / "requests.jsonl").read_text().splitlines()
        self.assertFalse(
            any(
                json.loads(line)["url"].endswith((".tar.xz", ".tar.gz"))
                for line in requests
            )
        )

    def test_interactive_download_only_shows_progress_for_package(self):
        self.prepare_build("a")
        master, slave = pty.openpty()
        try:
            result = subprocess.run(
                ["sh", str(Path(__file__).with_name("install.sh"))],
                env=self.env,
                stdout=subprocess.PIPE,
                stderr=slave,
                text=True,
                timeout=15,
                check=False,
            )
            self.assertEqual(result.returncode, 0, result.stdout)
        finally:
            os.close(slave)
            os.close(master)
        requests = [
            json.loads(line)
            for line in (self.network / "requests.jsonl").read_text().splitlines()
        ]
        for request in requests:
            self.assertEqual(
                "--progress-bar" in request["args"],
                request["url"].endswith((".tar.xz", ".tar.gz")),
            )

    def test_download_failure_preserves_diagnostics_and_selected_package(self):
        self.prepare_build("a")
        self.install()
        old = self.selected()
        self.prepare_build("b")
        self.env["FAIL_PACKAGE_DOWNLOAD"] = "1"
        result = self.install(succeeds=False)
        self.assertIn("curl: (22)", result.stderr)
        self.assertIn("Package download failed; current CLI unchanged.", result.stderr)
        self.assertNotIn("✓ Installed", result.stdout)
        self.assertEqual(self.selected(), old)

    def test_same_version_update_selects_new_build_and_preserves_old_package(self):
        if sys.platform == "darwin":
            self.executable(
                self.tools / "mv",
                '#!/bin/sh\n[ "$1" != -fh ] || exit 1\nexec /bin/mv "$@"\n',
            )
        first = self.prepare_build("a")
        self.install()
        old = self.selected()
        second = self.prepare_build("b")
        self.install()
        self.assertNotEqual(self.selected(), old)
        self.assertTrue(old.is_dir())
        self.assertEqual(
            json.loads((self.selected() / "fork-release.json").read_text()), second
        )
        self.assertNotEqual(first["sha256"], second["sha256"])
        self.assertEqual(first["asset"], second["asset"])
        self.assertFalse(
            (self.home / "packages/standalone/auto-update-version").exists()
        )
        self.install("--rollback")
        self.assertEqual(self.selected(), old)

    def test_checksum_failure_leaves_current_unchanged(self):
        self.prepare_build("a")
        self.install()
        old = self.selected()
        manifest = self.prepare_build("b")
        (self.network / manifest["asset"]).write_bytes(b"corrupted download")
        self.install(succeeds=False)
        self.assertEqual(self.selected(), old)
        self.assertTrue((self.bin / "codex").exists())

    def test_same_build_update_is_idempotent(self):
        self.prepare_build("a")
        self.install()
        old = self.selected()
        self.install()
        self.assertEqual(self.selected(), old)
        self.assertFalse(
            (self.home / "packages/standalone/fork-previous").exists(),
            str((self.home / "packages/standalone/fork-previous").resolve())
            + " vs "
            + str(old),
        )

    def test_update_invalidates_the_previous_build_notice(self):
        self.prepare_build("a")
        self.install()
        cache = self.home / "fork-version.json"
        cache.write_text(json.dumps({"latest_commit": "a" * 40}))
        self.prepare_build("b")
        self.install()
        self.assertFalse(
            cache.exists(), "old commit would look like a different update"
        )

    def test_manifest_version_mismatch_does_not_install(self):
        manifest = self.prepare_build("a")
        manifest["version"] = "0.162.0-alpha.13.fork"
        (self.network / "fork-release.json").write_text(json.dumps(manifest))
        self.install(succeeds=False)
        self.assertFalse((self.home / "packages/standalone/current").exists())

    def test_explicit_version_uses_fork_release(self):
        self.prepare_build("a")
        self.install("--release", self.version)
        self.assertTrue((self.bin / "codex").exists())

    @unittest.skipUnless(sys.platform == "darwin", "Historical releases are macOS only")
    def test_explicit_version_accepts_existing_gzip_release(self):
        self.version = "0.162.0-alpha.14.fork"
        manifest = self.prepare_build("a", compression="gz", legacy=True)
        self.install("--release", self.version)
        self.assertEqual(
            json.loads((self.selected() / "fork-release.json").read_text()), manifest
        )
        self.assertTrue((self.bin / "codex").exists())

    def test_logged_in_gh_authenticates_api_without_leaking_to_downloads(self):
        self.prepare_build("a")
        self.env["FAKE_GH_TOKEN"] = "test-only-gh-token"
        self.env["REQUIRE_GH_AUTH"] = "1"
        result = self.install()
        requests = [
            json.loads(line)
            for line in (self.network / "requests.jsonl").read_text().splitlines()
        ]
        self.assertEqual(
            requests[0]["headers"], ["Authorization: Bearer test-only-gh-token"]
        )
        self.assertTrue(all(not request["headers"] for request in requests[1:]))
        self.assertNotIn(self.env["FAKE_GH_TOKEN"], result.stdout + result.stderr)

    def test_installer_without_gh_can_use_public_api(self):
        self.prepare_build("a")
        (self.tools / "gh").unlink()
        self.env["PATH"] = str(self.tools) + ":/usr/bin:/bin:/usr/sbin:/sbin"
        self.install()
        requests = (self.network / "requests.jsonl").read_text().splitlines()
        self.assertTrue(all(not json.loads(line)["headers"] for line in requests))

    def test_logged_out_gh_can_use_public_api(self):
        self.prepare_build("a")
        self.install()
        requests = (self.network / "requests.jsonl").read_text().splitlines()
        self.assertTrue(all(not json.loads(line)["headers"] for line in requests))

    def test_empty_legacy_directory_does_not_block_installation(self):
        """取得系统锁后可移除旧空目录锁，不阻塞正常安装。"""
        self.prepare_build("a")
        legacy = self.home / "packages/standalone/fork-install.lock"
        legacy.mkdir(parents=True)
        self.install()
        self.assertFalse(legacy.exists())

    def test_unknown_contents_in_legacy_lock_are_preserved(self):
        """旧目录锁含有未知文件时拒绝自动移除，保留原内容。"""
        self.prepare_build("a")
        legacy = self.home / "packages/standalone/fork-install.lock"
        legacy.mkdir(parents=True)
        (legacy / "unknown").write_text("preserve")
        self.install(succeeds=False)
        self.assertEqual((legacy / "unknown").read_text(), "preserve")

    def test_sigkill_releases_installer_lock(self):
        """安装器在下载阶段被强杀后，下一次仍可安装，锁文件本身保持原 inode。"""
        self.prepare_build("a")
        ready = self.root / "ready"
        curl = self.tools / "curl"
        original = curl.read_text()
        curl.write_text(
            original.replace(
                "args = sys.argv[1:]",
                'import time\npathlib.Path(os.environ["INSTALL_READY"]).write_text("ready")\ntime.sleep(60)\nargs = sys.argv[1:]',
            )
        )
        owner = subprocess.Popen(
            ["sh", str(Path(__file__).with_name("install.sh"))],
            env={**self.env, "INSTALL_READY": str(ready)},
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            start_new_session=True,
        )
        try:
            deadline = time.monotonic() + 5
            while not ready.exists() and time.monotonic() < deadline:
                time.sleep(0.01)
            self.assertTrue(ready.exists())
            lock = self.home / "packages/standalone/install.lock"
            inode = lock.stat().st_ino
        finally:
            os.killpg(owner.pid, signal.SIGKILL)
            owner.communicate(timeout=5)
            curl.write_text(original)
        self.install()
        self.assertEqual(lock.stat().st_ino, inode)

    @unittest.skipUnless(sys.platform == "darwin", "macOS advisory lock")
    def test_official_installer_lock_prevents_fork_selection(self):
        self.prepare_build("a")
        root = self.home / "packages/standalone"
        root.mkdir(parents=True)
        legacy = root / "fork-install.lock"
        legacy.mkdir()
        owner = subprocess.Popen(
            [
                "/usr/bin/lockf",
                "-t",
                "0",
                str(root / "install.lock"),
                "python3",
                "-c",
                "import time; print('locked', flush=True); time.sleep(30)",
            ],
            stdout=subprocess.PIPE,
            text=True,
            start_new_session=True,
        )
        try:
            self.assertEqual(owner.stdout.readline().strip(), "locked")
            self.install(succeeds=False)
            self.assertFalse((root / "current").exists())
            self.assertTrue(legacy.is_dir())
        finally:
            os.killpg(owner.pid, signal.SIGTERM)
            owner.wait()
            owner.stdout.close()


if __name__ == "__main__":
    unittest.main()
