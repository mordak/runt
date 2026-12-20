use std::fs::{File, OpenOptions, TryLockError};
use std::path::Path;

/// Serializes lock acquisition in tests against spawning child processes.
///
/// A spawned child shares every open file description of the parent from the
/// fork until its exec closes the close-on-exec descriptors. A flock() belongs
/// to the file description, so during that window a child spawned by one test
/// keeps alive a lock that another test has just dropped, and the second test
/// fails to reacquire it. `acquire` holds this for reading and test spawns hold
/// it for writing until `spawn()` returns, which is after the child has exec'd.
#[cfg(test)]
pub(crate) static SPAWN_GUARD: std::sync::RwLock<()> = std::sync::RwLock::new(());

/// Hold an exclusive lock until the returned file is dropped (or the process exits).
pub fn acquire(directory: &Path) -> Result<File, String> {
    #[cfg(test)]
    let _spawn_guard = SPAWN_GUARD.read().unwrap_or_else(|e| e.into_inner());
    let path = directory.join(".runt.lock");
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(|e| format!("Cannot open mailbox lock {}: {}", path.display(), e))?;
    file.try_lock().map_err(|e| match e {
        TryLockError::WouldBlock => format!(
            "Mailbox is already in use by another runt instance: {}",
            directory.display()
        ),
        TryLockError::Error(e) => {
            format!("Cannot lock mailbox {}: {}", directory.display(), e)
        }
    })?;
    // Keep the lock file on disk: unlinking it lets another process lock a
    // different inode while an existing owner still holds the original lock.
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::path::PathBuf;
    use std::process::{Child, Command, Output, Stdio};
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "runt-lock-test-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).ok();
        }
    }

    fn child(directory: &Path, mode: &str) -> Command {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", "mailbox_lock::tests::lock_child", "--nocapture"])
            .env("RUNT_TEST_LOCK_DIR", directory)
            .env("RUNT_TEST_LOCK_MODE", mode);
        command
    }

    /// Spawn while no other test thread can take a lock; see `SPAWN_GUARD`.
    fn spawn(command: &mut Command) -> Child {
        let _guard = SPAWN_GUARD.write().unwrap_or_else(|e| e.into_inner());
        command.spawn().unwrap()
    }

    fn run(mut command: Command) -> Output {
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        spawn(&mut command).wait_with_output().unwrap()
    }

    #[test]
    fn lock_child() {
        let Some(directory) = std::env::var_os("RUNT_TEST_LOCK_DIR") else {
            return;
        };
        let mode = std::env::var("RUNT_TEST_LOCK_MODE").unwrap();
        if mode == "blocked" {
            assert!(
                acquire(Path::new(&directory))
                    .unwrap_err()
                    .contains("already in use")
            );
            return;
        }
        let _lock = acquire(Path::new(&directory)).unwrap();
        if mode == "hold" {
            println!("LOCKED");
            std::io::stdout().flush().unwrap();
            let mut line = String::new();
            std::io::stdin().read_line(&mut line).unwrap();
        }
    }

    #[test]
    fn excludes_other_processes_until_dropped() {
        let dir = TestDir::new();
        let lock = acquire(&dir.0).unwrap();
        assert!(acquire(&dir.0).is_err());
        let output = run(child(&dir.0, "blocked"));
        assert!(output.status.success(), "{:?}", output);

        // Different mailboxes can still synchronize concurrently.
        let other = TestDir::new();
        let _other_lock = acquire(&other.0).unwrap();
        drop(lock);
        assert!(dir.0.join(".runt.lock").exists());
        let output = run(child(&dir.0, "probe"));
        assert!(output.status.success(), "{:?}", output);
        // Normal process exit releases the lock too.
        let _lock = acquire(&dir.0).unwrap();
    }

    #[test]
    fn killed_process_releases_lock() {
        let dir = TestDir::new();
        let mut process = spawn(
            child(&dir.0, "hold")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped()),
        );
        let mut output = BufReader::new(process.stdout.take().unwrap());
        let mut line = String::new();
        loop {
            assert_ne!(
                output.read_line(&mut line).unwrap(),
                0,
                "child did not lock"
            );
            if line.trim() == "LOCKED" {
                break;
            }
            line.clear();
        }
        let blocked = acquire(&dir.0).is_err();
        process.kill().unwrap();
        process.wait().unwrap();
        assert!(blocked);
        let _lock = acquire(&dir.0).unwrap();
    }

    #[test]
    fn maildir_holds_lock_for_its_lifetime() {
        use crate::maildirw::Maildir;

        let dir = TestDir::new();
        let root = dir.0.to_str().unwrap();
        let maildir = Maildir::new(root, "account", "INBOX").unwrap();
        assert!(Maildir::new(root, "account", "INBOX").is_err());
        let _other = Maildir::new(root, "account", "Archive").unwrap();
        drop(maildir);
        let _maildir = Maildir::new(root, "account", "INBOX").unwrap();
    }

    #[test]
    fn lock_open_errors_are_reported() {
        let dir = TestDir::new();
        std::fs::create_dir(dir.0.join(".runt.lock")).unwrap();
        assert!(
            acquire(&dir.0)
                .unwrap_err()
                .contains("Cannot open mailbox lock")
        );
    }
}
