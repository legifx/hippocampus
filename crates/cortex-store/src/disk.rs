//! How full a filesystem is.
//!
//! Two callers need it: the places view (how full each volume is) and the backup, which must not
//! start a write the disk cannot hold. It lives here, below both, so that neither declares the
//! system call a second time.

use std::path::Path;

use cortex_core::tools::Capacity;

/// The capacity of the filesystem `path` is on, or `None` when it cannot be measured.
///
/// `statvfs`, declared by hand rather than through a dependency. The alternative is `libc` for
/// one call, and the fields this needs — block size, total blocks, blocks available to a
/// non-root user — are the three that have been in the same place since 4.4BSD.
#[cfg(unix)]
pub fn capacity_of(path: &Path) -> Option<Capacity> {
    use std::os::unix::ffi::OsStrExt;

    // The layout of `struct statvfs` on Linux: eight `unsigned long`s, then `fsid`, flags,
    // namemax, and padding. Over-allocating and reading only the leading fields is what makes
    // this safe against the padding differing between architectures.
    #[repr(C)]
    #[derive(Default)]
    struct StatVfs {
        bsize: libc_ulong,
        frsize: libc_ulong,
        blocks: u64,
        bfree: u64,
        bavail: u64,
        files: u64,
        ffree: u64,
        favail: u64,
        fsid: libc_ulong,
        flag: libc_ulong,
        namemax: libc_ulong,
        spare: [u32; 6],
    }

    extern "C" {
        #[link_name = "statvfs"]
        fn c_statvfs(path: *const std::ffi::c_char, buf: *mut StatVfs) -> i32;
    }

    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stat = StatVfs::default();
    // SAFETY: `c_path` is a valid NUL-terminated string for the length of the call, and `stat`
    // is a `#[repr(C)]` struct at least as large as the kernel's.
    let ok = unsafe { c_statvfs(c_path.as_ptr(), &mut stat) } == 0;
    if !ok {
        return None;
    }

    // `frsize` is the fragment size and the one the block counts are in; `bsize` is the
    // preferred I/O size and is a different number on some filesystems.
    let unit = if stat.frsize > 0 { stat.frsize } else { stat.bsize } as u64;
    Some(Capacity {
        total_bytes: stat.blocks.saturating_mul(unit),
        // `bavail`, not `bfree`: the difference is the reserve only root may use, and reporting
        // space a person cannot fill is reporting the wrong number.
        free_bytes: stat.bavail.saturating_mul(unit),
    })
}

/// Not measurable off Unix; callers treat `None` as "cannot tell" and go on.
#[cfg(not(unix))]
pub fn capacity_of(_path: &Path) -> Option<Capacity> {
    None
}

#[cfg(unix)]
#[allow(non_camel_case_types)]
type libc_ulong = std::ffi::c_ulong;

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn the_root_is_measurable_and_its_free_space_fits_in_it() {
        let capacity = capacity_of(Path::new("/")).expect("the root is measurable");
        assert!(capacity.total_bytes > 0);
        assert!(capacity.free_bytes <= capacity.total_bytes);
    }

    #[test]
    fn a_path_with_a_nul_byte_is_not_measured() {
        assert!(capacity_of(Path::new("a\0b")).is_none());
    }
}
