"""Unit tests for `harness/scripts/release_harness.py`."""

from __future__ import annotations

import importlib.util
import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

from tests import test_check_model_catalog as catalog_fixture
from tests.harness_stubs import write_exec

ROOT = Path(__file__).resolve().parent.parent
SCRIPT = ROOT / "harness" / "scripts" / "release_harness.py"
CRATE_CARGO = ROOT / "harness" / "crates" / "bytemark-review" / "Cargo.toml"
WORKSPACE_CARGO = ROOT / "harness" / "Cargo.toml"

X64_SHA = "a" * 64
ARM64_SHA = "b" * 64
SCHEMA_SHA = "c" * 64


def _load_release_module():
    spec = importlib.util.spec_from_file_location("release_harness_under_test", SCRIPT)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = mod
    spec.loader.exec_module(mod)
    return mod


RELEASE_MOD = _load_release_module()


def run_cli(*args: str, env: dict[str, str] | None = None) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [sys.executable, str(SCRIPT), *args],
        cwd=ROOT,
        env=env,
        capture_output=True,
        text=True,
        check=False,
    )


class PluginManifestTests(unittest.TestCase):
    def test_loads_real_bytemark_review_manifest(self) -> None:
        manifest = RELEASE_MOD.load_plugin_manifest(CRATE_CARGO)
        self.assertIn("telemetry-log", manifest.default_plugins)
        self.assertIn("grep", manifest.default_plugins)
        self.assertIn("read", manifest.default_plugins)
        self.assertIn("shell", manifest.default_plugins)
        for forbidden in RELEASE_MOD.FORBIDDEN_PLUGINS:
            self.assertNotIn(forbidden, manifest.default_plugins)
            self.assertNotIn(forbidden, manifest.feature_deps)

    def test_rejects_manifest_with_test_provider_or_test_support_in_default(self) -> None:
        bad_manifests = [
            '[features]\ndefault = ["grep", "test-provider"]\ngrep = ["dep:plugin-grep"]\ntest-provider = ["dep:plugin-fake-provider"]\n',
            '[features]\ndefault = ["grep"]\ngrep = ["dep:plugin-grep", "review-kernel/test-support"]\n',
            '[features]\ndefault = ["grep"]\ngrep = ["dep:plugin-fake-provider"]\n',
            '[features]\ndefault = []\n',
            '[features]\ndefault = ["grep", "grep"]\ngrep = ["dep:plugin-grep"]\n',
            '[features]\ngrep = ["dep:plugin-grep"]\n',
        ]
        for idx, body in enumerate(bad_manifests):
            with self.subTest(case=idx), tempfile.TemporaryDirectory() as tmp:
                path = Path(tmp) / "Cargo.toml"
                path.write_text(body, encoding="utf-8")
                with self.assertRaises(RELEASE_MOD.ToolError):
                    RELEASE_MOD.load_plugin_manifest(path)

    def test_list_plugins_cli(self) -> None:
        proc = run_cli("--list-plugins", "--json")
        self.assertEqual(proc.returncode, 0, proc.stderr)
        data = json.loads(proc.stdout)
        self.assertIn("telemetry-log", data["selectable_plugins"])
        self.assertIn("grep", data["selectable_plugins"])
        self.assertIn("test-provider", data["forbidden_plugins"])
        self.assertNotIn("test-provider", data["selectable_plugins"])


class PluginSelectionTests(unittest.TestCase):
    def setUp(self) -> None:
        self.manifest = RELEASE_MOD.load_plugin_manifest(CRATE_CARGO)

    def test_default_blank_and_explicit_full_set_use_default_mode(self) -> None:
        for raw in (None, "", "   ", "default", ",".join(self.manifest.default_plugins)):
            with self.subTest(raw=raw):
                sel = RELEASE_MOD.resolve_plugins(self.manifest, raw_plugins=raw)
                self.assertEqual(sel.mode, "default")
                self.assertEqual(sel.workflow_input, "default")
                self.assertFalse(sel.no_default_features)
                self.assertEqual(sel.cargo_features, "")
                self.assertEqual(sel.cargo_args, ())
                self.assertEqual(sel.excluded, ())
                self.assertEqual(sel.selected, self.manifest.default_plugins)

    def test_exclude_telemetry_log_and_grep_preserves_canonical_order(self) -> None:
        sel = RELEASE_MOD.resolve_plugins(
            self.manifest,
            exclude_plugins=["telemetry-log", "grep"],
        )
        self.assertEqual(sel.mode, "custom")
        self.assertTrue(sel.no_default_features)
        self.assertNotIn("telemetry-log", sel.selected)
        self.assertNotIn("grep", sel.selected)
        self.assertEqual(sel.excluded, ("grep", "telemetry-log"))
        self.assertEqual(sel.cargo_args, ("--no-default-features", "--features", sel.cargo_features))

    def test_explicit_subset_and_include_plugin_reorder_canonically(self) -> None:
        sel = RELEASE_MOD.resolve_plugins(
            self.manifest,
            raw_plugins="shell, read",
            include_plugins=["find"],
        )
        self.assertEqual(sel.mode, "custom")
        self.assertEqual(sel.selected, ("read", "find", "shell"))
        self.assertEqual(sel.workflow_input, "read,find,shell")
        self.assertEqual(sel.cargo_args, ("--no-default-features", "--features", "read,find,shell"))

    def test_none_selects_zero_optional_plugins(self) -> None:
        sel = RELEASE_MOD.resolve_plugins(self.manifest, raw_plugins="none")
        self.assertEqual(sel.mode, "none")
        self.assertEqual(sel.selected, ())
        self.assertEqual(sel.excluded, self.manifest.default_plugins)
        self.assertTrue(sel.no_default_features)
        self.assertEqual(sel.cargo_features, "")
        self.assertEqual(sel.cargo_args, ("--no-default-features",))

    def test_rejects_forbidden_unknown_duplicate_and_metachar_inputs(self) -> None:
        bad_inputs = [
            "test-provider",
            "fake-provider",
            "plugin-fake-provider",
            "test-support",
            "github-fixture",
            "read,test-provider",
            "unknown-plugin",
            "read,read",
            "read,,grep",
            ",read",
            "read,",
            "default,grep",
            "none,grep",
            "grep;rm -rf /",
            "$(id)",
            "`id`",
            "read\ngrep",
            "--all-features",
            "READ",
        ]
        for bad in bad_inputs:
            with self.subTest(bad=bad):
                with self.assertRaises(RELEASE_MOD.ReleaseError):
                    RELEASE_MOD.resolve_plugins(self.manifest, raw_plugins=bad)

    def test_rejects_conflicting_include_and_exclude(self) -> None:
        with self.assertRaises(RELEASE_MOD.ReleaseError):
            RELEASE_MOD.resolve_plugins(
                self.manifest,
                include_plugins=["grep"],
                exclude_plugins=["grep"],
            )

    def test_resolve_plugins_cli_writes_github_output(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out_file = Path(tmp) / "gh_output.txt"
            out_file.write_text("", encoding="utf-8")
            proc = run_cli(
                "--resolve-plugins",
                "read,diff",
                "--github-output",
                str(out_file),
                "--json",
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            parsed = json.loads(proc.stdout)
            self.assertEqual(parsed["selected"], ["read", "diff"])
            lines = dict(line.split("=", 1) for line in out_file.read_text(encoding="utf-8").splitlines())
            self.assertEqual(lines["plugins_mode"], "custom")
            self.assertEqual(lines["plugins_csv"], "read,diff")
            self.assertEqual(lines["no_default_features"], "true")
            self.assertEqual(lines["cargo_features"], "read,diff")


class VersionAndDryRunTests(unittest.TestCase):
    def test_bump_semver(self) -> None:
        self.assertEqual(RELEASE_MOD.bump_semver("0.1.1", "patch"), "0.1.2")
        self.assertEqual(RELEASE_MOD.bump_semver("0.1.1", "minor"), "0.2.0")
        self.assertEqual(RELEASE_MOD.bump_semver("0.1.1", "major"), "1.0.0")

    def test_dry_run_with_no_version_flags_uses_current_workspace_version(self) -> None:
        proc = run_cli("--dry-run", "--json")
        self.assertEqual(proc.returncode, 0, proc.stderr)
        plan = json.loads(proc.stdout)
        self.assertEqual(plan["current_version"], plan["target_version"])
        self.assertEqual(plan["tag"], f"harness-v{plan['target_version']}")
        self.assertFalse(plan["version_bump_needed"])
        self.assertEqual(plan["plugins"]["mode"], "default")
        self.assertEqual(plan["plugins"]["workflow_input"], "default")

    def test_dry_run_plan_with_bump_excluded_plugins_and_action_version(self) -> None:
        proc = run_cli(
            "--dry-run",
            "--bump",
            "minor",
            "--exclude-plugin",
            "telemetry-log",
            "--exclude-plugin",
            "grep",
            "--action-version",
            "2.1.0",
            "--json",
        )
        self.assertEqual(proc.returncode, 0, proc.stderr)
        plan = json.loads(proc.stdout)
        self.assertTrue(plan["version_bump_needed"])
        self.assertEqual(plan["plugins"]["mode"], "custom")
        self.assertEqual(plan["plugins"]["excluded"], ["grep", "telemetry-log"])
        self.assertEqual(plan["action_release"]["semver_tag"], "v2.1.0")
        self.assertEqual(plan["action_release"]["major_tag"], "v2")
        self.assertTrue(any("--mode v2-engine" in cmd for cmd in plan["action_release"]["commands"]))
        steps = [cmd.split()[:3] for cmd in plan["action_release"]["commands"] if not cmd.startswith("python3")]
        self.assertEqual(
            steps,
            [["git", "tag", "-a"], ["git", "push", "origin"], ["gh", "release", "create"],
             ["git", "tag", "-f"], ["git", "push", "--force"]],
        )
        dispatch_step = next(s for s in plan["steps"] if s["stage"] == "dispatch")
        self.assertIn(f"-f tag={plan['tag']}", dispatch_step["commands"][0])
        self.assertIn(f"-f plugins={plan['plugins']['workflow_input']}", dispatch_step["commands"][0])

    def test_rejects_bad_versions_and_conflicting_flags(self) -> None:
        bad_invocations = [
            ("--dry-run", "--version", "v0.2.0"),
            ("--dry-run", "--version", "harness-v0.2.0"),
            ("--dry-run", "--version", "0.2"),
            ("--dry-run", "--version", "0.02.0"),
            ("--dry-run", "--version", "0.2.0-rc1"),
            ("--dry-run", "--version", "0.2.0", "--bump", "patch"),
            ("--dry-run", "--action-version", "v2.1.0"),
            ("--dry-run", "--tag-action"),
            ("--dry-run", "--plugins", "test-provider"),
            ("--dry-run", "--include-plugin", "test-provider"),
            ("--dry-run", "--exclude-plugin", "does-not-exist"),
        ]
        for argv in bad_invocations:
            with self.subTest(argv=argv):
                proc = run_cli(*argv)
                self.assertEqual(proc.returncode, 1, f"expected exit 1 for {argv}, got {proc.returncode}: {proc.stderr}")


class ExecutionTests(unittest.TestCase):
    def test_update_workspace_cargo_version_preserves_comments_and_other_sections(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            cargo_toml = Path(tmp) / "Cargo.toml"
            cargo_toml.write_text(
                '[workspace]\nmembers = ["crates/a"]\n\n'
                '[workspace.package]\nversion = "0.1.1" # keep comment\nedition = "2024"\n\n'
                '[workspace.dependencies]\nserde = { version = "1" }\n',
                encoding="utf-8",
            )
            changed = RELEASE_MOD.update_workspace_cargo_version(cargo_toml, "0.2.0")
            self.assertTrue(changed)
            text = cargo_toml.read_text(encoding="utf-8")
            self.assertIn('version = "0.2.0" # keep comment', text)
            self.assertIn('serde = { version = "1" }', text)
            self.assertFalse(RELEASE_MOD.update_workspace_cargo_version(cargo_toml, "0.2.0"))

    def test_stage_pin_from_checksums_updates_pin_file(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            checksums = tmp_path / "SHA256SUMS"
            checksums.write_text(
                f"{X64_SHA}  bytemark-review-linux-x64\n"
                f"{ARM64_SHA}  bytemark-review-linux-arm64\n"
                f"{SCHEMA_SHA}  review.schema.json\n",
                encoding="utf-8",
            )
            pin_out = tmp_path / "harness-pin.json"
            proc = run_cli(
                "--stage",
                "pin",
                "--version",
                "0.2.0",
                "--pin-from-checksums",
                str(checksums),
                "--pin-file",
                str(pin_out),
            )
            self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
            written = json.loads(pin_out.read_text(encoding="utf-8"))
            self.assertEqual(written["version"], "0.2.0")
            self.assertEqual(written["tag"], "harness-v0.2.0")
            self.assertEqual(written["targets"]["linux-x64"]["sha256"], X64_SHA)
            self.assertEqual(written["targets"]["linux-arm64"]["sha256"], ARM64_SHA)

    def test_stage_dispatch_and_pin_invoke_gh_with_expected_args(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            fake_bin = tmp_path / "bin"
            fake_bin.mkdir()
            gh_log = tmp_path / "gh_calls.jsonl"
            state_file = tmp_path / "run_list_count.txt"
            state_file.write_text("0", encoding="utf-8")

            write_exec(
                fake_bin / "gh",
                f"#!{sys.executable}\n"
                "import json, pathlib, sys\n"
                f"LOG = pathlib.Path({str(gh_log)!r})\n"
                f"STATE = pathlib.Path({str(state_file)!r})\n"
                "args = sys.argv[1:]\n"
                "with LOG.open('a', encoding='utf-8') as fh:\n"
                "    fh.write(json.dumps(args) + '\\n')\n"
                "if args[:2] == ['run', 'list']:\n"
                "    count = int(STATE.read_text(encoding='utf-8'))\n"
                "    STATE.write_text(str(count + 1), encoding='utf-8')\n"
                "    if count == 0:\n"
                "        print('[]')\n"
                "    else:\n"
                "        print(json.dumps([{'databaseId': 98765, 'url': 'https://example.test/runs/98765'}]))\n"
                "    raise SystemExit(0)\n"
                "if args[:2] == ['workflow', 'run'] or args[:2] == ['run', 'watch']:\n"
                "    raise SystemExit(0)\n"
                "if args[:2] == ['pr', 'list']:\n"
                "    print(json.dumps([{'number': 42, 'url': 'https://example.test/pull/42', 'title': 'chore(harness): bump harness pin', 'headRefName': 'chore/bump-harness-pin-0.9.9'}]))\n"
                "    raise SystemExit(0)\n"
                "raise SystemExit(1)\n",
            )

            env = {**os.environ, "PATH": f"{fake_bin}{os.pathsep}{os.environ.get('PATH', '')}"}
            proc = run_cli(
                "--stage",
                "all",
                "--skip-bump",
                "--version",
                "0.9.9",
                "--plugins",
                "read,diff",
                "--wait",
                "--poll-interval",
                "1",
                "--timeout",
                "10",
                env=env,
            )
            self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
            calls = [json.loads(line) for line in gh_log.read_text(encoding="utf-8").splitlines()]
            workflow_call = next(c for c in calls if c[:2] == ["workflow", "run"])
            self.assertIn("harness-release.yml", workflow_call)
            self.assertIn("tag=harness-v0.9.9", workflow_call)
            self.assertIn("plugins=read,diff", workflow_call)
            watch_call = next(c for c in calls if c[:2] == ["run", "watch"])
            self.assertIn("98765", watch_call)
            self.assertIn("--exit-status", watch_call)
            pr_call = next(c for c in calls if c[:2] == ["pr", "list"])
            self.assertIn("chore/bump-harness-pin-0.9.9", pr_call)
            self.assertIn("https://example.test/pull/42", proc.stdout)

    def test_stage_bump_local_only_updates_cargo_toml_and_runs_cargo_sync(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            fake_bin = tmp_path / "bin"
            fake_bin.mkdir()
            cargo_log = tmp_path / "cargo_calls.jsonl"

            write_exec(
                fake_bin / "cargo",
                f"#!{sys.executable}\n"
                "import json, pathlib, sys\n"
                f"with pathlib.Path({str(cargo_log)!r}).open('a', encoding='utf-8') as fh:\n"
                "    fh.write(json.dumps(sys.argv[1:]) + '\\n')\n"
                "if sys.argv[1:2] == ['metadata']:\n"
                "    print('{}')\n",
            )

            workspace_cargo = tmp_path / "harness" / "Cargo.toml"
            workspace_cargo.parent.mkdir(parents=True)
            workspace_cargo.write_text(
                '[workspace]\nmembers = []\n\n[workspace.package]\nversion = "0.1.1"\n',
                encoding="utf-8",
            )

            env = {**os.environ, "PATH": f"{fake_bin}{os.pathsep}{os.environ.get('PATH', '')}"}
            proc = run_cli(
                "--repo-root",
                str(tmp_path),
                "--cargo-toml",
                str(workspace_cargo),
                "--crate-manifest",
                str(CRATE_CARGO),
                "--stage",
                "bump",
                "--bump",
                "patch",
                "--local-only",
                env=env,
            )
            self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
            self.assertIn('version = "0.1.2"', workspace_cargo.read_text(encoding="utf-8"))
            calls = [json.loads(line) for line in cargo_log.read_text(encoding="utf-8").splitlines()]
            self.assertEqual(calls[0][:2], ["update", "--workspace"])
            self.assertEqual(calls[1][:3], ["metadata", "--format-version", "1"])
            self.assertIn("--locked", calls[1])

    def test_stage_all_stops_after_bump_and_prints_dispatch_followup(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            fake_bin = tmp_path / "bin"
            fake_bin.mkdir()
            gh_log = tmp_path / "gh_calls.jsonl"
            git_log = tmp_path / "git_calls.jsonl"

            write_exec(
                fake_bin / "cargo",
                f"#!{sys.executable}\n"
                "import sys\n"
                "if sys.argv[1:2] == ['metadata']:\n"
                "    print('{}')\n",
            )

            write_exec(
                fake_bin / "git",
                f"#!{sys.executable}\n"
                "import json, pathlib, sys\n"
                f"with pathlib.Path({str(git_log)!r}).open('a', encoding='utf-8') as fh:\n"
                "    fh.write(json.dumps(sys.argv[1:]) + '\\n')\n"
                "raise SystemExit(0)\n",
            )

            write_exec(
                fake_bin / "gh",
                f"#!{sys.executable}\n"
                "import json, pathlib, sys\n"
                f"with pathlib.Path({str(gh_log)!r}).open('a', encoding='utf-8') as fh:\n"
                "    fh.write(json.dumps(sys.argv[1:]) + '\\n')\n"
                "if sys.argv[1:3] == ['pr', 'create']:\n"
                "    print('https://example.test/pull/101')\n"
                "    raise SystemExit(0)\n"
                "raise SystemExit(1)\n",
            )

            workspace_cargo = tmp_path / "harness" / "Cargo.toml"
            workspace_cargo.parent.mkdir(parents=True)
            workspace_cargo.write_text(
                '[workspace]\nmembers = []\n\n[workspace.package]\nversion = "0.1.1"\n',
                encoding="utf-8",
            )
            # The bump stage runs the model catalog check first: give it rows and a matching models.dev copy.
            catalog_fixture.write_repo(tmp_path)
            models = catalog_fixture.write_upstream(tmp_path / "api.json", catalog_fixture.UPSTREAM)
            catalog_fixture.write_python_stub(fake_bin, models)

            env = {**os.environ, "PATH": f"{fake_bin}{os.pathsep}{os.environ.get('PATH', '')}"}
            # Compare dry-run plan PR create command with live execution (F5) and ensure
            # --stage all stops before dispatch (F3).
            dry = run_cli(
                "--repo-root",
                str(tmp_path),
                "--cargo-toml",
                str(workspace_cargo),
                "--crate-manifest",
                str(CRATE_CARGO),
                "--stage",
                "all",
                "--bump",
                "patch",
                "--plugins",
                "read,diff",
                "--dry-run",
                "--json",
                env=env,
            )
            self.assertEqual(dry.returncode, 0, dry.stderr)
            plan = json.loads(dry.stdout)
            bump_step = next(s for s in plan["steps"] if s["stage"] == "bump")

            proc = run_cli(
                "--repo-root",
                str(tmp_path),
                "--cargo-toml",
                str(workspace_cargo),
                "--crate-manifest",
                str(CRATE_CARGO),
                "--stage",
                "all",
                "--bump",
                "patch",
                "--plugins",
                "read,diff",
                env=env,
            )
            self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
            self.assertIn("--stage dispatch --skip-bump --version 0.1.2 --plugins read,diff", proc.stdout)

            gh_calls = [json.loads(line) for line in gh_log.read_text(encoding="utf-8").splitlines()]
            self.assertEqual(len(gh_calls), 1, gh_calls)
            self.assertEqual(gh_calls[0][:2], ["pr", "create"])
            # Exact dry-run vs live parity on gh pr create command (title, body, flags).
            import shlex
            self.assertEqual(bump_step["commands"][-1], shlex.join(["gh", *gh_calls[0]]))

    def test_stage_all_without_wait_stops_after_dispatch_and_prints_pin_followup(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            fake_bin = tmp_path / "bin"
            fake_bin.mkdir()
            gh_log = tmp_path / "gh_calls.jsonl"

            write_exec(
                fake_bin / "gh",
                f"#!{sys.executable}\n"
                "import json, pathlib, sys\n"
                f"with pathlib.Path({str(gh_log)!r}).open('a', encoding='utf-8') as fh:\n"
                "    fh.write(json.dumps(sys.argv[1:]) + '\\n')\n"
                "if sys.argv[1:3] == ['workflow', 'run']:\n"
                "    raise SystemExit(0)\n"
                "raise SystemExit(1)\n",
            )

            env = {**os.environ, "PATH": f"{fake_bin}{os.pathsep}{os.environ.get('PATH', '')}"}
            proc = run_cli(
                "--stage",
                "all",
                "--skip-bump",
                "--version",
                "0.9.9",
                "--plugins",
                "read,diff",
                env=env,
            )
            self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
            self.assertIn("--stage pin --version 0.9.9", proc.stdout)
            gh_calls = [json.loads(line) for line in gh_log.read_text(encoding="utf-8").splitlines()]
            self.assertEqual(len(gh_calls), 1, gh_calls)
            self.assertEqual(gh_calls[0][:2], ["workflow", "run"])

    def _init_git_repo_with_origin(
        self,
        tmp_path: Path,
        *,
        version: str = "0.2.0",
        pin_data: dict[str, object] | None = None,
    ) -> tuple[Path, Path, Path, Path]:
        origin = tmp_path / "origin.git"
        repo = tmp_path / "repo"
        subprocess.run(["git", "init", "--bare", str(origin)], check=True, capture_output=True)
        subprocess.run(["git", "init", "-b", "main", str(repo)], check=True, capture_output=True)
        subprocess.run(["git", "config", "user.name", "Test"], cwd=repo, check=True, capture_output=True)
        subprocess.run(["git", "config", "user.email", "test@example.test"], cwd=repo, check=True, capture_output=True)
        subprocess.run(["git", "remote", "add", "origin", str(origin)], cwd=repo, check=True, capture_output=True)

        workspace_cargo = repo / "harness" / "Cargo.toml"
        workspace_cargo.parent.mkdir(parents=True)
        workspace_cargo.write_text(
            f'[workspace]\nmembers = []\n\n[workspace.package]\nversion = "{version}"\n',
            encoding="utf-8",
        )
        pin_file = repo / "bytemark" / "harness-pin.json"
        pin_file.parent.mkdir(parents=True)
        if pin_data is None:
            pin_data = {
                "version": version,
                "tag": f"harness-v{version}",
                "targets": {
                    "linux-x64": {"asset": "bytemark-review-linux-x64", "sha256": X64_SHA},
                    "linux-arm64": {"asset": "bytemark-review-linux-arm64", "sha256": ARM64_SHA},
                },
            }
        pin_file.write_text(json.dumps(pin_data, indent=2) + "\n", encoding="utf-8")
        self._write_action_yml(repo, "opencode")
        subprocess.run(["git", "add", "."], cwd=repo, check=True, capture_output=True)
        subprocess.run(["git", "commit", "-m", "init"], cwd=repo, check=True, capture_output=True)
        subprocess.run(["git", "push", "-u", "origin", "main"], cwd=repo, check=True, capture_output=True)
        return repo, origin, workspace_cargo, pin_file

    def _git(self, cwd: Path, *args: str) -> str:
        return subprocess.run(["git", *args], cwd=cwd, check=True, capture_output=True, text=True).stdout.strip()

    def _write_action_yml(self, repo: Path, engine: str) -> None:
        (repo / "action.yml").write_text(
            f'name: test\ninputs:\n  engine:\n    default: "{engine}"\n', encoding="utf-8"
        )

    def _commit_file(self, repo: Path, name: str) -> None:
        (repo / name).write_text(f"{name}\n", encoding="utf-8")
        self._git(repo, "add", ".")
        self._git(repo, "commit", "-m", f"add {name}")

    def _init_release_lines(self, tmp_path: Path) -> tuple[Path, Path]:
        """Release v2.9.0 and v2.10.0 on `v2`, then v3.0.0 on `main` with the harness engine."""
        repo, origin, _cargo, _pin = self._init_git_repo_with_origin(tmp_path)
        self._git(repo, "tag", "-a", "v2.9.0", "-m", "v2.9.0")
        self._commit_file(repo, "second.txt")
        self._git(repo, "tag", "-a", "v2.10.0", "-m", "v2.10.0")
        self._git(repo, "tag", "v2", "v2.10.0^{}")
        self._git(repo, "branch", "v2-fixes")
        self._write_action_yml(repo, "harness")
        self._git(repo, "commit", "-am", "default to harness")
        self._git(repo, "tag", "-a", "v3.0.0", "-m", "v3.0.0")
        self._git(repo, "tag", "v3", "v3.0.0^{}")
        self._git(repo, "push", "origin", "main", "v2-fixes", "--tags")
        return repo, origin

    def _tag_action(self, tmp_path: Path, repo: Path, action_version: str) -> subprocess.CompletedProcess[str]:
        fake_bin = tmp_path / "bin"
        self._make_stub_gh(fake_bin, tmp_path / "gh.jsonl")
        return run_cli(
            "--repo-root", str(repo),
            "--cargo-toml", str(repo / "harness" / "Cargo.toml"),
            "--crate-manifest", str(CRATE_CARGO),
            "--pin-file", str(repo / "bytemark" / "harness-pin.json"),
            "--stage", "action",
            "--version", "0.2.0",
            "--action-version", action_version,
            "--tag-action",
            env={**os.environ, "PATH": f"{fake_bin}{os.pathsep}{os.environ.get('PATH', '')}"},
        )

    def _assert_refused(self, tmp_path: Path, repo: Path, origin: Path, action_version: str, error: str) -> None:
        origin_tags = self._git(origin, "show-ref", "--tags")
        local_tags = self._git(repo, "show-ref", "--tags")
        proc = self._tag_action(tmp_path, repo, action_version)
        self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
        self.assertIn(error, proc.stderr)
        self.assertEqual(self._git(origin, "show-ref", "--tags"), origin_tags)
        self.assertEqual(self._git(repo, "show-ref", "--tags"), local_tags)
        self.assertEqual(self._gh_creates(tmp_path), [])

    def _assert_released(self, tmp_path: Path, repo: Path, origin: Path, action_version: str) -> None:
        proc = self._tag_action(tmp_path, repo, action_version)
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        head = self._git(repo, "rev-parse", "HEAD")
        major_tag = "v" + action_version.split(".")[0]
        self.assertEqual(self._git(origin, "rev-parse", f"v{action_version}^{{}}"), head)
        self.assertEqual(self._git(origin, "rev-parse", f"{major_tag}^{{}}"), head)

    def test_tag_action_refuses_commit_off_the_release_line(self) -> None:
        def unmerged_pushed_branch(repo: Path, _origin: Path) -> None:
            self._git(repo, "checkout", "-b", "feature")
            self._commit_file(repo, "feature.txt")
            self._git(repo, "push", "origin", "feature")

        def stale_origin_main(repo: Path, origin: Path) -> None:
            # The local origin/main still holds a commit that origin has since dropped.
            old_main = self._git(origin, "rev-parse", "main")
            self._commit_file(repo, "dropped.txt")
            self._git(repo, "push", "origin", "main")
            self._git(origin, "update-ref", "refs/heads/main", old_main)

        def unpushed_v2_fix(repo: Path, _origin: Path) -> None:
            self._git(repo, "checkout", "v2-fixes")
            self._commit_file(repo, "fix.txt")

        def v2_fix_on_deleted_branch(repo: Path, origin: Path) -> None:
            self._git(repo, "checkout", "-b", "gone", "v2-fixes")
            self._commit_file(repo, "fix.txt")
            self._git(repo, "push", "origin", "gone")
            self._git(origin, "update-ref", "-d", "refs/heads/gone")

        def v2_fix_from_older_release(repo: Path, _origin: Path) -> None:
            self._git(repo, "checkout", "-b", "old-v2", "v2.9.0")
            self._commit_file(repo, "fix.txt")
            self._git(repo, "push", "origin", "old-v2")

        def main_commit_before_last_release(repo: Path, _origin: Path) -> None:
            self._git(repo, "checkout", "--detach", "v3.0.0~1")

        cases = [
            (main_commit_before_last_release, "3.0.1", "does not descend from v3.0.0"),
            (unmerged_pushed_branch, "3.0.1", "HEAD is not on origin/main"),
            (unmerged_pushed_branch, "4.0.0", "HEAD is not on origin/main"),
            (stale_origin_main, "3.0.1", "HEAD is not on origin/main"),
            (unpushed_v2_fix, "2.10.1", "HEAD is not on any origin branch"),
            (v2_fix_on_deleted_branch, "2.10.1", "HEAD is not on any origin branch"),
            (v2_fix_from_older_release, "2.10.1", "does not descend from v2.10.0"),
            (lambda _repo, _origin: None, "1.0.0", "no v1.x.y release"),
        ]
        for arrange, action_version, error in cases:
            with (
                self.subTest(case=arrange.__name__, version=action_version),
                tempfile.TemporaryDirectory() as tmp,
            ):
                tmp_path = Path(tmp)
                repo, origin = self._init_release_lines(tmp_path)
                arrange(repo, origin)
                self._assert_refused(tmp_path, repo, origin, action_version, error)

    def test_tag_action_refuses_v2_release_from_main(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            repo, origin = self._init_release_lines(tmp_path)
            self._assert_refused(tmp_path, repo, origin, "2.10.1", "v2 engine check")

    def test_tag_action_refuses_version_below_last_release_of_its_major(self) -> None:
        # 2.9.1 sorts above 2.10.0 as a string, so this also covers the numeric comparison.
        for branch, action_version in (("v2-fixes", "2.9.1"), ("main", "2.9.1")):
            with self.subTest(branch=branch), tempfile.TemporaryDirectory() as tmp:
                tmp_path = Path(tmp)
                repo, origin = self._init_release_lines(tmp_path)
                self._git(repo, "checkout", branch)
                # The version comes from origin, so a clone without the tags is refused too.
                self._git(repo, "tag", "-d", "v2.10.0")
                self._assert_refused(tmp_path, repo, origin, action_version, "is not higher than v2.10.0")

    def test_tag_action_releases_from_the_right_line(self) -> None:
        for branch, action_version in (("main", "3.0.1"), ("main", "4.0.0"), ("v2-fixes", "2.10.1")):
            with self.subTest(version=action_version), tempfile.TemporaryDirectory() as tmp:
                tmp_path = Path(tmp)
                repo, origin = self._init_release_lines(tmp_path)
                self._git(repo, "checkout", branch)
                self._commit_file(repo, "fix.txt")
                self._git(repo, "push", "origin", branch)
                untouched = "v2" if branch == "main" else "v3"
                before = self._git(origin, "rev-parse", untouched)
                self._assert_released(tmp_path, repo, origin, action_version)
                self.assertEqual(self._git(origin, "rev-parse", untouched), before)

    def _make_stub_gh(self, fake_bin: Path, gh_log: Path, *, open_pin_pr: bool = False) -> None:
        fake_bin.mkdir(parents=True, exist_ok=True)
        pr_payload = (
            [{"number": 55, "url": "https://example.test/pull/55", "title": "chore(harness): bump harness pin", "headRefName": "chore/bump-harness-pin-0.2.0"}]
            if open_pin_pr
            else []
        )
        write_exec(
            fake_bin / "gh",
            f"#!{sys.executable}\n"
            "import json, pathlib, sys\n"
            f"with pathlib.Path({str(gh_log)!r}).open('a', encoding='utf-8') as fh:\n"
            "    fh.write(json.dumps(sys.argv[1:]) + '\\n')\n"
            "if sys.argv[1:3] == ['pr', 'list']:\n"
            f"    print(json.dumps({pr_payload!r}))\n"
            "    raise SystemExit(0)\n"
            f"releases = pathlib.Path({str(gh_log.with_name('releases.json'))!r})\n"
            f"fail_create = pathlib.Path({str(gh_log.with_name('fail-create'))!r})\n"
            "published = json.loads(releases.read_text()) if releases.exists() else []\n"
            f"list_output = pathlib.Path({str(gh_log.with_name('list-output'))!r})\n"
            "if sys.argv[1:3] == ['release', 'list']:\n"
            "    sys.stdout.write(list_output.read_text() if list_output.exists() else json.dumps(published))\n"
            "    raise SystemExit(0)\n"
            "if sys.argv[1:3] == ['release', 'create']:\n"
            "    if fail_create.exists():\n"
            "        fail_create.unlink()\n"
            "        raise SystemExit('HTTP 502')\n"
            "    if any(release['tagName'] == sys.argv[3] for release in published):\n"
            "        raise SystemExit('a release with the same tag name already exists')\n"
            "    releases.write_text(json.dumps([*published, {'tagName': sys.argv[3], 'isDraft': False}]))\n"
            "    raise SystemExit(0)\n"
            "raise SystemExit(1)\n",
        )

    def _gh_creates(self, tmp_path: Path) -> list[list[str]]:
        gh_log = tmp_path / "gh.jsonl"
        if not gh_log.exists():
            return []
        calls = [json.loads(line) for line in gh_log.read_text(encoding="utf-8").splitlines()]
        return [call for call in calls if call[:2] == ["release", "create"]]

    def _reject_next_push(self, origin: Path, tag: str) -> None:
        marker = origin / "reject-once"
        marker.write_text("", encoding="utf-8")
        write_exec(
            origin / "hooks" / "update",
            f'#!/bin/sh\n[ "$1" = "refs/tags/{tag}" ] && [ -e "{marker}" ] && rm "{marker}" && exit 1\nexit 0\n',
        )

    def _assert_already_complete(self, tmp_path: Path, repo: Path, origin: Path, action_version: str) -> None:
        def state() -> tuple[str, str, str]:
            return (
                self._git(origin, "show-ref"),
                self._git(repo, "show-ref", "--tags"),
                (tmp_path / "releases.json").read_text(encoding="utf-8"),
            )

        before, creates = state(), self._gh_creates(tmp_path)
        proc = self._tag_action(tmp_path, repo, action_version)
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        self.assertIn("already complete", proc.stdout)
        self.assertEqual(state(), before)
        self.assertEqual(self._gh_creates(tmp_path), creates)

    def test_tag_action_run_again_completes_a_release_that_failed_at_any_step(self) -> None:
        def fail_version_push(_tmp_path: Path, origin: Path) -> None:
            self._reject_next_push(origin, "v3.0.1")

        def fail_release_create(tmp_path: Path, _origin: Path) -> None:
            (tmp_path / "fail-create").write_text("", encoding="utf-8")

        def fail_major_push(_tmp_path: Path, origin: Path) -> None:
            self._reject_next_push(origin, "v3")

        cases = [
            # (failure, version tag on origin afterwards, release published afterwards)
            (fail_version_push, False, False),
            (fail_release_create, True, False),
            (fail_major_push, True, True),
        ]
        for fail, tagged, published in cases:
            for fresh_clone in (False, True):
                with (
                    self.subTest(failure=fail.__name__, fresh_clone=fresh_clone),
                    tempfile.TemporaryDirectory() as tmp,
                ):
                    tmp_path = Path(tmp)
                    repo, origin = self._init_release_lines(tmp_path)
                    self._commit_file(repo, "fix.txt")
                    self._git(repo, "push", "origin", "main")
                    released = self._git(repo, "rev-parse", "HEAD")
                    old_major = self._git(origin, "rev-parse", "v3^{}")
                    fail(tmp_path, origin)

                    proc = self._tag_action(tmp_path, repo, "3.0.1")
                    self.assertEqual(proc.returncode, 2, proc.stdout + proc.stderr)
                    self.assertEqual("v3.0.1" in self._git(origin, "tag", "--list").splitlines(), tagged)
                    self.assertEqual((tmp_path / "releases.json").exists(), published)
                    self.assertEqual(self._git(origin, "rev-parse", "v3^{}"), old_major)

                    # origin/main moves on before the second run, which starts from the same commit.
                    self._commit_file(repo, "later.txt")
                    self._git(repo, "push", "origin", "main")
                    self._git(repo, "checkout", "--detach", released)
                    if fresh_clone:
                        self._git(repo, "tag", "-d", "v3.0.1")
                    self._assert_released(tmp_path, repo, origin, "3.0.1")
                    releases = json.loads((tmp_path / "releases.json").read_text(encoding="utf-8"))
                    self.assertEqual([release["tagName"] for release in releases], ["v3.0.1"])
                    self._assert_already_complete(tmp_path, repo, origin, "3.0.1")

    def test_tag_action_resumes_first_release_of_a_major_after_a_newer_major(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            repo, origin = self._init_release_lines(tmp_path)
            self._commit_file(repo, "four.txt")
            self._git(repo, "tag", "-a", "v4.0.0", "-m", "v4.0.0")
            self._git(repo, "push", "origin", "main", "v4.0.0")
            self._git(repo, "checkout", "--detach", "v3.0.0")
            self._assert_released(tmp_path, repo, origin, "3.0.0")

    def test_tag_action_never_moves_the_major_tag_backwards(self) -> None:
        # v3.0.1 failed before its release existed, then v3.0.2 was tagged.
        for major_at, expected in (("v3.0.2", "v3.0.2"), ("v3.0.0", "v3.0.1")):
            with self.subTest(major_at=major_at), tempfile.TemporaryDirectory() as tmp:
                tmp_path = Path(tmp)
                repo, origin = self._init_release_lines(tmp_path)
                for version in ("v3.0.1", "v3.0.2"):
                    self._commit_file(repo, f"{version}.txt")
                    self._git(repo, "tag", "-a", version, "-m", version)
                self._git(repo, "push", "origin", "main", "v3.0.1", "v3.0.2")
                self._git(origin, "tag", "-f", "v3", major_at)
                self._git(repo, "checkout", "--detach", "v3.0.1")

                proc = self._tag_action(tmp_path, repo, "3.0.1")
                self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
                self.assertEqual(
                    self._git(origin, "rev-parse", "v3^{}"), self._git(origin, "rev-parse", f"{expected}^{{}}")
                )
                (create,) = self._gh_creates(tmp_path)
                self.assertEqual(create[2], "v3.0.1")
                self.assertIn("--latest=false", create)
                self._assert_already_complete(tmp_path, repo, origin, "3.0.1")

    def test_tag_action_refuses_a_major_tag_that_is_not_behind_head(self) -> None:
        def ahead(repo: Path) -> str:
            self._commit_file(repo, "ahead.txt")
            self._git(repo, "push", "origin", "main")
            return self._git(repo, "rev-parse", "HEAD")

        def unrelated(repo: Path) -> str:
            tree = self._git(repo, "rev-parse", "HEAD^{tree}")
            return self._git(repo, "commit-tree", tree, "-m", "unrelated")

        for place in (ahead, unrelated):
            for resumed in (False, True):
                with self.subTest(place=place.__name__, resumed=resumed), tempfile.TemporaryDirectory() as tmp:
                    tmp_path = Path(tmp)
                    repo, origin = self._init_release_lines(tmp_path)
                    self._commit_file(repo, "fix.txt")
                    self._git(repo, "push", "origin", "main")
                    released = self._git(repo, "rev-parse", "HEAD")
                    if resumed:
                        self._git(repo, "tag", "-a", "v3.0.1", "-m", "v3.0.1")
                        self._git(repo, "push", "origin", "v3.0.1")
                    major_commit = place(repo)
                    self._git(repo, "push", "--force", "origin", f"{major_commit}:refs/tags/v3")
                    self._git(repo, "checkout", "--detach", released)
                    self._assert_refused(
                        tmp_path, repo, origin, "3.0.1", f"the major tag 'v3' on origin points at {major_commit}"
                    )

    def test_tag_action_marks_latest_unless_a_resumed_release_has_a_higher_version(self) -> None:
        for resumed, latest in ((True, "--latest=false"), (False, "--latest=true")):
            with self.subTest(resumed=resumed), tempfile.TemporaryDirectory() as tmp:
                tmp_path = Path(tmp)
                repo, origin = self._init_release_lines(tmp_path)
                self._git(repo, "checkout", "v2-fixes")
                self._commit_file(repo, "fix.txt")
                self._git(repo, "push", "origin", "v2-fixes")
                if resumed:
                    self._git(repo, "tag", "-a", "v2.10.1", "-m", "v2.10.1")
                    self._git(repo, "push", "origin", "v2.10.1")
                self._assert_released(tmp_path, repo, origin, "2.10.1")
                (create,) = self._gh_creates(tmp_path)
                self.assertIn(latest, create)

    def test_tag_action_finished_release_is_complete_after_its_branch_is_deleted(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            repo, origin = self._init_release_lines(tmp_path)
            self._git(repo, "checkout", "v2-fixes")
            self._commit_file(repo, "fix.txt")
            self._git(repo, "push", "origin", "v2-fixes")
            self._assert_released(tmp_path, repo, origin, "2.10.1")
            self._git(origin, "update-ref", "-d", "refs/heads/v2-fixes")
            self._assert_already_complete(tmp_path, repo, origin, "2.10.1")

            # Another commit is still refused, although the release is finished.
            self._commit_file(repo, "later.txt")
            before = self._git(origin, "show-ref", "--tags")
            proc = self._tag_action(tmp_path, repo, "2.10.1")
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            self.assertIn("already exists on origin at", proc.stderr)
            self.assertEqual(self._git(origin, "show-ref", "--tags"), before)

    def test_tag_action_stops_when_the_release_list_is_not_a_json_list(self) -> None:
        for output in ("", "{}"):
            with self.subTest(output=output), tempfile.TemporaryDirectory() as tmp:
                tmp_path = Path(tmp)
                repo, origin = self._init_release_lines(tmp_path)
                (tmp_path / "list-output").write_text(output, encoding="utf-8")
                before = self._git(origin, "show-ref", "--tags")
                proc = self._tag_action(tmp_path, repo, "3.0.1")
                self.assertEqual(proc.returncode, 2, proc.stdout + proc.stderr)
                self.assertIn("gh release list returned unexpected JSON", proc.stderr)
                self.assertEqual(self._git(origin, "show-ref", "--tags"), before)
                self.assertEqual(self._gh_creates(tmp_path), [])

    def test_tag_action_refuses_resuming_a_tag_off_the_release_line(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            repo, origin = self._init_release_lines(tmp_path)
            self._git(repo, "checkout", "-b", "feature")
            self._commit_file(repo, "feature.txt")
            self._git(repo, "tag", "-a", "v3.0.1", "-m", "v3.0.1")
            self._git(repo, "push", "origin", "feature", "v3.0.1")
            self._assert_refused(tmp_path, repo, origin, "3.0.1", "HEAD is not on origin/main")

    def test_tag_action_refuses_a_draft_release(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            repo, origin = self._init_release_lines(tmp_path)
            (tmp_path / "releases.json").write_text(
                json.dumps([{"tagName": "v3.0.1", "isDraft": True}]), encoding="utf-8"
            )
            origin_tags = self._git(origin, "show-ref", "--tags")
            proc = self._tag_action(tmp_path, repo, "3.0.1")
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            self.assertIn("draft release for v3.0.1", proc.stderr)
            self.assertEqual(self._git(origin, "show-ref", "--tags"), origin_tags)
            self.assertEqual(self._gh_creates(tmp_path), [])

    def test_tag_action_refuses_dirty_tree(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            repo, _origin, workspace_cargo, pin_file = self._init_git_repo_with_origin(tmp_path)
            (repo / "dirty.txt").write_text("uncommitted\n", encoding="utf-8")
            fake_bin = tmp_path / "bin"
            gh_log = tmp_path / "gh.jsonl"
            self._make_stub_gh(fake_bin, gh_log)
            env = {**os.environ, "PATH": f"{fake_bin}{os.pathsep}{os.environ.get('PATH', '')}"}

            proc = run_cli(
                "--repo-root", str(repo),
                "--cargo-toml", str(workspace_cargo),
                "--crate-manifest", str(CRATE_CARGO),
                "--pin-file", str(pin_file),
                "--stage", "action",
                "--version", "0.2.0",
                "--action-version", "2.1.0",
                "--tag-action",
                env=env,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            self.assertIn("uncommitted changes", proc.stderr)
            self.assertFalse(gh_log.exists())

    def test_tag_action_refuses_existing_local_and_origin_tags(self) -> None:
        for on_origin, error in ((False, "already exists locally at"), (True, "already exists on origin at")):
            with self.subTest(on_origin=on_origin), tempfile.TemporaryDirectory() as tmp:
                tmp_path = Path(tmp)
                repo, origin = self._init_release_lines(tmp_path)
                self._git(repo, "tag", "-a", "v3.0.1", "-m", "existing")
                if on_origin:
                    self._git(repo, "push", "origin", "v3.0.1")
                    self._git(repo, "tag", "-d", "v3.0.1")
                self._commit_file(repo, "later.txt")
                self._git(repo, "push", "origin", "main")
                self._assert_refused(tmp_path, repo, origin, "3.0.1", error)

    def test_tag_action_refuses_stale_or_placeholder_pin(self) -> None:
        cases = [
            (
                "stale version",
                {
                    "version": "0.1.9",
                    "tag": "harness-v0.1.9",
                    "targets": {
                        "linux-x64": {"asset": "bytemark-review-linux-x64", "sha256": X64_SHA},
                        "linux-arm64": {"asset": "bytemark-review-linux-arm64", "sha256": ARM64_SHA},
                    },
                },
                "expected 'harness-v0.2.0'",
            ),
            (
                "bootstrap placeholder empty sha256",
                {
                    "version": "0.1.0",
                    "tag": "harness-v0.1.0",
                    "targets": {
                        "linux-x64": {"asset": "bytemark-review-linux-x64", "sha256": ""},
                        "linux-arm64": {"asset": "bytemark-review-linux-arm64", "sha256": ""},
                    },
                },
                "failed pin validation",
            ),
        ]
        for label, pin_data, expected_err in cases:
            with self.subTest(label=label), tempfile.TemporaryDirectory() as tmp:
                tmp_path = Path(tmp)
                repo, _origin, workspace_cargo, pin_file = self._init_git_repo_with_origin(
                    tmp_path,
                    version="0.2.0",
                    pin_data=pin_data,
                )
                fake_bin = tmp_path / "bin"
                gh_log = tmp_path / "gh.jsonl"
                self._make_stub_gh(fake_bin, gh_log)
                env = {**os.environ, "PATH": f"{fake_bin}{os.pathsep}{os.environ.get('PATH', '')}"}

                proc = run_cli(
                    "--repo-root", str(repo),
                    "--cargo-toml", str(workspace_cargo),
                    "--crate-manifest", str(CRATE_CARGO),
                    "--pin-file", str(pin_file),
                    "--stage", "action",
                    "--version", "0.2.0",
                    "--action-version", "2.1.0",
                    "--tag-action",
                    env=env,
                )
                self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
                self.assertIn(expected_err, proc.stderr)
                self.assertFalse(gh_log.exists())

    def test_tag_action_refuses_when_pin_stage_only_found_open_pr(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            repo, _origin, workspace_cargo, pin_file = self._init_git_repo_with_origin(tmp_path)
            fake_bin = tmp_path / "bin"
            gh_log = tmp_path / "gh.jsonl"
            self._make_stub_gh(fake_bin, gh_log, open_pin_pr=True)
            env = {**os.environ, "PATH": f"{fake_bin}{os.pathsep}{os.environ.get('PATH', '')}"}

            proc = run_cli(
                "--repo-root", str(repo),
                "--cargo-toml", str(workspace_cargo),
                "--crate-manifest", str(CRATE_CARGO),
                "--pin-file", str(pin_file),
                "--stage", "pin",
                "--version", "0.2.0",
                "--action-version", "2.1.0",
                "--tag-action",
                env=env,
            )
            self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
            self.assertIn("open/unmerged", proc.stderr)
            self.assertIn("--stage action --version 0.2.0 --action-version 2.1.0 --tag-action", proc.stderr)
            gh_calls = [json.loads(line) for line in gh_log.read_text(encoding="utf-8").splitlines()]
            self.assertEqual([c[:2] for c in gh_calls], [["pr", "list"]])
            tags = subprocess.run(["git", "tag", "--list"], cwd=repo, capture_output=True, text=True, check=True).stdout
            self.assertEqual(tags.strip(), "")

    def test_tag_action_succeeds_when_clean_and_pin_matches(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            repo, origin, workspace_cargo, pin_file = self._init_git_repo_with_origin(tmp_path)
            fake_bin = tmp_path / "bin"
            gh_log = tmp_path / "gh.jsonl"
            self._make_stub_gh(fake_bin, gh_log)
            env = {**os.environ, "PATH": f"{fake_bin}{os.pathsep}{os.environ.get('PATH', '')}"}

            proc = run_cli(
                "--repo-root", str(repo),
                "--cargo-toml", str(workspace_cargo),
                "--crate-manifest", str(CRATE_CARGO),
                "--pin-file", str(pin_file),
                "--stage", "action",
                "--version", "0.2.0",
                "--action-version", "2.1.0",
                "--tag-action",
                env=env,
            )
            self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
            origin_tags = subprocess.run(
                ["git", "tag", "--list"],
                cwd=origin,
                capture_output=True,
                text=True,
                check=True,
            ).stdout.splitlines()
            self.assertIn("v2.1.0", origin_tags)
            self.assertIn("v2", origin_tags)
            (create,) = self._gh_creates(tmp_path)
            self.assertEqual(create[:3], ["release", "create", "v2.1.0"])
            self.assertIn("--latest=true", create)


class HardeningPolishTests(unittest.TestCase):
    def test_resolve_plugins_equals_rejects_dash_prefixed_with_exit_1(self) -> None:
        proc = run_cli("--resolve-plugins=--all-features")
        self.assertEqual(proc.returncode, 1, proc.stderr)
        self.assertIn("invalid plugin name", proc.stderr)

    def test_sibling_modules_registered_in_sys_modules(self) -> None:
        self.assertIn("bytemark_check_release_tag", sys.modules)
        self.assertIn("bytemark_update_harness_pin", sys.modules)

    def test_workflow_hardening_guards(self) -> None:
        workflow = (ROOT / ".github" / "workflows" / "harness-release.yml").read_text(encoding="utf-8")
        self.assertIn('--resolve-plugins="$RELEASE_PLUGINS"', workflow)
        self.assertEqual(
            workflow.count('elif [[ "$NO_DEFAULT_FEATURES" != "false" ]]; then'),
            2,
            "both build steps must fail closed on invalid NO_DEFAULT_FEATURES",
        )


if __name__ == "__main__":
    unittest.main()
