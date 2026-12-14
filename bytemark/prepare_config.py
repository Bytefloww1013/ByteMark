"""Prepare an isolated ephemeral OpenCode HOME and config directory for a review run."""

from __future__ import annotations

import json
import os
import shutil
import tempfile
from collections.abc import Mapping
from pathlib import Path
from typing import Any

from bytemark import common, harness, post_review, sandbox

DENIED_BASH_PATTERNS: tuple[str, ...] = (
    "git push*",
    "git commit*",
    "gh pr merge*",
    "gh repo delete*",
    "rm -rf /*",
    "curl *",
    "wget *",
)
SCRUB_PLUGIN_FILENAME = "bytemark-scrub-env.js"
TRUSTED_DIFF_FILENAME = "trusted-review.diff"


def _normalize_root_for_link_check(path: str) -> str:
    """Strip trailing separators and trailing '/.' segments without resolving symlinks."""
    seps = os.sep + (os.altsep or "")
    cur = path
    while True:
        stripped = cur.rstrip(seps)
        if not stripped:
            return cur[:1] if cur else ""
        if stripped == ".":
            return "."
        if len(stripped) >= 2 and stripped[-1] == "." and stripped[-2] in seps:
            cur = stripped[:-1]
            continue
        return stripped


def _is_safe_skill_name(name: Any) -> bool:
    """Return True when name is a single relative path segment without traversal or separators."""
    if not isinstance(name, str) or not name or name in (".", ".."):
        return False
    if "/" in name or "\\" in name or "\x00" in name:
        return False
    if os.path.isabs(name) or os.path.dirname(name) != "" or os.path.basename(name) != name:
        return False
    return True


def _reject_symlink(path: str) -> None:
    """Reject a symbolic link path (including with trailing separators) before copying from it."""
    if not path:
        return
    check_path = _normalize_root_for_link_check(path)
    if check_path and os.path.islink(check_path):
        msg = f"Refusing symlinked skills, agents, or plugins path '{path}'."
        common.error(msg)
        raise ValueError(msg)


def _copy_tree(src: str, dst: str, *, skip_scans: bool = False) -> None:
    """Copy a directory tree preserving symlinks so the symlink check can reject them."""
    _reject_symlink(src)
    src_root = _normalize_root_for_link_check(src)
    ignore = shutil.ignore_patterns("scans") if skip_scans else None
    shutil.copytree(src_root, dst, symlinks=True, dirs_exist_ok=True, ignore=ignore)


def _contains_symlink(roots: list[str]) -> bool:
    """Return True if any entry under roots is a symbolic link."""
    for root in roots:
        check_root = _normalize_root_for_link_check(root)
        if check_root and os.path.islink(check_root):
            return True
        for dirpath, dirnames, filenames in os.walk(check_root, followlinks=False):
            for name in dirnames + filenames:
                if os.path.islink(os.path.join(dirpath, name)):
                    return True
    return False


def _native_hardening_permissions(
    skills_dir: str,
    *,
    allow_bash_commands: bool,
    allow_web_tools: bool,
) -> list[dict[str, str]]:
    """Build OpenCode v2 native permissions rules that enforce ByteMark's denies after custom rules."""
    rules: list[dict[str, str]] = [
        {"action": "edit", "resource": "*", "effect": "deny"},
        {"action": "write", "resource": "*", "effect": "deny"},
        {"action": "external_directory", "resource": "*", "effect": "deny"},
        {"action": "external_directory", "resource": f"{skills_dir}/**", "effect": "allow"},
        {"action": "question", "resource": "*", "effect": "deny"},
    ]
    if not allow_web_tools:
        rules.append({"action": "webfetch", "resource": "*", "effect": "deny"})
        rules.append({"action": "websearch", "resource": "*", "effect": "deny"})
    if allow_bash_commands:
        for pattern in DENIED_BASH_PATTERNS:
            rules.append({"action": "shell", "resource": pattern, "effect": "deny"})
    else:
        rules.append({"action": "shell", "resource": "*", "effect": "deny"})
    return rules


def prepare_isolated_home(
    action_path: str,
    route_file: str,
    isolated_home: str,
    extra_skills_dir: str = "",
    extra_agents_dir: str = "",
    custom_config_file: str = "",
    allow_bash_commands: bool = True,
    allow_web_tools: bool = False,
    shell_wrapper: str = "",
) -> str:
    """Build isolated OpenCode config, copy routed skills, agents, and plugins, and return opencode.json path."""
    if allow_web_tools:
        common.warn(
            "allow-web-tools is enabled; OpenCode may access external URLs via webfetch and websearch during review."
        )
    config_dir, skills_dir = populate_isolated_home(
        action_path, route_file, isolated_home, extra_skills_dir=extra_skills_dir, extra_agents_dir=extra_agents_dir
    )
    return write_opencode_config(
        config_dir,
        skills_dir,
        custom_config_file=custom_config_file,
        allow_bash_commands=allow_bash_commands,
        allow_web_tools=allow_web_tools,
        shell_wrapper=shell_wrapper,
    )


def populate_isolated_home(
    action_path: str,
    route_file: str,
    isolated_home: str,
    extra_skills_dir: str = "",
    extra_agents_dir: str = "",
) -> tuple[str, str]:
    """Create the isolated home and copy routed skills, agents, and plugins; return (config dir, skills dir)."""
    isolated_home_root = _normalize_root_for_link_check(isolated_home)
    if isolated_home_root and os.path.islink(isolated_home_root):
        msg = f"Isolated home path '{isolated_home}' is a symlink; refusing to proceed."
        common.error(msg)
        raise ValueError(msg)

    _reject_symlink(extra_skills_dir)
    _reject_symlink(extra_agents_dir)
    extra_skills_root = _normalize_root_for_link_check(extra_skills_dir) if extra_skills_dir else ""
    extra_agents_root = _normalize_root_for_link_check(extra_agents_dir) if extra_agents_dir else ""

    config_dir = os.path.join(isolated_home_root, ".config", "opencode")
    skills_dir = os.path.join(config_dir, "skills")
    agents_dir = os.path.join(config_dir, "agents")
    plugins_dir = os.path.join(config_dir, "plugins")

    for directory in (
        skills_dir,
        agents_dir,
        plugins_dir,
        os.path.join(isolated_home_root, ".local", "share", "opencode"),
        os.path.join(isolated_home_root, ".cache", "opencode"),
        os.path.join(isolated_home_root, ".local", "state", "opencode"),
    ):
        os.makedirs(directory, exist_ok=True)

    route = common.read_json_file(route_file)
    skills = route.get("skills") or []

    # Copy only routed skills so irrelevant skills are never loaded.
    for skill in skills:
        if not skill:
            continue
        if not _is_safe_skill_name(skill):
            msg = f"Invalid skill name '{skill}'; expected a single safe path segment."
            common.error(msg)
            raise ValueError(msg)
        bundled_src = os.path.join(action_path, "skills", skill)
        extra_src = os.path.join(extra_skills_root, skill) if extra_skills_root else ""
        _reject_symlink(bundled_src)
        _reject_symlink(extra_src)
        dest = os.path.join(skills_dir, skill)
        if os.path.isdir(bundled_src):
            _copy_tree(bundled_src, dest, skip_scans=True)
        elif extra_src and os.path.isdir(extra_src):
            _copy_tree(extra_src, dest, skip_scans=False)
        else:
            common.warn(f"Requested skill '{skill}' was not found in bundled or extra skills directories.")

    # Copy any additional skills supplied by the caller's extra-skills-dir.
    if extra_skills_root and os.path.isdir(extra_skills_root):
        for entry in sorted(os.listdir(extra_skills_root)):
            extra_skill_path = os.path.join(extra_skills_root, entry)
            _reject_symlink(extra_skill_path)
            if os.path.isdir(extra_skill_path) and os.path.isfile(os.path.join(extra_skill_path, "SKILL.md")):
                dest = os.path.join(skills_dir, entry)
                if not os.path.isdir(dest):
                    _copy_tree(extra_skill_path, dest, skip_scans=False)

    # Copy bundled agents, then overlay optional caller agents.
    bundled_agents = os.path.join(action_path, "agents")
    _reject_symlink(bundled_agents)
    if os.path.isdir(bundled_agents):
        _copy_tree(bundled_agents, agents_dir, skip_scans=False)
    if extra_agents_root and os.path.isdir(extra_agents_root):
        _copy_tree(extra_agents_root, agents_dir, skip_scans=False)

    # Copy bundled OpenCode plugins (for example the shell env scrubber).
    bundled_plugins = os.path.join(action_path, "opencode-plugins")
    scrub_plugin_src = os.path.join(bundled_plugins, SCRUB_PLUGIN_FILENAME)
    _reject_symlink(bundled_plugins)
    _reject_symlink(scrub_plugin_src)
    if os.path.isfile(scrub_plugin_src):
        shutil.copyfile(scrub_plugin_src, os.path.join(plugins_dir, SCRUB_PLUGIN_FILENAME))

    # Reject symlinks anywhere inside the isolated skills/agents/plugins trees.
    if _contains_symlink([skills_dir, agents_dir, plugins_dir]):
        msg = "Isolated skills, agents, or plugins directory contains symlinks; aborting."
        common.error(msg)
        raise ValueError(msg)
    return config_dir, skills_dir


def write_opencode_config(
    config_dir: str,
    skills_dir: str,
    *,
    custom_config_file: str = "",
    allow_bash_commands: bool = True,
    allow_web_tools: bool = False,
    shell_wrapper: str = "",
) -> str:
    """Write opencode.json with ByteMark's permissions and, in sandbox mode, the wrapper as OpenCode's shell."""
    bash_perm: Any
    if allow_bash_commands:
        bash_perm = {"*": "allow", **{pattern: "deny" for pattern in DENIED_BASH_PATTERNS}}
    else:
        bash_perm = "deny"

    base_permission: dict[str, Any] = {
        "edit": "deny",
        "write": "deny",
        "external_directory": {
            "*": "deny",
            f"{skills_dir}/**": "allow",
        },
        "question": "deny",
        "bash": bash_perm,
    }
    if not allow_web_tools:
        base_permission["webfetch"] = "deny"
        base_permission["websearch"] = "deny"

    base_config: dict[str, Any] = {
        "$schema": "https://opencode.ai/config.json",
        "skills": [skills_dir],
        "permission": base_permission,
    }

    final_config: dict[str, Any] = base_config
    if custom_config_file and os.path.isfile(custom_config_file):
        try:
            custom_data = common.read_json_file(custom_config_file)
        except (OSError, json.JSONDecodeError) as exc:
            msg = f"Failed to read custom OpenCode config '{custom_config_file}': {exc}"
            common.error(msg)
            raise ValueError(msg) from exc
        if isinstance(custom_data, dict):
            final_config = common.deep_merge(custom_data, base_config)
            custom_skills = custom_data.get("skills")
            merged_skills = list(custom_skills) if isinstance(custom_skills, list) else []
            merged_skills.extend(base_config["skills"])
            final_config["skills"] = sorted(set(merged_skills))
            custom_permissions = custom_data.get("permissions", [])
            if not isinstance(custom_permissions, list):
                msg = f"Custom OpenCode config '{custom_config_file}': 'permissions' must be a list of rules."
                common.error(msg)
                raise ValueError(msg)
            final_config["permissions"] = list(custom_permissions)

    # OpenCode evaluates legacy `permission`, then the `permissions` list, and the last matching rule wins.
    # Always end the list with ByteMark's denies, so no custom `permission` or `permissions` entry can reopen them.
    final_config["permissions"] = [
        *final_config.get("permissions", []),
        *_native_hardening_permissions(
            skills_dir,
            allow_bash_commands=allow_bash_commands,
            allow_web_tools=allow_web_tools,
        ),
    ]

    if shell_wrapper and allow_bash_commands:
        # Plugins from a custom config load beside ByteMark's and could set the shell back after its hook runs.
        for key in ("plugin", "plugins"):
            if key in final_config:
                common.warn(
                    f"Ignoring '{key}' from the custom OpenCode config while bash runs in the shell sandbox."
                )
                del final_config[key]
    if shell_wrapper:
        # Set after the custom merge, so a custom `shell` cannot replace the wrapper.
        final_config["shell"] = shell_wrapper

    cfg_path = str(Path(config_dir) / "opencode.json")
    common.write_json_file(cfg_path, final_config, compact=False)
    return cfg_path


def main(env: Mapping[str, str] | None = None) -> int:
    """CLI entry point for the prepare command."""
    source = os.environ if env is None else env
    action_path = common.env_str(source, "ACTION_PATH")
    route_file = common.env_str(source, "ROUTE_FILE")
    if not action_path:
        common.error("ACTION_PATH is required.")
        return 1
    if not route_file:
        common.error("ROUTE_FILE is required.")
        return 1

    base_tmp = common.env_str(source, "RUNNER_TEMP") or tempfile.gettempdir()
    iso_home = common.env_str(source, "ISOLATED_HOME") or tempfile.mkdtemp(prefix="opencode-home.", dir=base_tmp)
    extra_skills_dir = common.env_str(source, "EXTRA_SKILLS_DIR")
    extra_agents_dir = common.env_str(source, "EXTRA_AGENTS_DIR")
    custom_config_file = common.env_str(source, "CUSTOM_CONFIG_FILE")
    allow_bash = common.env_bool(source, "ALLOW_BASH", True)
    allow_unsandboxed = common.env_bool(source, "ALLOW_UNSANDBOXED_BASH", False)
    allow_web_tools = common.env_bool(source, "ALLOW_WEB_TOOLS", False)
    repo_root = common.env_str(source, "REPO_ROOT", ".")
    try:
        engine = harness.engine_from_env(source)
    except ValueError as exc:
        common.error(str(exc))
        return 1

    if allow_web_tools and engine != "harness":
        common.warn(
            "allow-web-tools is enabled; OpenCode may access external URLs via webfetch and websearch during review."
        )
    try:
        config_dir, skills_dir = populate_isolated_home(
            action_path,
            route_file,
            iso_home,
            extra_skills_dir=extra_skills_dir if engine != "harness" else "",
            extra_agents_dir=extra_agents_dir if engine != "harness" else "",
        )
        diff_file = _save_trusted_diff(route_file, repo_root, iso_home, source)
        mode, wrapper = sandbox.setup_shell(
            action_path,
            iso_home,
            skills_dir,
            os.path.abspath(repo_root),
            source,
            allow_bash=allow_bash,
            allow_unsandboxed=allow_unsandboxed,
            engine=engine,
        )
        if engine == "harness":
            cfg_path = ""
        else:
            if mode == sandbox.MODE_DENY:
                _share_patch_without_bash(diff_file, skills_dir)
            cfg_path = write_opencode_config(
                config_dir,
                skills_dir,
                custom_config_file=custom_config_file,
                allow_bash_commands=mode != sandbox.MODE_DENY,
                allow_web_tools=allow_web_tools,
                shell_wrapper=wrapper,
            )
    except json.JSONDecodeError as exc:
        common.error(f"Failed to parse route file '{route_file}': {exc}")
        return 1
    except ValueError:  # quiet-ok: prepare_isolated_home already emitted ::error::
        return 1
    except OSError as exc:
        common.error(f"Failed to prepare isolated OpenCode home: {exc}")
        return 1
    except sandbox.SandboxError as exc:
        common.error(f"Failed to set up the OpenCode shell: {exc}. OpenCode does not start without it.")
        return 1

    common.set_output("isolated-home", iso_home, env=source)
    common.set_output("config-file", cfg_path, env=source)
    common.set_output("shell-mode", mode, env=source)
    common.set_output("diff-file", diff_file, env=source)
    return 0


def _share_patch_without_bash(diff_file: str, skills_dir: str) -> None:
    """Give a review without bash the PR patch through the read tool, or warn that it has none."""
    patch, truncated = sandbox.share_review_patch(diff_file, skills_dir)
    if not patch:
        common.warn("Bash is denied and no PR patch was saved. The review must report that it lacks the diff.")
    elif truncated:
        common.warn(
            f"The PR patch is larger than {sandbox.REVIEW_PATCH_MAX_BYTES // 1024} KiB. "
            "The review without bash reads only its first part."
        )


def _save_trusted_diff(route_file: str, repo_root: str, isolated_home: str, env: Mapping[str, str]) -> str:
    """Save the inline-comment diff now, before any model shell runs; return its path or '' when it failed."""
    route = common.read_json_file(route_file)
    base_ref = str(route.get("base_ref") or "main")
    diff_path = os.path.join(isolated_home, TRUSTED_DIFF_FILENAME)
    return diff_path if post_review.precompute_diff(repo_root, base_ref, diff_path, env) else ""
