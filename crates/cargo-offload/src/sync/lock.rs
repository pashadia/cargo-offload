//! The lock that gives the calls of one worktree their turn at its snapshot
//! state: the tool index, the join index, and the folder of the source
//! indexes (`docs/sync.md`, section "Parallel calls of one worktree").

use std::{
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, Seek, Write},
    path::Path,
    process::{self, Stdio},
    sync::mpsc::{self, RecvTimeoutError},
    thread,
    time::Duration,
};

use super::snapshot::SnapshotError;

/// How long a call waits for the call before it.
#[derive(Clone, Copy, Debug)]
pub struct Patience {
    /// The wait after which the user hears of it.
    notice: Duration,
    /// The wait after the notice that ends the call with an error.
    deadline: Duration,
}

impl Patience {
    /// The patience of a Cargo command. Another call holds the lock for
    /// some milliseconds, or for the time that git needs to hash the whole
    /// worktree the first time, so only a holder that hangs reaches the
    /// deadline.
    pub const CALL: Self = Self::new(Duration::from_secs(1), Duration::from_secs(300));

    pub(super) const fn new(notice: Duration, deadline: Duration) -> Self {
        Self { notice, deadline }
    }
}

/// The turn of one call at the snapshot state of its worktree.
///
/// It is a `flock(2)` lock, which the kernel releases when the last process
/// with the open file exits, however it ends. Each git child of the
/// snapshot gets the open file as its standard input ([`Self::stdin`]), so
/// when the call dies and leaves a git child behind, the next call waits
/// for that child too.
#[derive(Debug)]
pub struct SnapshotLock {
    file: File,
}

impl SnapshotLock {
    /// Takes the lock file `path`, which it creates when it is missing.
    /// When another call still holds it after the notice time of
    /// `patience`, `on_wait` hears the process ID of that call, if known.
    pub(super) fn acquire(
        path: &Path,
        patience: Patience,
        on_wait: impl FnOnce(Option<u32>),
    ) -> Result<Self, SnapshotError> {
        let lock_error = |source| SnapshotError::Io {
            action: "lock the snapshot state",
            path: path.to_path_buf(),
            source,
        };
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .map_err(lock_error)?;
        let mut file = match file.try_lock() {
            Ok(()) => file,
            Err(TryLockError::Error(source)) => return Err(lock_error(source)),
            Err(TryLockError::WouldBlock) => wait(file, patience, || on_wait(holder(path)))
                .map_err(lock_error)?
                .ok_or_else(|| SnapshotError::Busy {
                    path: path.to_path_buf(),
                    holder: holder(path),
                    waited: patience.notice + patience.deadline,
                })?,
        };
        // Only messages name the process, so a failed write changes nothing.
        let _ = file
            .set_len(0)
            .and_then(|()| file.rewind())
            .and_then(|()| writeln!(file, "{}", process::id()));
        Ok(Self { file })
    }

    /// The standard input of a git child that works on the snapshot state.
    /// These children read no input; the open file keeps the lock while the
    /// child runs.
    pub(super) fn stdin(&self) -> io::Result<Stdio> {
        self.file.try_clone().map(Stdio::from)
    }
}

/// Waits for the lock of `file`; `None` after the deadline. `flock(2)` has
/// no deadline of its own, so a thread waits for it. When that thread gets
/// the lock after the deadline, nobody receives the file, and dropping it
/// releases the lock.
fn wait(file: File, patience: Patience, on_wait: impl FnOnce()) -> io::Result<Option<File>> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let locked = file.lock().map(|()| file);
        let _ = sender.send(locked);
    });
    let locked = receiver
        .recv_timeout(patience.notice)
        .or_else(|error| match error {
            RecvTimeoutError::Timeout => {
                on_wait();
                receiver.recv_timeout(patience.deadline)
            }
            RecvTimeoutError::Disconnected => Err(error),
        });
    match locked {
        Ok(locked) => locked.map(Some),
        Err(RecvTimeoutError::Timeout) => Ok(None),
        Err(RecvTimeoutError::Disconnected) => {
            unreachable!("the thread sends its result before it ends")
        }
    }
}

/// The process ID that the holder wrote into the lock file `path`.
fn holder(path: &Path) -> Option<u32> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}
