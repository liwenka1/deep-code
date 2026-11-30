//! Directory handles for host-side I/O into model-writable workspaces.
//! Once opened, every lookup is relative to a handle, never a checked path
//! that can be redirected between validation and use.

use cap_fs_ext::{DirExt, MetadataExt};
use cap_std::fs::{Dir, DirBuilder};
use std::io;
use std::path::{Component, Path, PathBuf};

/// Open an already approved canonical path without following any component.
pub(crate) fn open_canonical(path: &Path) -> io::Result<Dir> {
    if !path.is_absolute() {
        return Err(io::Error::other(
            "workspace path must be absolute and canonical",
        ));
    }
    let mut root = PathBuf::new();
    let mut names = Vec::new();
    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => root.push(component.as_os_str()),
            Component::Normal(name) => names.push(name),
            _ => return Err(io::Error::other("workspace path must be canonical")),
        }
    }
    let mut directory = Dir::open_ambient_dir(root, cap_std::ambient_authority())?;
    for name in names {
        directory = directory.open_dir_nofollow(name)?;
    }
    Ok(directory)
}

/// Compare the objects held open by two directory handles across renames.
pub(crate) fn same_directory(left: &Dir, right: &Dir) -> io::Result<bool> {
    let left = left.dir_metadata()?;
    let right = right.dir_metadata()?;
    Ok(same_file(&left, &right))
}

/// Reopen a descendant of a pinned root without retaining a handle per ancestor.
pub(crate) fn open_relative(root: &Dir, path: &Path) -> io::Result<Dir> {
    let mut dir = root.try_clone()?;
    for component in path.components() {
        let Component::Normal(name) = component else {
            return Err(io::Error::other("expected a relative directory component"));
        };
        dir = dir.open_dir_nofollow(name)?;
    }
    Ok(dir)
}

pub(crate) fn same_file(left: &cap_std::fs::Metadata, right: &cap_std::fs::Metadata) -> bool {
    (left.dev(), left.ino()) == (right.dev(), right.ino())
}

/// Both an exhausted volume and an exhausted user quota can be recovered by
/// unlinking already-retired data without allocating any more storage.
pub(crate) fn allocation_failed(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
    )
}

/// Select a bounded page in cyclic filename order. The cursor is a scheduling
/// hint, so an interrupted write is harmless. No cursor is needed for one page.
pub(crate) fn rotating_names(
    dir: &Dir,
    cursor_file: &str,
    limit: usize,
    mut eligible: impl FnMut(&cap_std::fs::DirEntry, &str) -> io::Result<bool>,
) -> io::Result<Vec<String>> {
    use cap_fs_ext::{FollowSymlinks, OpenOptionsFollowExt};
    use cap_std::fs::OpenOptions;
    use std::collections::BTreeSet;
    use std::io::{Read, Write};
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NONBLOCK);
    }
    let mut cursor = String::new();
    if let Ok(file) = dir.open_with(cursor_file, &options)
        && file.metadata().is_ok_and(|m| m.is_file() && m.len() <= 255)
    {
        let _ = file.take(255).read_to_string(&mut cursor);
    }
    let mut page = BTreeSet::new();
    let mut more = false;
    for entry in dir.entries()? {
        let entry = entry?;
        let name = entry.file_name();
        if let Some(name) = name.to_str()
            && eligible(&entry, name)?
        {
            page.insert((name <= cursor.as_str(), name.to_owned()));
            if page.len() > limit {
                page.pop_last();
                more = true;
            }
        }
    }
    if more && let Some((_, last)) = page.last() {
        options.write(true).create(true);
        if let Ok(mut file) = dir.open_with(cursor_file, &options)
            && file.metadata().is_ok_and(|m| m.is_file() && m.nlink() == 1)
        {
            let _ = file
                .write_all(last.as_bytes())
                .and_then(|()| file.set_len(last.len() as u64));
        }
    }
    Ok(page.into_iter().map(|(_, name)| name).collect())
}

/// Whether `error` is the kernel refusing to follow a symlink under a
/// no-follow open or stat.
///
/// `ELOOP` is the documented one; macOS has historically reported `EMLINK`
/// for some of these, and the message it maps to is the same either way.
pub(crate) fn is_symlink_refusal(error: &std::io::Error) -> bool {
    #[cfg(unix)]
    {
        matches!(error.raw_os_error(), Some(libc::ELOOP) | Some(libc::EMLINK))
    }
    #[cfg(not(unix))]
    {
        let _ = error;
        false
    }
}

/// Check inherited primary roots before loading config, stopping a runtime or
/// opening session storage at a path that may no longer name the approved root.
pub fn validate_pinned_workspace(path: &Path) -> io::Result<()> {
    open_canonical(path).map(|_| ()).map_err(|error| {
        io::Error::other(format!(
            "workspace {} is no longer its approved directory: {error}",
            path.display()
        ))
    })
}

pub(crate) fn owned_child(parent: &Dir, name: &str) -> io::Result<Dir> {
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = DirBuilder::new();
    #[cfg(unix)]
    {
        use cap_std::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    match parent.create_dir_with(name, &builder) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    parent.open_dir_nofollow(name)
}
