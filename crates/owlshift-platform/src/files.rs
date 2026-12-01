//! What a folder's entry is, beyond what the standard library tells, the
//! copy-on-write copy of a folder a warm start makes (OWL-678), and the move
//! and aging of a gate place's kept build (OWL-686).

use std::ffi::OsStr;
use std::io;
use std::path::Path;
use std::time::SystemTime;

/// Copies the folder `src`, a path from the folder `src_root` with `/`
/// between its parts, to `dst` from `dst_root`, copy-on-write where the file
/// system can: each regular file is cloned (`fclonefileat` on macOS, the
/// `FICLONE` ioctl on Linux), so the copy shares its blocks until either
/// side is written, and its bytes are copied where the file system cannot
/// clone, on ext4 or across volumes (OWL-678, architecture section 8, "A
/// warm start").
///
/// The roots are the caller's and may lie under links. Below them, every
/// level is opened relative to the one above with `O_NOFOLLOW`, so no
/// symbolic link is followed, at the source or the destination: a link in
/// `src`'s path refuses the copy, and a link inside the folder is copied as
/// a link. Only folders, regular files and links are copied; anything else
/// is left out. The parts of `dst` above its last are made when missing;
/// the last must not exist, and is made.
///
/// Each file and folder keeps its access time and its modification time,
/// the latter set no newer than `newest` when it is given. A file keeps its
/// permission bits, those beyond `0o777` dropped; a folder is made `0o755`.
///
/// `NotFound` when a part of `src` is missing; `Unsupported` on systems
/// other than macOS and Linux. A failure leaves what was made: the caller
/// removes `dst`.
pub fn clone_tree(
    src_root: &Path,
    src: &str,
    dst_root: &Path,
    dst: &str,
    newest: Option<SystemTime>,
) -> io::Result<()> {
    clone::tree(src_root, &parts(src)?, dst_root, &parts(dst)?, newest)
}

/// Moves the folder `src`, a path from `src_root` with `/` between its
/// parts, to `dst` from `dst_root`, by a rename: a gate place's build kept
/// between its checks (OWL-686, architecture section 8, "A warm start").
/// Both must lie on one volume.
///
/// Every level below the roots is opened with `O_NOFOLLOW`, as
/// [`clone_tree`] opens it: a link in either path refuses the move, and the
/// last part of `src` must be a folder, not a link to one. The parts of `dst`
/// above its last are made when missing; the last must not exist.
///
/// `NotFound` when a part of `src` is missing, `AlreadyExists` when `dst`
/// is there, `InvalidInput` when `src` is not a folder; `Unsupported` on
/// systems other than macOS and Linux.
pub fn move_tree(src_root: &Path, src: &str, dst_root: &Path, dst: &str) -> io::Result<()> {
    clone::move_tree(src_root, &parts(src)?, dst_root, &parts(dst)?)
}

/// Sets the modification time of the folder `path` from `root`, and of every
/// folder and regular file in it, to `newest`, their access times left as
/// they are: the aging a kept build gets as it goes back into a worktree
/// (OWL-686), as [`clone_tree`] ages a copy. No link is followed, at any
/// level, and no file is opened: a link, or anything that is neither a
/// folder nor a regular file, keeps its times, and so does a regular file
/// with more than one link, which may be a file outside the folder.
///
/// `Unsupported` on systems other than macOS and Linux.
pub fn age_tree(root: &Path, path: &str, newest: SystemTime) -> io::Result<()> {
    clone::age_tree(root, &parts(path)?, newest)
}

/// The parts of a folder's path written with `/`: none empty, `.` or `..`.
fn parts(path: &str) -> io::Result<Vec<String>> {
    let parts: Vec<String> = path.split('/').map(str::to_owned).collect();
    if parts
        .iter()
        .any(|part| matches!(part.as_str(), "" | "." | ".."))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{path:?} is not a folder's path"),
        ));
    }
    Ok(parts)
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
mod clone {
    use std::ffi::CStr;
    use std::fs::File;
    use std::io;
    use std::os::fd::OwnedFd;
    use std::path::Path;
    use std::time::{SystemTime, UNIX_EPOCH};

    use rustix::fs::{
        AtFlags, Dir, FileType, Mode, OFlags, Timespec, Timestamps, UTIME_OMIT, mkdirat, open,
        openat, readlinkat, renameat, statat, symlinkat, utimensat,
    };
    use rustix::io::Errno;

    const DIRECTORY: OFlags = OFlags::RDONLY
        .union(OFlags::DIRECTORY)
        .union(OFlags::NOFOLLOW)
        .union(OFlags::CLOEXEC);
    const FILE: OFlags = OFlags::RDONLY
        .union(OFlags::NOFOLLOW)
        .union(OFlags::NONBLOCK)
        .union(OFlags::NOCTTY)
        .union(OFlags::CLOEXEC);

    pub(super) fn tree(
        src_root: &Path,
        src: &[String],
        dst_root: &Path,
        dst: &[String],
        newest: Option<SystemTime>,
    ) -> io::Result<()> {
        let from = open_folder(src_root, src, false)?;
        let (last, above) = dst.split_last().expect("a path has a part");
        let parent = open_folder(dst_root, above, true)?;
        mkdirat(&parent, last.as_str(), folder_mode())?;
        let to = openat(&parent, last.as_str(), DIRECTORY, Mode::empty())?;
        folder(&from, &to, newest)?;
        times(&parent, last.as_str(), &from, newest)
    }

    /// The folder `parts` below `root`, each part opened with `O_NOFOLLOW`
    /// and, when `make`, made first when missing.
    fn open_folder(root: &Path, parts: &[String], make: bool) -> io::Result<OwnedFd> {
        let mut at = open(root, DIRECTORY, Mode::empty())?;
        for part in parts {
            if make {
                match mkdirat(&at, part.as_str(), folder_mode()) {
                    Ok(()) | Err(Errno::EXIST) => {}
                    Err(error) => return Err(error.into()),
                }
            }
            at = openat(&at, part.as_str(), DIRECTORY, Mode::empty())?;
        }
        Ok(at)
    }

    pub(super) fn move_tree(
        src_root: &Path,
        src: &[String],
        dst_root: &Path,
        dst: &[String],
    ) -> io::Result<()> {
        let (src_last, src_above) = src.split_last().expect("a path has a part");
        let from = open_folder(src_root, src_above, false)?;
        let stat = statat(&from, src_last.as_str(), AtFlags::SYMLINK_NOFOLLOW)?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is not a folder", src.join("/")),
            ));
        }
        let (dst_last, dst_above) = dst.split_last().expect("a path has a part");
        let to = open_folder(dst_root, dst_above, true)?;
        match statat(&to, dst_last.as_str(), AtFlags::SYMLINK_NOFOLLOW) {
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("{} is already there", dst.join("/")),
                ));
            }
            Err(Errno::NOENT) => {}
            Err(error) => return Err(error.into()),
        }
        renameat(&from, src_last.as_str(), &to, dst_last.as_str())?;
        Ok(())
    }

    pub(super) fn age_tree(root: &Path, path: &[String], newest: SystemTime) -> io::Result<()> {
        let (last, above) = path.split_last().expect("a path has a part");
        let parent = open_folder(root, above, false)?;
        let at = openat(&parent, last.as_str(), DIRECTORY, Mode::empty())?;
        let newest = timespec(newest);
        age_folder(&at, newest)?;
        cap(&parent, last.as_str(), newest)
    }

    /// Ages what the folder `dir` holds: see `files::age_tree`.
    fn age_folder(dir: &OwnedFd, newest: Timespec) -> io::Result<()> {
        for entry in Dir::read_from(dir)? {
            let entry = entry?;
            let name = entry.file_name();
            if name == c"." || name == c".." {
                continue;
            }
            let stat = statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
            match FileType::from_raw_mode(stat.st_mode) {
                FileType::Directory => {
                    let inner = openat(dir, name, DIRECTORY, Mode::empty())?;
                    age_folder(&inner, newest)?;
                    cap(dir, name, newest)?;
                }
                FileType::RegularFile if stat.st_nlink == 1 => cap(dir, name, newest)?,
                _ => {}
            }
        }
        Ok(())
    }

    /// Sets the entry `name` of `dir` to the modification time `newest`,
    /// its access time left as it is, never through a link.
    fn cap(dir: &OwnedFd, name: impl rustix::path::Arg, newest: Timespec) -> io::Result<()> {
        let stamps = Timestamps {
            last_access: Timespec {
                tv_sec: 0,
                tv_nsec: UTIME_OMIT,
            },
            last_modification: newest,
        };
        utimensat(dir, name, &stamps, AtFlags::SYMLINK_NOFOLLOW)?;
        Ok(())
    }

    /// The mode of every folder the copy makes.
    fn folder_mode() -> Mode {
        // Not an executable a test writes (OWL-646): a folder's search bits.
        Mode::from_raw_mode(0o755)
    }

    /// Copies what the folder `from` holds into the folder `to`.
    fn folder(from: &OwnedFd, to: &OwnedFd, newest: Option<SystemTime>) -> io::Result<()> {
        for entry in Dir::read_from(from)? {
            let entry = entry?;
            let name = entry.file_name();
            if name == c"." || name == c".." {
                continue;
            }
            let stat = statat(from, name, AtFlags::SYMLINK_NOFOLLOW)?;
            match FileType::from_raw_mode(stat.st_mode) {
                FileType::Directory => {
                    let inner = openat(from, name, DIRECTORY, Mode::empty())?;
                    mkdirat(to, name, folder_mode())?;
                    let made = openat(to, name, DIRECTORY, Mode::empty())?;
                    folder(&inner, &made, newest)?;
                    times(to, name, &inner, newest)?;
                }
                FileType::RegularFile => {
                    let file = openat(from, name, FILE, Mode::empty())?;
                    // A file swapped for another kind since the `statat` is
                    // left out, as that kind is.
                    if file_kind(&file)? != FileType::RegularFile {
                        continue;
                    }
                    clone_file(&file, to, name)?;
                    times(to, name, &file, newest)?;
                }
                FileType::Symlink => {
                    let target = readlinkat(from, name, Vec::new())?;
                    symlinkat(target.as_c_str(), to, name)?;
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn file_kind(fd: &OwnedFd) -> io::Result<FileType> {
        Ok(FileType::from_raw_mode(rustix::fs::fstat(fd)?.st_mode))
    }

    /// Sets the entry `name` of `dir` to the access and modification times
    /// of `source`, the latter no newer than `newest`.
    fn times(
        dir: &OwnedFd,
        name: impl rustix::path::Arg,
        source: &OwnedFd,
        newest: Option<SystemTime>,
    ) -> io::Result<()> {
        let meta = File::from(source.try_clone()?).metadata()?;
        let modified = meta.modified()?;
        let modified = match newest {
            Some(newest) if modified > newest => newest,
            _ => modified,
        };
        let stamps = Timestamps {
            last_access: timespec(meta.accessed()?),
            last_modification: timespec(modified),
        };
        utimensat(dir, name, &stamps, AtFlags::SYMLINK_NOFOLLOW)?;
        Ok(())
    }

    fn timespec(time: SystemTime) -> Timespec {
        let since = time.duration_since(UNIX_EPOCH).unwrap_or_default();
        Timespec {
            tv_sec: i64::try_from(since.as_secs()).unwrap_or(i64::MAX),
            tv_nsec: since.subsec_nanos().into(),
        }
    }

    /// The entry `name` of `to`, made for a copy of `file`: a regular file
    /// with its permission bits, never through a link.
    fn create(file: &OwnedFd, to: &OwnedFd, name: &CStr) -> io::Result<OwnedFd> {
        use std::os::unix::fs::PermissionsExt;
        let mode = File::from(file.try_clone()?)
            .metadata()?
            .permissions()
            .mode();
        Ok(openat(
            to,
            name,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_raw_mode((mode & 0o777) as _),
        )?)
    }

    /// Whether `error` is the file system's refusal to clone: another
    /// volume, or one without copy-on-write, such as ext4 or a container's
    /// overlay.
    fn cannot_clone(error: Errno) -> bool {
        [
            Errno::OPNOTSUPP,
            Errno::NOTSUP,
            Errno::XDEV,
            Errno::INVAL,
            Errno::NOTTY,
            Errno::NOSYS,
        ]
        .contains(&error)
    }

    /// Copies `file`'s bytes into `made`, the file systems' own way where
    /// they have one (`copy_file_range` on Linux).
    fn copy_bytes(file: &OwnedFd, made: OwnedFd) -> io::Result<()> {
        io::copy(&mut File::from(file.try_clone()?), &mut File::from(made))?;
        Ok(())
    }

    #[cfg(test)]
    thread_local! {
        /// Set by a test: the copy is made byte by byte, as on a file system
        /// that cannot clone.
        pub(super) static NO_CLONE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    #[cfg(not(test))]
    fn no_clone() -> bool {
        false
    }

    #[cfg(test)]
    fn no_clone() -> bool {
        NO_CLONE.get()
    }

    /// Copies `file` to the entry `name` of `to`: cloned where the file
    /// system can, its bytes copied where it cannot.
    #[cfg(target_os = "macos")]
    fn clone_file(file: &OwnedFd, to: &OwnedFd, name: &CStr) -> io::Result<()> {
        use std::os::fd::AsRawFd;
        /// `<sys/clonefile.h>`: a link is cloned as a link, which the libc
        /// crate does not name.
        const CLONE_NOFOLLOW: u32 = 0x0001;
        if !no_clone() {
            // SAFETY: both descriptors are open for the whole call and
            // `name` is a NUL-terminated string that outlives it;
            // `fclonefileat` reads them and writes nothing of ours.
            let made = unsafe {
                libc::fclonefileat(
                    file.as_raw_fd(),
                    to.as_raw_fd(),
                    name.as_ptr(),
                    CLONE_NOFOLLOW,
                )
            };
            if made == 0 {
                return Ok(());
            }
            let error = io::Error::last_os_error();
            if !Errno::from_io_error(&error).is_some_and(cannot_clone) {
                return Err(error);
            }
        }
        copy_bytes(file, create(file, to, name)?)
    }

    /// Copies `file` to the entry `name` of `to`: cloned where the file
    /// system can, its bytes copied where it cannot.
    #[cfg(target_os = "linux")]
    fn clone_file(file: &OwnedFd, to: &OwnedFd, name: &CStr) -> io::Result<()> {
        use std::os::fd::AsFd;
        let made = create(file, to, name)?;
        if !no_clone() {
            match rustix::fs::ioctl_ficlone(made.as_fd(), file.as_fd()) {
                Ok(()) => return Ok(()),
                Err(error) if !cannot_clone(error) => return Err(error.into()),
                Err(_) => {}
            }
        }
        copy_bytes(file, made)
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
mod clone {
    use std::io;
    use std::path::Path;
    use std::time::SystemTime;

    pub(super) fn tree(
        _src_root: &Path,
        _src: &[String],
        _dst_root: &Path,
        _dst: &[String],
        _newest: Option<SystemTime>,
    ) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "no copy-on-write clone on this system",
        ))
    }

    pub(super) fn move_tree(
        _src_root: &Path,
        _src: &[String],
        _dst_root: &Path,
        _dst: &[String],
    ) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "no move through folder descriptors on this system",
        ))
    }

    pub(super) fn age_tree(_root: &Path, _path: &[String], _newest: SystemTime) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "no aging through folder descriptors on this system",
        ))
    }
}

/// Whether the entry `name` of the folder `dir` is being deleted (OWL-425,
/// OWL-426). On Windows, a file being deleted stays listed for a moment,
/// until the deletion ends, or as long as another handle keeps it open, and
/// every open of it meanwhile is refused as "access denied"
/// (`STATUS_DELETE_PENDING`), which says nothing of a file merely
/// unreadable. Other systems drop the name at once: never.
pub fn delete_pending(dir: &Path, name: &OsStr) -> bool {
    sys::delete_pending(dir, name)
}

#[cfg(not(windows))]
mod sys {
    use std::ffi::OsStr;
    use std::path::Path;

    pub(super) fn delete_pending(_dir: &Path, _name: &OsStr) -> bool {
        false
    }
}

#[cfg(windows)]
mod sys {
    use std::ffi::OsStr;
    use std::fs::OpenOptions;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::path::Path;
    use std::ptr;

    use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
    use windows_sys::Wdk::Storage::FileSystem::{
        FILE_OPEN, FILE_OPEN_REPARSE_POINT, FILE_SYNCHRONOUS_IO_NONALERT, NtCreateFile,
    };
    use windows_sys::Win32::Foundation::{
        HANDLE, OBJ_CASE_INSENSITIVE, STATUS_DELETE_PENDING, UNICODE_STRING,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, SYNCHRONIZE,
    };
    use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

    const SHARE_ALL: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;

    pub(super) fn delete_pending(dir: &Path, name: &OsStr) -> bool {
        let Ok(parent) = OpenOptions::new()
            .read(true)
            .share_mode(SHARE_ALL)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(dir)
        else {
            return false;
        };
        let wide: Vec<u16> = name.encode_wide().collect();
        let Ok(length) = u16::try_from(wide.len() * 2) else {
            return false;
        };
        let object_name = UNICODE_STRING {
            Length: length,
            MaximumLength: length,
            Buffer: wide.as_ptr().cast_mut(),
        };
        let attributes = OBJECT_ATTRIBUTES {
            Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
            RootDirectory: parent.as_raw_handle(),
            ObjectName: &object_name,
            Attributes: OBJ_CASE_INSENSITIVE,
            SecurityDescriptor: ptr::null(),
            SecurityQualityOfService: ptr::null(),
        };
        let mut handle: HANDLE = ptr::null_mut();
        let mut status_block = IO_STATUS_BLOCK::default();
        // SAFETY: every pointer passed refers to a live local (`handle`,
        // `attributes` and through it `object_name` and `wide`, and
        // `status_block`) that outlives the call; the name buffer is only
        // read; `parent` is an open directory handle for the whole call; no
        // allocation size or extended attributes are passed.
        let status = unsafe {
            NtCreateFile(
                &mut handle,
                FILE_READ_ATTRIBUTES | SYNCHRONIZE,
                &attributes,
                &mut status_block,
                ptr::null(),
                0,
                SHARE_ALL,
                FILE_OPEN,
                FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
                ptr::null(),
                0,
            )
        };
        if status >= 0 {
            // SAFETY: the call succeeded, so `handle` is a new handle that
            // nothing else owns; dropping it closes it.
            drop(unsafe { OwnedHandle::from_raw_handle(handle) });
        }
        status == STATUS_DELETE_PENDING
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::delete_pending;

    /// OWL-678: a folder is copied whole, below parts the copy makes, its
    /// files with their times, capped at `newest`, a link as a link that is
    /// not followed, and a FIFO left out; a copy onto a folder that exists
    /// is refused.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn a_folder_is_cloned_with_its_times_capped_and_its_links_kept() {
        use std::os::unix::fs::symlink;
        use std::time::{Duration, SystemTime};

        use super::clone_tree;

        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("work/target");
        fs::create_dir_all(src.join("debug/deps")).unwrap();
        fs::write(src.join("debug/deps/libx.rlib"), "rlib").unwrap();
        fs::write(src.join("old"), "old").unwrap();
        let outside = dir.path().join("outside");
        fs::write(&outside, "secret").unwrap();
        symlink(&outside, src.join("debug/link")).unwrap();
        let made_fifo = std::process::Command::new("mkfifo")
            .arg(src.join("fifo"))
            .status()
            .unwrap();
        assert!(made_fifo.success());
        let long_ago = SystemTime::now() - Duration::from_secs(86_400);
        fs::File::options()
            .write(true)
            .open(src.join("old"))
            .unwrap()
            .set_modified(long_ago)
            .unwrap();
        let newest = SystemTime::now() - Duration::from_secs(3_600);
        let mode = |path: &std::path::Path| {
            use std::os::unix::fs::PermissionsExt;
            fs::metadata(path).unwrap().permissions().mode() & 0o777
        };
        let owners = std::os::unix::fs::PermissionsExt::from_mode(0o744);
        fs::set_permissions(src.join("old"), owners).unwrap();

        // Cloned, then copied byte by byte as on a file system that cannot
        // clone (ext4, a container's overlay): the same copy.
        for (no_clone, dst) in [(false, "cloned/target"), (true, "copied/target")] {
            super::clone::NO_CLONE.set(no_clone);
            clone_tree(dir.path(), "work/target", dir.path(), dst, Some(newest)).unwrap();
            let copy = dir.path().join(dst);
            assert_eq!(
                fs::read(copy.join("debug/deps/libx.rlib")).unwrap(),
                b"rlib"
            );
            let modified = |path: &std::path::Path| fs::metadata(path).unwrap().modified().unwrap();
            assert_eq!(modified(&copy.join("debug/deps/libx.rlib")), newest);
            assert_eq!(modified(&copy.join("old")), long_ago);
            assert_eq!(mode(&copy.join("old")), 0o744, "{dst}");
            assert!(modified(&copy) <= newest);
            assert_eq!(fs::read_link(copy.join("debug/link")).unwrap(), outside);
            assert!(
                fs::symlink_metadata(copy.join("debug/link"))
                    .unwrap()
                    .is_symlink()
            );
            assert!(!copy.join("fifo").exists());
        }
        super::clone::NO_CLONE.set(false);
        // The source is as it was, and a second copy onto it is refused.
        assert_eq!(fs::read(src.join("debug/deps/libx.rlib")).unwrap(), b"rlib");
        assert_eq!(
            clone_tree(dir.path(), "work/target", dir.path(), "cloned/target", None)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::AlreadyExists
        );
    }

    /// OWL-678: a link anywhere in the source's path refuses the copy, so
    /// the clone never reads where a run's link leads; a missing source is
    /// `NotFound`.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn a_link_in_the_sources_path_is_refused() {
        use std::os::unix::fs::symlink;

        use super::clone_tree;

        let dir = tempfile::tempdir().unwrap();
        let elsewhere = dir.path().join("elsewhere");
        fs::create_dir_all(elsewhere.join("target")).unwrap();
        fs::write(elsewhere.join("target/x"), "x").unwrap();
        fs::create_dir_all(dir.path().join("work")).unwrap();
        symlink(elsewhere.join("target"), dir.path().join("work/target")).unwrap();
        symlink(&elsewhere, dir.path().join("linked")).unwrap();
        for src in ["work/target", "linked/target"] {
            let error = clone_tree(dir.path(), src, dir.path(), "copy", None).unwrap_err();
            assert_ne!(error.kind(), std::io::ErrorKind::NotFound, "{src}: {error}");
            assert!(!dir.path().join("copy/x").exists());
            let _ = fs::remove_dir_all(dir.path().join("copy"));
        }
        let missing = clone_tree(dir.path(), "work/none", dir.path(), "copy", None).unwrap_err();
        assert_eq!(missing.kind(), std::io::ErrorKind::NotFound);
    }

    /// OWL-686: a folder moves whole, below parts the move makes, its links
    /// moved as links; a link as the folder, or among the destination's
    /// parts, refuses the move and leaves the link's target as it was; a
    /// folder already at the destination is refused.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn a_folder_moves_whole_and_no_link_is_followed() {
        use std::io::ErrorKind;
        use std::os::unix::fs::symlink;

        use super::move_tree;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("wt/target/debug")).unwrap();
        fs::write(root.join("wt/target/debug/app"), "app").unwrap();
        symlink("/etc/hosts", root.join("wt/target/debug/link")).unwrap();
        move_tree(root, "wt/target", root, "kept/web/target").unwrap();
        assert!(!root.join("wt/target").exists());
        let moved = root.join("kept/web/target/debug");
        assert_eq!(fs::read(moved.join("app")).unwrap(), b"app");
        assert!(
            fs::symlink_metadata(moved.join("link"))
                .unwrap()
                .is_symlink()
        );

        fs::create_dir_all(root.join("outside/target")).unwrap();
        symlink(root.join("outside/target"), root.join("wt/target")).unwrap();
        let error = move_tree(root, "wt/target", root, "other").unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidInput, "{error}");
        symlink(root.join("outside"), root.join("wt/linked")).unwrap();
        let error = move_tree(root, "kept/web/target", root, "wt/linked/target").unwrap_err();
        assert!(
            !matches!(error.kind(), ErrorKind::AlreadyExists | ErrorKind::NotFound),
            "{error}"
        );
        assert!(root.join("kept/web/target/debug/app").exists());
        assert_eq!(
            fs::read_dir(root.join("outside/target")).unwrap().count(),
            0
        );
        fs::create_dir_all(root.join("wt/build")).unwrap();
        let error = move_tree(root, "kept/web/target", root, "wt/build").unwrap_err();
        assert_eq!(error.kind(), ErrorKind::AlreadyExists);
        let error = move_tree(root, "kept/none", root, "wt/none").unwrap_err();
        assert_eq!(error.kind(), ErrorKind::NotFound);
    }

    /// OWL-686: aging sets every folder's and regular file's modification
    /// time, the folder's own included, older or newer, and leaves a link's
    /// target and a file with another link as they were.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn a_folder_is_aged_in_place() {
        use std::os::unix::fs::symlink;
        use std::time::{Duration, SystemTime};

        use super::age_tree;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let target = root.join("wt/target");
        fs::create_dir_all(target.join("debug/deps")).unwrap();
        fs::write(target.join("debug/deps/libx.rlib"), "rlib").unwrap();
        let outside = root.join("outside");
        fs::write(&outside, "o").unwrap();
        let outside_hard = root.join("outside-hard");
        fs::write(&outside_hard, "h").unwrap();
        symlink(&outside, target.join("debug/link")).unwrap();
        fs::hard_link(&outside_hard, target.join("debug/hard")).unwrap();
        let modified = |path: &std::path::Path| fs::metadata(path).unwrap().modified().unwrap();
        let (before, before_hard) = (modified(&outside), modified(&outside_hard));
        let floor = SystemTime::now() - Duration::from_secs(3_600);

        age_tree(root, "wt/target", floor).unwrap();
        for path in ["", "debug", "debug/deps", "debug/deps/libx.rlib"] {
            assert_eq!(modified(&target.join(path)), floor, "{path}");
        }
        assert_eq!(modified(&outside), before);
        assert_eq!(modified(&outside_hard), before_hard);
        // Older than the floor already: set to it as well.
        let older = floor - Duration::from_secs(60);
        age_tree(root, "wt/target", older).unwrap();
        assert_eq!(modified(&target.join("debug/deps/libx.rlib")), older);
    }

    /// A file that is there, and one that is gone, are not being deleted.
    #[test]
    fn a_plain_or_missing_file_is_not_being_deleted() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("here"), "x").unwrap();
        assert!(!delete_pending(dir.path(), "here".as_ref()));
        assert!(!delete_pending(dir.path(), "gone".as_ref()));
    }

    /// On Windows, a file removed while another handle that shares its
    /// deletion is open stays listed, being deleted, when the removal did
    /// not take its name at once, until that handle closes.
    #[cfg(windows)]
    #[test]
    fn a_file_removed_while_held_open_is_being_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("held");
        fs::write(&path, "x").unwrap();
        let held = fs::File::open(&path).unwrap();
        fs::remove_file(&path).unwrap();
        let listed = || {
            fs::read_dir(dir.path())
                .unwrap()
                .any(|entry| entry.unwrap().file_name() == "held")
        };
        if listed() {
            assert!(fs::File::open(&path).is_err());
            assert!(delete_pending(dir.path(), "held".as_ref()));
        }
        drop(held);
        assert!(!listed());
        assert!(!delete_pending(dir.path(), "held".as_ref()));
    }
}
