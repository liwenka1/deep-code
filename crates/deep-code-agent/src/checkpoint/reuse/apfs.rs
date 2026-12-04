//! Darwin's clone ID identifies a file's data stream. Permissions, flags, ACLs
//! and named attributes (including resource forks) can differ on a full clone.
use std::ffi::CStr;
use std::fs::File;
use std::os::fd::AsRawFd;

const STAT: u32 = libc::ATTR_CMN_CRTIME
    | libc::ATTR_CMN_MODTIME
    | libc::ATTR_CMN_OWNERID
    | libc::ATTR_CMN_GRPID
    | libc::ATTR_CMN_ACCESSMASK
    | libc::ATTR_CMN_FLAGS;
const OPTIONAL: u32 = libc::ATTR_CMN_EXTENDED_SECURITY | libc::ATTR_CMN_FNDRINFO;

fn attributes<'a>(
    file: &File,
    common: u32,
    extended: u32,
    buf: &'a mut [u32],
) -> Option<&'a [u32]> {
    let mut request = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: libc::ATTR_CMN_RETURNED_ATTRS | common,
        volattr: 0,
        dirattr: 0,
        fileattr: 0,
        forkattr: extended,
    };
    // Darwin packs a length and five returned attribute masks before the
    // requested values. Four-byte alignment suffices, including for ACL data.
    let result = unsafe {
        libc::fgetattrlist(
            file.as_raw_fd(),
            &mut request as *mut _ as *mut _,
            buf.as_mut_ptr().cast(),
            size_of_val(buf),
            libc::FSOPT_ATTR_CMN_EXTENDED | libc::FSOPT_PACK_INVAL_ATTRS,
        )
    };
    if result != 0 {
        return None;
    }
    let bytes = buf[0] as usize;
    if bytes < 6 * size_of::<u32>()
        || !bytes.is_multiple_of(size_of::<u32>())
        || buf[1] & (common & !OPTIONAL) != (common & !OPTIONAL)
        || buf[5] & extended != extended
    {
        return None;
    }
    buf.get(..bytes / size_of::<u32>())
}

fn clone_id(file: &File) -> Option<[u32; 2]> {
    let mut buf = [0; 8];
    let id: [u32; 2] = attributes(file, 0, libc::ATTR_CMNEXT_CLONEID, &mut buf)?
        .get(6..)?
        .try_into()
        .ok()?;
    (id != [0, 0]).then_some(id)
}

pub(super) fn shared_data(left: &File, right: &File) -> bool {
    clone_id(left).is_some_and(|id| Some(id) == clone_id(right))
}

pub(super) fn same_metadata(left: &File, right: &File) -> Option<()> {
    let mut a = [0; 1024];
    let mut b = [0; 1024];
    if attributes(left, STAT | OPTIONAL, 0, &mut a)?
        != attributes(right, STAT | OPTIONAL, 0, &mut b)?
    {
        return None;
    }
    // Oversized or unreadable metadata falls through to a normal snapshot.
    // The order of names can differ; a different order also safely misses reuse.
    let mut left_names = [0u8; 1024];
    let mut right_names = [0u8; 1024];
    let left_len = rustix::fs::flistxattr(left, &mut left_names[..]).ok()?;
    let right_len = rustix::fs::flistxattr(right, &mut right_names[..]).ok()?;
    let names = &left_names[..left_len];
    if names != &right_names[..right_len] {
        return None;
    }
    let mut a = [0; 4096];
    let mut b = [0; 4096];
    for name in names.split_inclusive(|&byte| byte == 0) {
        let name = CStr::from_bytes_with_nul(name).ok()?;
        let n = rustix::fs::fgetxattr(left, name, &mut a[..]).ok()?;
        let m = rustix::fs::fgetxattr(right, name, &mut b[..]).ok()?;
        if a[..n] != b[..m] {
            return None;
        }
    }
    Some(())
}
