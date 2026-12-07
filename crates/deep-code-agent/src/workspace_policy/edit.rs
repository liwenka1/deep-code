use std::fs::File;
use std::io::{self, Write};
use std::path::Path;

use super::{OpenOptions, SafePath, hash_reader};
use cap_fs_ext::{FollowSymlinks, OpenOptionsFollowExt, OpenOptionsSyncExt};

impl SafePath {
    pub(crate) fn replace(&self, content: &[u8], expected: Option<&str>) -> io::Result<()> {
        self.stage_edit(expected, |file| file.write_all(content))
    }

    fn stage_edit(
        &self,
        expected: Option<&str>,
        write: impl FnOnce(&mut File) -> io::Result<()>,
    ) -> io::Result<()> {
        let name = format!(".deep-code-edit-{}.tmp", uuid::Uuid::new_v4());
        let temporary = Path::new(&name);
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        if expected.is_some() {
            use cap_std::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut staged = self.parent.open_with(temporary, &options)?.into_std();
        let result = (|| {
            write(&mut staged)?;
            // Recheck the current target after staging. Holding its lock through
            // publication serializes competing edits based on the same bytes.
            let original = if let Some(digest) = expected {
                let mut options = OpenOptions::new();
                options
                    .read(true)
                    .write(true)
                    .follow(FollowSymlinks::No)
                    .nonblock(true);
                let target = self.parent.open_with(&self.leaf, &options)?;
                let metadata = target.metadata()?;
                let mut target = target.into_std();
                target.try_lock().map_err(io::Error::from)?;
                if !metadata.is_file()
                    || hash_reader(&mut target, || false)? != digest
                    || !crate::pinned_dir::same_file(&metadata, &self.no_follow_metadata()?)
                {
                    return Err(io::Error::other(
                        "file changed since observation; read_file again and reconcile the current contents",
                    ));
                }
                #[cfg(unix)]
                preserve_metadata(&target, &staged)?;
                Some((target, metadata))
            } else {
                None
            };
            staged.sync_all()?;
            let same = crate::pinned_dir::same_file;
            if !same(
                &cap_std::fs::Metadata::from_file(&staged)?,
                &self.parent.symlink_metadata(temporary)?,
            ) {
                return Err(io::Error::other(
                    "staged edit was replaced before publication",
                ));
            }
            if let Some((_, metadata)) = &original
                && !same(metadata, &self.no_follow_metadata()?)
            {
                return Err(io::Error::other("destination replaced before publication"));
            }
            drop(staged);
            self.publish_edit(temporary, original.is_some())
        })();
        // rename consumes this name. A failed write or a link-based publication
        // leaves only the private staging file to clean up.
        let _ = self.parent.remove_file(temporary);
        result
    }

    #[cfg(not(windows))]
    fn publish_edit(&self, temporary: &Path, existing: bool) -> io::Result<()> {
        if existing {
            return self.parent.rename(temporary, &self.parent, &self.leaf);
        }
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        match rustix::fs::renameat_with(
            &self.parent,
            temporary,
            &self.parent,
            &self.leaf,
            rustix::fs::RenameFlags::NOREPLACE,
        ) {
            Ok(()) => return Ok(()),
            Err(
                rustix::io::Errno::NOSYS | rustix::io::Errno::NOTSUP | rustix::io::Errno::INVAL,
            ) => {}
            Err(error) => return Err(error.into()),
        }
        self.parent.hard_link(temporary, &self.parent, &self.leaf)
    }

    #[cfg(windows)]
    fn publish_edit(&self, temporary: &Path, existing: bool) -> io::Result<()> {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{MoveFileExW, ReplaceFileW};
        let parent = winx::file::get_file_path(&self.parent.try_clone()?.into_std_file())?;
        let wide = |path: &Path| {
            parent
                .join(path)
                .as_os_str()
                .encode_wide()
                .chain(Some(0))
                .collect::<Vec<_>>()
        };
        let source = wide(temporary);
        let dest = wide(self.leaf.as_ref());
        // The directory is pinned and both names are single components.
        // ReplaceFile retains the original ACL and named streams.
        let ok = unsafe {
            if existing {
                ReplaceFileW(
                    dest.as_ptr(),
                    source.as_ptr(),
                    std::ptr::null(),
                    0,
                    std::ptr::null(),
                    std::ptr::null(),
                )
            } else {
                MoveFileExW(source.as_ptr(), dest.as_ptr(), 0)
            }
        };
        if ok == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}

#[cfg(unix)]
fn preserve_metadata(source: &File, dest: &File) -> io::Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt, fchown};
    let metadata = source.metadata()?;
    let staged = dest.metadata()?;
    if (metadata.uid(), metadata.gid()) != (staged.uid(), staged.gid()) {
        fchown(dest, Some(metadata.uid()), Some(metadata.gid()))?;
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        // Copy ACLs and extended attributes without copying the old data.
        if unsafe {
            libc::fcopyfile(
                source.as_raw_fd(),
                dest.as_raw_fd(),
                std::ptr::null_mut(),
                libc::COPYFILE_ACL | libc::COPYFILE_XATTR,
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    #[cfg(target_os = "linux")]
    {
        use rustix::fs::{
            XattrFlags, fgetxattr, fgetxattr_query, flistxattr, flistxattr_query, fsetxattr,
        };
        let size = match flistxattr_query(source) {
            Ok(size) => size,
            Err(rustix::io::Errno::NOTSUP) => 0,
            Err(error) => return Err(error.into()),
        };
        if size > 0 {
            let mut names = vec![0; size];
            let n = flistxattr(source, &mut names[..])?;
            for name in names[..n].split_inclusive(|&c| c == 0) {
                let name = std::ffi::CStr::from_bytes_with_nul(name).map_err(io::Error::other)?;
                // A normal write clears file capabilities. SELinux labels can
                // already match; avoid asking for privileges just to restamp one.
                if name.to_bytes() == b"security.capability" {
                    continue;
                }
                let mut value = vec![0; fgetxattr_query(source, name)?.max(1)];
                let n = fgetxattr(source, name, &mut value[..])?;
                let mut previous = vec![0; n.max(1)];
                if fgetxattr(dest, name, &mut previous[..])
                    .is_ok_and(|m| m == n && previous[..m] == value[..n])
                {
                    continue;
                }
                fsetxattr(dest, name, &value[..n], XattrFlags::empty())?;
            }
        }
    }
    dest.set_permissions(std::fs::Permissions::from_mode(metadata.mode() & 0o777))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace_policy::WorkspacePolicy;
    #[test]
    fn a_failed_staged_write_preserves_the_destination_or_its_absence() {
        let dir = tempfile::tempdir().unwrap();
        let policy = WorkspacePolicy::new(dir.path()).unwrap();
        let path = dir.path().join("source");
        let safe = policy.prepare_write_target("source", "write_file").unwrap();
        let digest = crate::workspace_policy::content_hash(b"original");
        for existing in [false, true] {
            if existing {
                std::fs::write(&path, b"original").unwrap();
            }
            let result = safe.stage_edit(existing.then_some(digest.as_str()), |file| {
                file.write_all(b"partial")?;
                Err(io::Error::other("simulated short write"))
            });
            assert!(result.is_err());
            assert_eq!(
                std::fs::read(&path).ok(),
                existing.then(|| b"original".to_vec())
            );
            assert_eq!(
                std::fs::read_dir(dir.path()).unwrap().count(),
                usize::from(existing)
            );
        }
        let result = safe.stage_edit(Some(&digest), |file| {
            file.write_all(b"ours")?;
            std::fs::write(&path, b"external edit")
        });
        assert!(result.is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"external edit");
        assert!(safe.replace(b"new file", None).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"external edit");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o751)).unwrap();
            safe.replace(
                b"complete",
                Some(&crate::workspace_policy::content_hash(b"external edit")),
            )
            .unwrap();
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o751
            );
        }
    }
}
