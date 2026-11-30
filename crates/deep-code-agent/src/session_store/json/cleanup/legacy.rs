//! Convert an original, unpaged receipt outside the store locks. Verify the
//! exact canonical array into an anonymous spool before signing any new pages.

use super::*;
use std::io::{BufReader, Seek, SeekFrom};

pub(super) fn repaginate(
    store: &JsonSessionStore,
    dir: &Dir,
    name: &str,
) -> Result<(), SessionStoreError> {
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let mut input = match dir.open_with(name, &options) {
        Ok(file) => file.into_std(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(store_io(e)),
    };
    let meta = cap_std::fs::Metadata::from_file(&input).map_err(store_io)?;
    use cap_fs_ext::MetadataExt;
    if !meta.is_file() || meta.nlink() != 1 {
        return Err(store_io(io::Error::other(
            "expected a single-link regular receipt",
        )));
    }
    match input.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => return Ok(()),
        Err(std::fs::TryLockError::Error(e)) => return Err(store_io(e)),
    }
    let outcome = verify_and_split(&mut input, meta.len(), dir, name);
    // Only acknowledge the inode we verified. Concurrent saves may already
    // have consumed some of the new, independently signed pages.
    let _lock = StoreLock::acquire(&store.directory, true, None)?;
    if let Ok(current) = dir.symlink_metadata(name)
        && crate::pinned_dir::same_file(&current, &meta)
    {
        match &outcome {
            Ok(()) => dir.remove_file(name).map_err(store_io)?,
            Err(SessionStoreError::AuthenticationFailed { .. }) => {
                dir.rename(name, dir, format!(".invalid.{name}"))
                    .map_err(store_io)?;
            }
            Err(_) => {}
        }
        #[cfg(unix)]
        dir.open(".").and_then(|f| f.sync_all()).map_err(store_io)?;
    }
    outcome
}

fn verify_and_split(
    input: &mut std::fs::File,
    size: u64,
    dir: &Dir,
    name: &str,
) -> Result<(), SessionStoreError> {
    const START: &[u8] = b"{\"ids\":";
    const END: &[u8] = b",\"mac\":\"";
    const TRAILER: usize = END.len() + 64 + 2;
    let invalid = || SessionStoreError::AuthenticationFailed {
        path: name.to_owned(),
    };
    let length = size
        .checked_sub((START.len() + TRAILER) as u64)
        .filter(|v| *v >= 2 && size <= MAX_SESSION_BODY_BYTES)
        .ok_or_else(invalid)?;
    let mut prefix = [0; START.len()];
    input.read_exact(&mut prefix).map_err(store_io)?;
    if prefix != START {
        return Err(invalid());
    }
    let mut hasher = crate::session_integrity::checkpoint_receipt_hasher(name).map_err(|e| {
        SessionStoreError::KeyUnavailable {
            detail: e.to_string(),
        }
    })?;
    let mut spool = tempfile::tempfile().map_err(store_io)?;
    let mut body = input.take(length);
    let mut buffer = [0; 32 * 1024];
    while body.limit() != 0 {
        let n = body.read(&mut buffer).map_err(store_io)?;
        if n == 0 {
            return Err(invalid());
        }
        hasher.update(&buffer[..n]);
        spool.write_all(&buffer[..n]).map_err(store_io)?;
    }
    hasher.update(b"]");
    let mut trailer = [0; TRAILER];
    input.read_exact(&mut trailer).map_err(store_io)?;
    let tag = crate::session_integrity::to_hex(hasher.sign().as_ref());
    if !trailer.starts_with(END)
        || !trailer.ends_with(b"\"}")
        || trailer[END.len()..TRAILER - 2] != *tag.as_bytes()
    {
        return Err(invalid());
    }
    spool.seek(SeekFrom::Start(0)).map_err(store_io)?;
    let mut bytes = BufReader::new(spool).bytes();
    let mut byte = || {
        bytes
            .next()
            .transpose()
            .map_err(store_io)?
            .ok_or_else(invalid)
    };
    if byte()? != b'[' {
        return Err(invalid());
    }
    let mut page = Vec::new();
    while byte()? == b'"' {
        let mut id = String::new();
        let mut valid = true;
        loop {
            let c = byte()?;
            if c == b'"' {
                break;
            }
            if c == b'\\' {
                byte()?;
                valid = false;
            }
            if id.len() < 255 && (c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_')) {
                id.push(char::from(c));
            } else {
                valid = false;
            }
        }
        if valid && crate::checkpoint::is_snapshot_name(&id) {
            page.push(CheckpointId(id));
            if page.len() == PAGE {
                queue_page(dir, std::mem::take(&mut page))?;
            }
        }
        match byte()? {
            b']' => break,
            b',' => {}
            _ => return Err(invalid()),
        }
    }
    if !page.is_empty() {
        queue_page(dir, page)?;
    }
    Ok(())
}
