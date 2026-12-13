//! The conformance suite every [`Platform`] must pass, run against the
//! platform for this build target.

use origin_platform::Native;

/// Generates one `#[test]` per named test of the suite, each run against
/// the given platform.
macro_rules! conformance {
    ($platform:expr; $($test:ident),* $(,)?) => {
        $(
            #[test]
            fn $test() {
                suite::$test(&$platform);
            }
        )*
    };
}

conformance!(
    Native::default();
    batches_survive_reopen,
    empty_batches_succeed,
    syncing_a_missing_directory_fails,
    syncing_a_missing_file_in_a_batch_fails,
    exclusive_locks_exclude_everyone,
    shared_locks_coexist,
    blocking_locks_wait_for_release,
    locks_are_released_when_the_holder_dies,
    clones_are_independent_or_unsupported,
    clone_failures_are_not_unsupported,
    temp_dirs_are_local,
    inspecting_a_missing_path_fails,
    positioned_reads_share_a_file,
    process_groups_are_killed_whole,
    inherited_locks_are_held_by_what_holds_them,
    groups_never_hold_files_they_do_not_hold,
);

#[cfg(test)]
mod suite {
    use std::env;
    use std::fs;
    use std::io::{self, BufRead, BufReader};
    use std::path::Path;
    use std::process::{Command, Stdio};
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    use std::os::unix::process::{CommandExt, ExitStatusExt};

    use origin_platform::{
        CloneError, DurableWrite, Error, FileLock, FsKind, LockMode, LockedFile, Op, Platform,
        Processes, WritableError,
    };

    /// Stages 512 files from several threads, enough for the commit to rename
    /// them on several threads too, then checks that each file reads back and
    /// that no temporary file is left.
    pub fn batches_survive_reopen(platform: &impl Platform) {
        let root = tempfile::tempdir().expect("a temporary directory is created");
        let path = |file: usize| root.path().join(format!("objects/{:02x}/{file}", file % 4));
        let files: Vec<usize> = (0..512).collect();
        let write = DurableWrite::new(platform);
        thread::scope(|scope| {
            for chunk in files.chunks(128) {
                let write = &write;
                scope.spawn(move || {
                    for &file in chunk {
                        write
                            .stage(path(file), file.to_string().as_bytes())
                            .expect("the file is staged");
                    }
                });
            }
        });
        write.commit().expect("the write commits");

        for &file in &files {
            assert_eq!(
                fs::read(path(file)).expect("the file reads"),
                file.to_string().as_bytes()
            );
        }
        let published = fs::read_dir(root.path().join("objects"))
            .expect("the directory lists")
            .flat_map(|shard| {
                fs::read_dir(shard.expect("the directory lists").path())
                    .expect("the directory lists")
            })
            .count();
        assert_eq!(published, files.len(), "no temporary file is left");
    }

    pub fn empty_batches_succeed(platform: &impl Platform) {
        DurableWrite::new(platform)
            .commit()
            .expect("the write commits");
    }

    pub fn syncing_a_missing_directory_fails(platform: &impl Platform) {
        let root = tempfile::tempdir().expect("a temporary directory is created");
        let error = platform
            .sync_dir(&root.path().join("missing"))
            .expect_err("the operation fails");
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }

    pub fn syncing_a_missing_file_in_a_batch_fails(platform: &impl Platform) {
        let root = tempfile::tempdir().expect("a temporary directory is created");
        let missing = root.path().join("missing");
        let error = platform
            .sync_batch([missing.as_path()])
            .expect_err("the operation fails");
        assert_eq!(error.path, missing);
        assert_eq!(error.source.kind(), io::ErrorKind::NotFound);
    }

    pub fn exclusive_locks_exclude_everyone(platform: &impl Platform) {
        let root = tempfile::tempdir().expect("a temporary directory is created");
        let path = root.path().join("lock");
        let held =
            LockedFile::open(platform, &path, LockMode::Exclusive).expect("the lock is taken");
        for mode in [LockMode::Exclusive, LockMode::Shared] {
            let other = LockedFile::try_open(platform, &path, mode).expect("the lock is taken");
            assert!(other.is_none(), "{mode:?} lock taken while held");
        }
        drop(held);
        assert!(
            LockedFile::try_open(platform, &path, LockMode::Exclusive)
                .expect("the lock attempt does not fail")
                .is_some()
        );
    }

    pub fn shared_locks_coexist(platform: &impl Platform) {
        let root = tempfile::tempdir().expect("a temporary directory is created");
        let path = root.path().join("lock");
        let _first =
            LockedFile::open(platform, &path, LockMode::Shared).expect("the lock is taken");
        let second =
            LockedFile::try_open(platform, &path, LockMode::Shared).expect("the lock is taken");
        assert!(second.is_some());
        let exclusive =
            LockedFile::try_open(platform, &path, LockMode::Exclusive).expect("the lock is taken");
        assert!(exclusive.is_none());
    }

    pub fn blocking_locks_wait_for_release(platform: &impl Platform) {
        let root = tempfile::tempdir().expect("a temporary directory is created");
        let path = root.path().join("lock");
        let held =
            LockedFile::open(platform, &path, LockMode::Exclusive).expect("the lock is taken");
        let (locked, waiter) = mpsc::channel();
        thread::scope(|scope| {
            scope.spawn(|| {
                let _lock = LockedFile::open(platform, &path, LockMode::Exclusive)
                    .expect("the lock is taken");
                locked.send(()).expect("the receiver is alive");
            });
            assert!(
                waiter.recv_timeout(Duration::from_millis(100)).is_err(),
                "locked while held"
            );
            drop(held);
            waiter
                .recv_timeout(Duration::from_secs(10))
                .expect("still waiting after release");
        });
    }

    /// Set in the child process that holds the lock, to the lock's path.
    const HOLDER: &str = "ORIGIN_TEST_LOCK_HOLDER";
    /// What the child prints once it holds the lock.
    const HELD: &str = "origin: lock held";

    /// Runs this test binary again as a child that holds a lock, kills the
    /// child as a crash would, and checks that the lock is released.
    pub fn locks_are_released_when_the_holder_dies(platform: &impl Platform) {
        if let Some(path) = env::var_os(HOLDER) {
            let _held = LockedFile::open(platform, Path::new(&path), LockMode::Exclusive)
                .expect("the lock is taken");
            println!("{HELD}");
            // wall-clock: bounded, so the child cannot outlive a failed parent for long.
            thread::sleep(Duration::from_secs(60));
            return;
        }

        let root = tempfile::tempdir().expect("a temporary directory is created");
        let path = root.path().join("lock");
        let mut child = Command::new(env::current_exe().expect("the test binary has a path"))
            .args(["locks_are_released_when_the_holder_dies", "--nocapture"])
            .env(HOLDER, &path)
            .stdout(Stdio::piped())
            .spawn()
            .expect("the child starts");
        let output = BufReader::new(child.stdout.take().expect("stdout is piped"));
        assert!(
            output
                .lines()
                .any(|line| line.expect("the child writes valid lines") == HELD),
            "the child never held the lock"
        );
        let other =
            LockedFile::try_open(platform, &path, LockMode::Exclusive).expect("the lock is taken");
        assert!(other.is_none(), "locked while the child holds it");

        child.kill().expect("the child is killed");
        child.wait().expect("the child is reaped");
        let other =
            LockedFile::try_open(platform, &path, LockMode::Exclusive).expect("the lock is taken");
        assert!(other.is_some(), "the lock outlived its holder");
    }

    /// Clones a file and checks that the clone is independent of the
    /// original. On a file system that cannot clone, checks that the clone
    /// fails with `Unsupported` and leaves no file behind.
    pub fn clones_are_independent_or_unsupported(platform: &impl Platform) {
        let root = tempfile::tempdir().expect("a temporary directory is created");
        let (from, to) = (root.path().join("from"), root.path().join("to"));
        fs::write(&from, b"original").expect("the file is written");
        match platform.clone_file(&from, &to) {
            Ok(()) => {
                assert_eq!(fs::read(&to).expect("the file reads"), b"original");
                fs::write(&to, b"changed").expect("the file is written");
                assert_eq!(fs::read(&from).expect("the file reads"), b"original");
            }
            Err(CloneError::Unsupported { .. }) => {
                assert!(!to.exists(), "a failed clone left a file behind");
            }
            Err(error) => panic!("{error}: {error:?}"),
        }
    }

    /// Checks that a missing source or an existing target fails with `Io`,
    /// not `Unsupported`: callers copy on `Unsupported`, which would hide the
    /// failure.
    pub fn clone_failures_are_not_unsupported(platform: &impl Platform) {
        let root = tempfile::tempdir().expect("a temporary directory is created");
        let (from, to) = (root.path().join("from"), root.path().join("to"));
        let error = platform
            .clone_file(&from, &to)
            .expect_err("the operation fails");
        assert!(
            matches!(error, CloneError::Io { .. }),
            "missing source: {error}"
        );

        fs::write(&from, b"new").expect("the file is written");
        fs::write(&to, b"existing").expect("the file is written");
        let error = platform
            .clone_file(&from, &to)
            .expect_err("the operation fails");
        assert!(
            matches!(error, CloneError::Io { .. }),
            "existing target: {error}"
        );
        assert_eq!(fs::read(&to).expect("the file reads"), b"existing");
    }

    pub fn temp_dirs_are_local(platform: &impl Platform) {
        let root = tempfile::tempdir().expect("a temporary directory is created");
        assert_eq!(
            platform
                .file_system(root.path())
                .expect("the path is inspected"),
            FsKind::Local
        );
        platform
            .check_writable(root.path())
            .expect("the path is writable");
    }

    pub fn inspecting_a_missing_path_fails(platform: &impl Platform) {
        let root = tempfile::tempdir().expect("a temporary directory is created");
        let missing = root.path().join("missing");
        let error = platform
            .check_writable(&missing)
            .expect_err("the operation fails");
        assert!(
            matches!(error, WritableError::Io(Error { op: Op::Inspect, ref path, .. }) if *path == missing),
            "{error:?}"
        );
    }

    pub fn positioned_reads_share_a_file(platform: &impl Platform) {
        let root = tempfile::tempdir().expect("a temporary directory is created");
        let path = root.path().join("pack");
        let contents: Vec<u8> = (0..=u8::MAX).collect();
        fs::write(&path, &contents).expect("the file is written");
        let file = fs::File::open(&path).expect("the file opens");
        thread::scope(|scope| {
            for offset in [0_usize, 100, 200] {
                let (file, contents) = (&file, &contents);
                scope.spawn(move || {
                    let mut bytes = [0; 56];
                    let at = u64::try_from(offset).expect("the offset fits");
                    platform
                        .read_exact_at(file, &mut bytes, at)
                        .expect("the read succeeds");
                    assert_eq!(bytes, contents[offset..][..56]);
                });
            }
        });
        let mut past_the_end = [0; 2];
        let error = platform
            .read_exact_at(&file, &mut past_the_end, 255)
            .expect_err("the operation fails");
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    }

    /// Checks that a command in its own group is killed with what it started,
    /// and that killing a group with nothing left is not an error.
    pub fn process_groups_are_killed_whole(platform: &impl Processes) {
        let mut shell = Command::new("sh")
            .args(["-c", "sleep 60 & echo $!; wait"])
            .process_group(0)
            .stdout(Stdio::piped())
            .spawn()
            .expect("the shell starts");
        let mut started = String::new();
        BufReader::new(shell.stdout.take().expect("the shell's stdout is piped"))
            .read_line(&mut started)
            .expect("the shell prints the pid");
        platform
            .kill_group(shell.id())
            .expect("the group is killed");
        assert_eq!(shell.wait().expect("the shell is reaped").signal(), Some(9));
        let alive = || {
            let mut probe = Command::new("kill");
            probe.args(["-0", started.trim()]).stderr(Stdio::null());
            probe.status().expect("the probe runs").success()
        };
        let mut tries = 0;
        while alive() {
            tries += 1;
            assert!(tries < 100, "the sleep it started still runs");
            // wall-clock: polls the process, whose exit nothing signals to the test.
            thread::sleep(Duration::from_millis(10));
        }
        platform
            .kill_group(shell.id())
            .expect("the empty group is killed");
        assert!(platform.kill_group(1).is_err(), "not every process");
    }

    /// Checks that a group is never said to hold a file none of its processes
    /// holds. When unsure, a platform must return `false`.
    pub fn groups_never_hold_files_they_do_not_hold(platform: &impl Processes) {
        let dir = tempfile::tempdir().expect("a temporary directory is created");
        let path = dir.path().join("held");
        fs::write(&path, "").expect("the file is written");
        let mut other = Command::new("sleep")
            .arg("60")
            .process_group(0)
            .stdin(Stdio::null())
            .spawn()
            .expect("the process starts");
        assert!(
            !platform
                .group_holds(other.id(), &path)
                .expect("the group is inspected")
        );
        other.kill().expect("the process is killed");
        other.wait().expect("the process is reaped");
    }

    /// Checks that a lock a command inherits stays held while the command runs,
    /// after the process that started it let go of it.
    pub fn inherited_locks_are_held_by_what_holds_them(platform: &(impl Processes + FileLock)) {
        let dir = tempfile::tempdir().expect("a temporary directory is created");
        let path = dir.path().join("held");
        let held =
            LockedFile::open(platform, &path, LockMode::Exclusive).expect("the lock is taken");
        platform.inherit(&held).expect("the lock is inherited");
        let mut shell = Command::new("sh")
            .args(["-c", "sleep 60 & wait"])
            .process_group(0)
            .spawn()
            .expect("the shell starts");
        drop(held);
        let free = || {
            LockedFile::try_open(platform, &path, LockMode::Exclusive)
                .expect("the lock is probed")
                .is_some()
        };
        assert!(!free(), "the command holds it");
        platform
            .kill_group(shell.id())
            .expect("the group is killed");
        shell.wait().expect("the shell is reaped");
        let mut tries = 0;
        while !free() {
            tries += 1;
            assert!(tries < 100, "the sleep it started still holds it");
            // wall-clock: polls the lock, whose release nothing signals to the test.
            thread::sleep(Duration::from_millis(10));
        }
    }
}
