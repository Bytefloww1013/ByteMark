"""Prepare an isolated ephemeral OpenCode HOME and config directory for a review run."""

from __future__ import annotations

import json
import os
import shutil
import tempfile
from collections.abc import Mapping
from pathlib import Path
from typing import Any

from bytemark import common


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
        msg = f"Refusing symlinked skills or agents path '{path}'."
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


def prepare_isolated_home(
    action_path: str,
    route_file: str,
    isolated_home: str,
    extra_skills_dir: str = "",
    extra_agents_dir: str = "",
    custom_config_file: str = "",
    allow_bash_commands: bool = True,
) -> str:
    """Build isolated OpenCode config, copy routed skills and agents, and return opencode.json path."""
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

    for directory in (
        skills_dir,
        agents_dir,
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
                if not _is_safe_skill_name(entry):
                    msg = f"Invalid extra skill directory name '{entry}'; expected a single safe path segment."
                    common.error(msg)
                    raise ValueError(msg)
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

    # Reject symlinks anywhere inside the isolated skills/agents trees.
    if _contains_symlink([skills_dir, agents_dir]):
        msg = "Isolated skills or agents directory contains symlinks; aborting."
        common.error(msg)
        raise ValueError(msg)

    bash_perm: Any
    if allow_bash_commands:
        bash_perm = {
            "*": "allow",
            "git push*": "deny",
            "git commit*": "deny",
            "gh pr merge*": "deny",
            "gh repo delete*": "deny",
            "rm -rf /*": "deny",
            "curl *": "deny",
            "wget *": "deny",
        }
    else:
        bash_perm = "deny"

    base_config: dict[str, Any] = {
        "$schema": "https://opencode.ai/config.json",
        "skills": [skills_dir],
        "permission": {
            "edit": "deny",
            "write": "deny",
            "external_directory": {
                "*": "deny",
                f"{skills_dir}/**": "allow",
            },
            "bash": bash_perm,
        },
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

    try:
        cfg_path = prepare_isolated_home(
            action_path,
            route_file,
            iso_home,
            extra_skills_dir=extra_skills_dir,
            extra_agents_dir=extra_agents_dir,
            custom_config_file=custom_config_file,
            allow_bash_commands=allow_bash,
        )
    except json.JSONDecodeError as exc:
        common.error(f"Failed to parse route file '{route_file}': {exc}")
        return 1
    except ValueError:  # quiet-ok: prepare_isolated_home already emitted ::error::
        return 1
    except OSError as exc:
        common.error(f"Failed to prepare isolated OpenCode home: {exc}")
        return 1

    common.set_output("isolated-home", iso_home, env=source)
    common.set_output("config-file", cfg_path, env=source)
    return 0
