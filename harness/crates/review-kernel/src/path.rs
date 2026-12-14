//! POSIX component-by-component path resolution for checkout containment boundaries.
//!
//! Resolving a path one component at a time, following each symlink before applying any
//! following `..` component, matches how the file system resolves the path. Lexical
//! normalization instead applies `..` before symlinks and can hide a path inside a checkout.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::fs;
use std::path::{Component, Path, PathBuf};

/// Maximum number of symlinks followed during one path resolution.
pub const MAX_SYMLINK_HOPS: usize = 40;

/// How [`resolve_posix_path`] checks a path.
pub struct PathGuard<'a> {
    /// What the path is, for error messages, such as `operator rules path` or
    /// `the telemetry log path`.
    pub subject: &'a str,
    /// A directory every intermediate and final step must stay outside. It is canonicalized
    /// first, and a canonicalization failure fails closed.
    pub forbidden_dir: Option<&'a Path>,
    /// Whether a missing non-final component is allowed, for a path that will be created.
    pub allow_missing_parents: bool,
}

/// Resolves `path` in true POSIX component order, resolving each symlink before applying a
/// subsequent `..` component.
///
/// Every intermediate and final step is checked against `guard.forbidden_dir` when set,
/// including steps whose directory does not exist yet and the directory a symlink resolves to.
/// The final path is returned so the caller can open or inspect the exact path that was checked.
pub fn resolve_posix_path(path: &Path, guard: &PathGuard<'_>) -> Result<PathBuf, String> {
    let canon_forbidden = match guard.forbidden_dir {
        Some(dir) => Some(fs::canonicalize(dir).map_err(|e| {
            format!(
                "cannot resolve repository checkout `{}`: {e}",
                dir.display()
            )
        })?),
        None => None,
    };

    let abs_raw = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .map_err(|e| format!("cannot read current directory: {e}"))?
    };

    enum Step {
        Root(OsString),
        Parent,
        Normal(OsString),
    }

    let push_front = |queue: &mut VecDeque<Step>, path: &Path| {
        let steps: Vec<Step> = path
            .components()
            .filter_map(|c| match c {
                Component::Prefix(p) => Some(Step::Root(p.as_os_str().to_os_string())),
                Component::RootDir => Some(Step::Root(c.as_os_str().to_os_string())),
                Component::CurDir => None,
                Component::ParentDir => Some(Step::Parent),
                Component::Normal(n) => Some(Step::Normal(n.to_os_string())),
            })
            .collect();
        for step in steps.into_iter().rev() {
            queue.push_front(step);
        }
    };

    let mut queue = VecDeque::new();
    push_front(&mut queue, &abs_raw);
    let mut cur = PathBuf::new();
    let mut hops = 0usize;

    let check_forbidden = |cur: &Path| -> Result<(), String> {
        if let Some(canon) = canon_forbidden.as_ref()
            && (cur == canon || cur.starts_with(canon))
        {
            return Err(format!(
                "{} `{}` resolves inside the reviewed repository checkout",
                guard.subject,
                path.display()
            ));
        }
        Ok(())
    };

    while let Some(step) = queue.pop_front() {
        match step {
            Step::Root(root) => {
                cur.push(root);
                check_forbidden(&cur)?;
            }
            Step::Parent => {
                cur.pop();
                check_forbidden(&cur)?;
            }
            Step::Normal(seg) => {
                cur.push(&seg);
                check_forbidden(&cur)?;

                let is_final = queue.is_empty();
                match fs::symlink_metadata(&cur) {
                    Ok(meta) if meta.file_type().is_symlink() => {
                        if is_final {
                            return Err(format!(
                                "refusing to follow symlink at {} `{}`",
                                guard.subject,
                                path.display()
                            ));
                        }
                        hops += 1;
                        if hops > MAX_SYMLINK_HOPS {
                            return Err(format!(
                                "{} `{}` exceeded symlink hop limit",
                                guard.subject,
                                path.display()
                            ));
                        }
                        let target = fs::read_link(&cur).map_err(|e| {
                            format!(
                                "cannot read symlink in {} `{}`: {e}",
                                guard.subject,
                                path.display()
                            )
                        })?;
                        if target.is_absolute() {
                            cur.clear();
                        } else {
                            cur.pop();
                        }
                        push_front(&mut queue, &target);
                    }
                    Ok(meta) if !is_final && !meta.is_dir() => {
                        return Err(format!(
                            "{} `{}` traverses non-directory component `{}`",
                            guard.subject,
                            path.display(),
                            cur.display()
                        ));
                    }
                    Ok(_) => {}
                    Err(_) if is_final => {
                        // Let the caller report a missing final file in its own terms.
                    }
                    Err(e)
                        if guard.allow_missing_parents
                            && e.kind() == std::io::ErrorKind::NotFound =>
                    {
                        // A path that will be created has no directory here yet. Keep walking
                        // lexically, still checking every step against the checkout, and resume
                        // inspecting the file system once `..` returns to an existing directory.
                    }
                    Err(e) => {
                        return Err(format!(
                            "cannot inspect {} `{}`: {}",
                            guard.subject,
                            path.display(),
                            e.kind()
                        ));
                    }
                }
            }
        }
    }

    check_forbidden(&cur)?;
    Ok(cur)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use super::*;

    fn guard(checked_out: &Path) -> PathGuard<'_> {
        PathGuard {
            subject: "test path",
            forbidden_dir: Some(checked_out),
            allow_missing_parents: true,
        }
    }

    #[test]
    fn resolves_symlinks_before_parent_components_and_rejects_the_checkout() {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let repo = root.join("repo");
        fs::create_dir_all(&repo).unwrap();
        let outside = root.join("outside");
        fs::create_dir_all(outside.join("deep")).unwrap();

        // Lexically this removes the symlink and stays outside, but POSIX resolves the symlink
        // first and then enters the checkout.
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let into_repo = root.join("into-repo");
            symlink(&repo, &into_repo).unwrap();
            let err = resolve_posix_path(&into_repo.join("new_sub/../escape.jsonl"), &guard(&repo))
                .unwrap_err();
            assert!(
                err.contains("resolves inside the reviewed repository checkout"),
                "{err}"
            );

            let into_outside = root.join("into-outside");
            symlink(outside.join("deep"), &into_outside).unwrap();
            let err = resolve_posix_path(
                &into_outside.join("../../repo/new_sub/../escape.jsonl"),
                &guard(&repo),
            )
            .unwrap_err();
            assert!(
                err.contains("resolves inside the reviewed repository checkout"),
                "{err}"
            );
        }

        let benign = outside.join("new_sub/../trace.jsonl");
        let resolved = resolve_posix_path(&benign, &guard(&repo)).unwrap();
        assert_eq!(resolved, outside.join("trace.jsonl"));
    }

    #[test]
    fn fails_closed_when_the_checkout_cannot_be_canonicalized() {
        let temp = tempfile::tempdir().unwrap();
        let missing = temp.path().join("missing-repo");
        let path = temp.path().join("trace.jsonl");
        let err = resolve_posix_path(&path, &guard(&missing)).unwrap_err();
        assert!(err.contains("cannot resolve repository checkout"), "{err}");
    }
}
