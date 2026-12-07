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
        cancel: &CancellationToken,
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
    // storage before making the restored workspace available.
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
}

impl CheckpointStore {
    pub(crate) fn copy_for_fork(
        &self,
        id: &CheckpointId,
        destination: &Path,
        cancel: &CancellationToken,
    ) -> Result<(), ToolError> {
        validate_checkpoint_id(id)?;
        let checkpoint = OpenCheckpoint::open(self.open_storage()?, id, cancel)?;
        let target = crate::pinned_dir::open_canonical(destination)
            .map_err(|error| checkpoint_error("open restored workspace", error))?;
        let copy = WorkspaceCopy {
            cancel,
            #[cfg(unix)]
            symlink_roots: (&self.workspace, destination),
        };
        copy.directory(&checkpoint.source, &target)
            .map_err(|error| checkpoint_error("copy selected checkpoint", error))?;
        checkpoint.verify_publication(id)
    }
}

struct WorkspaceCopy<'a> {
    cancel: &'a CancellationToken,
    #[cfg(unix)]
    symlink_roots: (&'a Path, &'a Path),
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
                    || should_skip(&relative, kind.is_dir())
                {
                    continue;
                }
                if kind.is_dir() {
                    target.create_dir(&name)?;
                    pending.push(relative);
                } else if kind.is_file() {
                    self.file(&source, &target, Path::new(&name), &mut buffer)?;
                } else {
                    #[cfg(unix)]
                    if kind.is_symlink() {
                        let link = source.read_link_contents(&name)?;
                        let (original, restored) = self.symlink_roots;
                        let link = link
                            .strip_prefix(original)
                            .map(|suffix| restored.join(suffix))
                            .unwrap_or(link);
                        target.symlink_contents(link, &name)?;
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
            symlink_roots: (src.path(), dst.path()),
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
