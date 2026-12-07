use std::io;
#[cfg(not(windows))]
use std::io::{Read, Write};

use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::fs::OpenOptions;

use super::*;

pub(super) struct OpenCheckpoint {
    pub(super) source: Dir,
    storage: Dir,
    lock: Option<StoreLock>,
}

impl OpenCheckpoint {
    pub(super) fn open(
        storage: Dir,
        id: &CheckpointId,
        cancel: Option<&CancellationToken>,
    ) -> Result<Self, ToolError> {
        let lock = StoreLock::shared_checkpoint(&storage, cancel)
            .map_err(|error| ToolError::exec_failed("checkpoint", error.to_string()))?;
        let source = storage
            .open_dir_nofollow(id.storage_name())
            .map_err(|error| checkpoint_error("open selected checkpoint", error))?;
        Ok(Self {
            source,
            storage,
            lock,
        })
    }

    // With legacy, lockless storage, retirement can only remove contents
    // after renaming the published ID. Validate after copying into private
    // storage and before exposing the copy or clearing a live workspace.
    pub(super) fn verify_publication(&self, id: &CheckpointId) -> Result<(), ToolError> {
        if self.lock.is_none() {
            let present = self
                .storage
                .open_dir_nofollow(id.storage_name())
                .and_then(|dir| crate::pinned_dir::same_directory(&dir, &self.source))
                .map_err(|error| checkpoint_error("verify selected checkpoint", error))?;
            let still_lockless = self
                .storage
                .symlink_metadata(".store.lock")
                .is_err_and(|error| error.kind() == io::ErrorKind::NotFound);
            if !present || !still_lockless {
                return Err(ToolError::exec_failed(
                    "checkpoint",
                    "selected checkpoint changed during copy",
                ));
            }
        }
        Ok(())
    }

    pub(super) fn stable_source(
        &self,
        id: &CheckpointId,
        workspace: &Path,
    ) -> Result<Option<(Dir, tempfile::TempDir)>, ToolError> {
        if self.lock.is_some() {
            return Ok(None);
        }
        // Prefer system temp. A workspace containing system temp must keep
        // the private copy under its excluded state directory during clear.
        let temp_root = std::env::temp_dir()
            .canonicalize()
            .map_err(|e| checkpoint_error("locate restore staging", e))?;
        let parent = if temp_root.starts_with(workspace) {
            workspace.join(".deep-code")
        } else {
            temp_root
        };
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut builder = tempfile::Builder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(std::fs::Permissions::from_mode(0o700));
        }
        let temp = builder
            .tempdir_in(parent)
            .map_err(|e| checkpoint_error("stage legacy checkpoint", e))?;
        let copy = crate::pinned_dir::open_canonical(temp.path())
            .map_err(|e| checkpoint_error("open restore staging", e))?;
        copy_in_place(&self.source, &copy)
            .map_err(|e| checkpoint_error("stage legacy checkpoint", e))?;
        self.verify_publication(id)?;
        Ok(Some((copy, temp)))
    }
}

impl CheckpointStore {
    pub(crate) fn copy_for_fork(
        &self,
        id: &CheckpointId,
        destination: &Path,
        cancel: &CancellationToken,
    ) -> Result<(), ToolError> {
        validate_checkpoint_id(id)?;
        let checkpoint = OpenCheckpoint::open(self.open_storage()?, id, Some(cancel))?;
        let target = crate::pinned_dir::open_canonical(destination)
            .map_err(|error| checkpoint_error("open restored workspace", error))?;
        let copy = WorkspaceCopy {
            cancel,
            fork: Some((&self.workspace, destination)),
        };
        copy.directory(&checkpoint.source, &target)
            .map_err(|error| checkpoint_error("copy selected checkpoint", error))?;
        checkpoint.verify_publication(id)
    }
}

pub(super) fn copy_in_place(source: &Dir, target: &Dir) -> io::Result<()> {
    WorkspaceCopy {
        cancel: &CancellationToken::new(),
        fork: None,
    }
    .directory(source, target)
}

struct WorkspaceCopy<'a> {
    cancel: &'a CancellationToken,
    fork: Option<(&'a Path, &'a Path)>,
}

impl WorkspaceCopy<'_> {
    fn check_cancelled(&self) -> io::Result<()> {
        if self.cancel.is_cancelled() {
            Err(io::Error::other("workspace copy cancelled"))
        } else {
            Ok(())
        }
    }

    fn directory(&self, source_root: &Dir, target_root: &Dir) -> io::Result<()> {
        let mut pending = vec![PathBuf::new()];
        let mut buffer = [0; 64 * 1024];
        while let Some(relative) = pending.pop() {
            self.check_cancelled()?;
            let source = crate::pinned_dir::open_relative(source_root, &relative)?;
            let target = crate::pinned_dir::open_relative(target_root, &relative)?;
            for entry in source.entries()? {
                self.check_cancelled()?;
                let entry = entry?;
                let name = entry.file_name();
                let relative = relative.join(&name);
                let kind = entry.file_type()?;
                if restore_reserved(&source, &name)?
                    || restore_reserved(&target, &name)?
                    || (self.fork.is_some() && should_skip(&relative, kind.is_dir()))
                {
                    continue;
                }
                if self.fork.is_none()
                    && let Ok(meta) = target.symlink_metadata(&name)
                {
                    if kind.is_dir() && meta.is_dir() {
                        // Clear intentionally left this ancestor in place. Opening
                        // it for replay requires no write access to its parent.
                        pending.push(relative);
                        continue;
                    }
                    if !meta.is_dir() && !meta.is_file() {
                        return Err(io::Error::other(format!(
                            "{} is not a plain file or directory; refusing to write through it",
                            relative.display()
                        )));
                    }
                }
                if kind.is_dir() {
                    match target.create_dir(&name) {
                        Err(error)
                            if self.fork.is_none()
                                && error.kind() == io::ErrorKind::AlreadyExists => {}
                        result => result?,
                    }
                    pending.push(relative);
                } else if kind.is_file() {
                    self.file(&source, &target, Path::new(&name), &mut buffer)?;
                } else {
                    #[cfg(unix)]
                    if kind.is_symlink() {
                        let link = source.read_link_contents(&name)?;
                        let link = match self.fork {
                            Some((old, new)) => link
                                .strip_prefix(old)
                                .map_or_else(|_| link.clone(), |path| new.join(path)),
                            None => link,
                        };
                        target.symlink_contents(link, &name)?;
                        continue;
                    }
                    if self.fork.is_none() {
                        continue;
                    }
                    return Err(io::Error::other(format!(
                        "unsupported entry in checkpoint: {}",
                        relative.display()
                    )));
                }
            }
        }
        Ok(())
    }

    fn file(&self, source: &Dir, target: &Dir, name: &Path, buffer: &mut [u8]) -> io::Result<()> {
        let mut read = OpenOptions::new();
        read.read(true).follow(FollowSymlinks::No);
        #[cfg(unix)]
        {
            use cap_std::fs::OpenOptionsExt;
            read.custom_flags(libc::O_NONBLOCK);
        }
        #[cfg(windows)]
        {
            use cap_std::fs::OpenOptionsExt;
            use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
            read.share_mode(FILE_SHARE_READ);
        }
        let input = retry_sharing_violation(|| source.open_with(name, &read))?;
        let metadata = input.metadata()?;
        if !metadata.is_file() {
            return Err(io::Error::other("checkpoint file changed while copying"));
        }
        #[cfg(windows)]
        {
            // CopyFileEx supplies its own buffer and copies every named stream.
            let _ = buffer;
            copy_windows_file(&input.into_std(), target, name, self.cancel)
        }
        #[cfg(not(windows))]
        {
            let mut input = input;
            #[cfg(target_os = "macos")]
            if !self.cancel.is_cancelled() && cow::clone_into(&input, target, name) {
                return Ok(());
            }
            let mut create = OpenOptions::new();
            create.write(true).create_new(true);
            #[cfg(unix)]
            {
                use cap_std::fs::{OpenOptionsExt, PermissionsExt};
                create.mode(metadata.permissions().mode() & 0o600);
            }
            let mut output = retry_sharing_violation(|| target.open_with(name, &create))?;
            #[cfg(target_os = "linux")]
            if self.fork.is_none() && cow::clone_content(&input, &output) {
                return output.set_permissions(metadata.permissions());
            }
            loop {
                self.check_cancelled()?;
                let length = input.read(buffer)?;
                if length == 0 {
                    break;
                }
                output.write_all(&buffer[..length])?;
            }
            #[cfg(target_os = "macos")]
            {
                cow::copy_metadata(&input, &output)
            }
            #[cfg(not(target_os = "macos"))]
            output.set_permissions(metadata.permissions())
        }
    }
}

/// CopyFile preserves NTFS named streams. The input and destination directory
/// stay open without delete sharing, and an existing destination is refused.
#[cfg(windows)]
fn copy_windows_file(
    input: &std::fs::File,
    target: &Dir,
    name: &Path,
    cancel: &CancellationToken,
) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::{
        Foundation::HANDLE,
        Storage::FileSystem::CopyFileExW,
        System::WindowsProgramming::{
            COPY_FILE_FAIL_IF_EXISTS, PROGRESS_CANCEL, PROGRESS_CONTINUE,
        },
    };

    unsafe extern "system" fn progress(
        _: i64,
        _: i64,
        _: i64,
        _: i64,
        _: u32,
        _: u32,
        _: HANDLE,
        _: HANDLE,
        data: *const std::ffi::c_void,
    ) -> u32 {
        // CopyFileEx calls back synchronously with our borrowed token.
        if unsafe { &*data.cast::<CancellationToken>() }.is_cancelled() {
            PROGRESS_CANCEL
        } else {
            PROGRESS_CONTINUE
        }
    }

    let source = winx::file::get_file_path(input)?;
    let destination = winx::file::get_file_path(&target.try_clone()?.into_std_file())?.join(name);
    let wide = |path: &Path| {
        path.as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect::<Vec<_>>()
    };
    let source = wide(&source);
    let destination = wide(&destination);
    retry_sharing_violation(|| {
        // Both paths are NUL-terminated and live for the call.
        if unsafe {
            CopyFileExW(
                source.as_ptr(),
                destination.as_ptr(),
                Some(progress),
                std::ptr::from_ref(cancel).cast(),
                std::ptr::null_mut(),
                COPY_FILE_FAIL_IF_EXISTS,
            )
        } != 0
        {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn partial_copy_has_private_permissions_from_creation() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        let name = Path::new("secret");
        std::fs::write(src.path().join(name), "data").unwrap();
        std::fs::set_permissions(
            src.path().join(name),
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap();
        let cancel = CancellationToken::new();
        cancel.cancel();
        let copy = WorkspaceCopy {
            cancel: &cancel,
            fork: Some((src.path(), dst.path())),
        };
        let source =
            crate::pinned_dir::open_canonical(&src.path().canonicalize().unwrap()).unwrap();
        let destination =
            crate::pinned_dir::open_canonical(&dst.path().canonicalize().unwrap()).unwrap();
        assert!(
            copy.file(&source, &destination, name, &mut [0; 64])
                .is_err()
        );
        assert_eq!(
            std::fs::metadata(dst.path().join(name))
                .unwrap()
                .permissions()
                .mode()
                & 0o077,
            0
        );
    }
}
