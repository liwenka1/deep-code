use std::path::{Component, Path, PathBuf};

/// Keep a project's internal links attached to its copy, including links
/// created through a different spelling of the workspace directory.
pub(super) fn rebase(
    workspace: &Path,
    destination: &Path,
    entry: &Path,
    target: PathBuf,
) -> PathBuf {
    let parent = entry.parent().unwrap_or(Path::new(""));
    if target.is_relative() && !leaves_workspace(parent, &target) {
        return target;
    }
    let absolute = workspace.join(parent).join(&target);
    let Some(suffix) = workspace_suffix(workspace, &absolute) else {
        return target;
    };
    if target.is_absolute() {
        return destination.join(suffix);
    }
    // A relative link that left the root and came back through its old name
    // needs to point back inside the new tree without depending on that name.
    let mut relative: PathBuf = parent.components().map(|_| "..").collect();
    relative.extend(suffix.components());
    if relative.as_os_str().is_empty() {
        relative.push(".");
    }
    relative
}

fn leaves_workspace(parent: &Path, target: &Path) -> bool {
    let mut depth = parent.components().count();
    for part in target.components() {
        match part {
            Component::ParentDir if depth == 0 => return true,
            Component::ParentDir => depth -= 1,
            Component::Normal(_) => depth += 1,
            _ => {}
        }
    }
    false
}

fn workspace_suffix(workspace: &Path, absolute: &Path) -> Option<PathBuf> {
    // Resolve through the last '..' using filesystem semantics. Once a prefix
    // reaches the workspace, preserve the remaining names, even a dangling
    // target or another symlink inside the captured tree.
    let start = absolute.ancestors().find(|path| path.ends_with(".."));
    if start.is_none()
        && let Ok(suffix) = absolute.strip_prefix(workspace)
    {
        return Some(suffix.to_owned());
    }
    let mut prefix = start.unwrap_or(Path::new("/")).to_owned();
    let mut tail = absolute.strip_prefix(&prefix).ok()?.components();
    loop {
        let resolved = crate::canonicalize(&prefix).ok()?;
        if let Ok(suffix) = resolved.strip_prefix(workspace) {
            let mut suffix = suffix.to_owned();
            suffix.extend(tail);
            return Some(suffix);
        }
        prefix.push(tail.next()?);
    }
}
