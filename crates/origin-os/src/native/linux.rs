//! The Linux platform: `fdatasync` and `fsync`, `syncfs` for very large
//! batches, `flock`, clones with the `FICLONE` ioctl (Btrfs, XFS, bcachefs),
//! `pread`, file system types from their `statfs` magic number, and the files
//! a process group holds, read from `/proc`.

use std::fs::{self, File};
use std::io::{self, ErrorKind};
use std::os::unix::fs::MetadataExt;
use std::panic;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

use crate::{CloneFile, Durability, Error, FileLock, FileSystem, FsKind, Op, Processes, ReadAt};

/// The Linux implementation of [`Platform`](crate::Platform).
#[derive(Clone, Copy, Debug, Default)]
pub struct Linux;

impl Linux {
    /// The most paths a batch syncs individually. A larger batch uses a single
    /// `syncfs`.
    const SYNC_EACH: usize = 1024;

    /// The most threads syncing one batch.
    const SYNC_THREADS: usize = 64;

    /// The `ENOTTY` error code: the file system has no clone ioctl at all.
    const ENOTTY: i32 = 25;

    /// The magic number every FUSE file system reports.
    const FUSE: u32 = 0x6573_5546;

    /// The magic numbers and names of network file systems, from
    /// `linux/magic.h` and the file systems' own sources.
    const NETWORK: [(u32, &str); 11] = [
        (0x6969, "NFS"),
        (0x517B, "SMB"),
        (0xFF53_4D42, "CIFS"),
        (0xFE53_4D42, "SMB2"),
        (0x0102_1997, "9p"),
        (0x5346_414F, "AFS"),
        (0x6B41_4653, "kAFS"),
        (0x00C3_6400, "Ceph"),
        (0x7375_7245, "Coda"),
        (0x0BD0_0BD0, "Lustre"),
        (0x4750_4653, "GPFS"),
    ];

    /// Syncs one path of a batch: a file's contents, or a directory's entries.
    fn sync_one(&self, path: &Path) -> Result<(), Error> {
        Self::sync_path(path, |file| {
            if file.metadata()?.is_dir() {
                file.sync_all()
            } else {
                self.sync_file(file)
            }
        })
    }

    /// Opens `path` and syncs it with `sync`.
    fn sync_path(path: &Path, sync: impl FnOnce(&File) -> io::Result<()>) -> Result<(), Error> {
        let file = File::open(path).map_err(|source| Error::new(Op::Open, path, source))?;
        sync(&file).map_err(|source| Error::new(Op::Sync, path, source))
    }

    /// Classifies a file system by its magic number. FUSE is `Unknown`, since
    /// sshfs and local disks served through it share one magic number. Known
    /// network file systems are `Network`, and everything else is `Local`.
    fn classify(magic: u32) -> FsKind {
        if magic == Self::FUSE {
            return FsKind::Unknown("FUSE");
        }
        Self::NETWORK
            .iter()
            .find(|(network, _)| *network == magic)
            .map_or(FsKind::Local, |(_, name)| FsKind::Network(name))
    }
}

impl Durability for Linux {
    /// Syncs each path of a batch of up to `SYNC_EACH`, several at once. For a
    /// larger batch, opens only the first path and calls `syncfs` once on its
    /// file system, which also waits for every other process's unwritten data
    /// there. An error then names the first path.
    fn sync_batch<'f>(&self, paths: impl IntoIterator<Item = &'f Path>) -> Result<(), Error> {
        let paths: Vec<_> = paths.into_iter().take(Self::SYNC_EACH + 1).collect();
        if let [first, ..] = paths[..]
            && paths.len() > Self::SYNC_EACH
        {
            return Self::sync_path(first, |file| {
                rustix::fs::syncfs(file).map_err(io::Error::from)
            });
        }
        let next = AtomicUsize::new(0);
        let sync_rest = || {
            while let Some(path) = paths.get(next.fetch_add(1, Ordering::Relaxed)) {
                self.sync_one(path)?;
            }
            Ok(())
        };
        thread::scope(|scope| {
            let others: Vec<_> = (1..paths.len().min(Self::SYNC_THREADS))
                .map(|_| scope.spawn(sync_rest))
                .collect();
            let synced = sync_rest();
            others.into_iter().try_for_each(|other| {
                other
                    .join()
                    .unwrap_or_else(|panic| panic::resume_unwind(panic))
            })?;
            synced
        })
    }
}

impl FileLock for Linux {}

impl Processes for Linux {
    /// Reads `/proc`: each process's group from its `stat`, then the files it
    /// holds from its `fd`. Skips processes that end meanwhile, or whose files
    /// may not be read.
    fn group_holds(&self, id: u32, path: &Path) -> io::Result<bool> {
        let held = fs::metadata(path)?;
        for process in fs::read_dir("/proc")? {
            let process = process?.path();
            let pid = process
                .file_name()
                .and_then(|name| name.to_str()?.parse().ok());
            if pid.and_then(Self::group_of) != Some(id) {
                continue;
            }
            let Ok(files) = fs::read_dir(process.join("fd")) else {
                continue;
            };
            let holds = |file: fs::DirEntry| {
                fs::metadata(file.path())
                    .is_ok_and(|open| (open.dev(), open.ino()) == (held.dev(), held.ino()))
            };
            if files.flatten().any(holds) {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

impl Linux {
    /// Returns the process group of the process `pid`, or `None` if it ended or
    /// may not be read. The group is the fifth field of `/proc/<pid>/stat`, the
    /// third after the command's name, which is in parentheses and may contain
    /// any character.
    fn group_of(pid: u32) -> Option<u32> {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let (_, after) = stat.rsplit_once(')')?;
        after.split_whitespace().nth(2)?.parse().ok()
    }
}

impl ReadAt for Linux {}

impl CloneFile for Linux {
    /// Returns true for the errors `FICLONE` reports when it cannot clone:
    /// `EOPNOTSUPP` (the file system cannot clone), `EXDEV` (across file
    /// systems), `EINVAL` (it cannot clone these files) and `ENOTTY` (no clone
    /// ioctl).
    fn cannot_clone(&self, error: &io::Error) -> bool {
        matches!(
            error.kind(),
            ErrorKind::Unsupported | ErrorKind::CrossesDevices | ErrorKind::InvalidInput
        ) || error.raw_os_error() == Some(Self::ENOTTY)
    }
}

impl FileSystem for Linux {
    /// Reads the magic number with `statfs`. A value that doesn't fit in 32
    /// bits is no known file system, so it is `Unknown`.
    fn file_system(&self, path: &Path) -> io::Result<FsKind> {
        let stat = rustix::fs::statfs(path)?;
        Ok(u32::try_from(stat.f_type).map_or(FsKind::Unknown("unrecognized"), Self::classify))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_hold_the_files_their_processes_hold() {
        use std::os::unix::process::CommandExt;
        use std::process::{Command, Stdio};

        let dir = tempfile::tempdir().expect("a temporary directory is created");
        let path = dir.path().join("held");
        fs::write(&path, "").expect("the file is written");
        let mut holder = Command::new("sleep")
            .arg("60")
            .process_group(0)
            .stdin(File::open(&path).expect("the file opens"))
            .spawn()
            .expect("the holder starts");
        let mut other = Command::new("sleep")
            .arg("60")
            .process_group(0)
            .stdin(Stdio::null())
            .spawn()
            .expect("the other process starts");
        assert!(
            Linux
                .group_holds(holder.id(), &path)
                .expect("the holder's group is inspected")
        );
        assert!(
            !Linux
                .group_holds(other.id(), &path)
                .expect("the other group is inspected"),
            "another group"
        );
        for child in [&mut holder, &mut other] {
            child.kill().expect("the child is killed");
            child.wait().expect("the child is reaped");
        }
        assert!(
            !Linux
                .group_holds(holder.id(), &path)
                .expect("the ended group is inspected"),
            "it ended"
        );
    }

    #[test]
    fn classifies_file_systems_by_magic_number() {
        assert_eq!(Linux::classify(0xEF53), FsKind::Local, "ext4");
        assert_eq!(Linux::classify(0x9123_683E), FsKind::Local, "Btrfs");
        assert_eq!(Linux::classify(0x6969), FsKind::Network("NFS"));
        assert_eq!(Linux::classify(0xFE53_4D42), FsKind::Network("SMB2"));
        assert_eq!(Linux::classify(0x0102_1997), FsKind::Network("9p"));
        assert_eq!(Linux::classify(0x6573_5546), FsKind::Unknown("FUSE"));
    }
}
