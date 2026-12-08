use super::*;
use std::io::{Cursor, Read, Write};
use std::path::PathBuf;

// Parse real FETCH responses without connecting to a server.
fn fetch(attributes: &str) -> Fetches {
    #[derive(Debug)]
    struct Replay(Cursor<Vec<u8>>);
    impl Read for Replay {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            self.0.read(buffer)
        }
    }
    impl Write for Replay {
        fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
            Ok(buffer.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let responses = format!(
        "a1 OK login\r\n* 1 FETCH ({attributes} BODY[] {{4}}\r\nbody)\r\na2 OK fetched\r\n"
    );
    imap::Client::new(Replay(Cursor::new(responses.into_bytes())))
        .login("test", "test")
        .unwrap()
        .uid_fetch("7", "(UID RFC822.SIZE INTERNALDATE FLAGS BODY.PEEK[])")
        .unwrap()
}

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "runt-download-test-{}-{}",
            std::process::id(),
            nonce
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn worker(&self) -> SyncDir {
        let config = Account {
            account: "test".into(),
            server: "unused.invalid".into(),
            port: Some(993),
            username: "test".into(),
            maildir: self.0.to_str().unwrap().into(),
            password: Some("test".into()),
            password_command: None,
            exclude: None,
            idle: Some(vec![]),
            max_concurrency: None,
        };
        let (sender, receiver) = channel();
        SyncDir {
            cache: Cache::for_test(&self.0),
            maildir: Maildir::new(&config.maildir, &config.account, "INBOX").unwrap(),
            config,
            mailbox: "INBOX".into(),
            sender,
            receiver,
            idlethread: None,
            fsthread: None,
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn assert_no_local_changes(worker: &SyncDir) {
    let mut ids = worker.cache.get_known_ids().unwrap();
    let (new, changed) = worker.maildir.get_updates(&mut ids).unwrap();
    assert!(
        new.is_empty(),
        "uncached downloads would be uploaded as new mail"
    );
    assert!(changed.is_empty());
    assert!(
        ids.is_empty(),
        "missing cached files would be deleted from IMAP"
    );
}

#[test]
fn failed_insert_removes_download_before_retry() {
    for flags in ["", "\\Seen"] {
        let fixture = Fixture::new();
        let mut worker = fixture.worker();
        let db = rusqlite::Connection::open(fixture.0.join("db.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TRIGGER fail_insert BEFORE INSERT ON v1 BEGIN
             SELECT RAISE(FAIL, 'injected insert failure'); END;",
        )
        .unwrap();
        let fetches = fetch(&format!(
            "UID 7 RFC822.SIZE 4 INTERNALDATE \"01-Jan-2020 00:00:00 +0000\" FLAGS ({flags})"
        ));
        let message = fetches.iter().next().unwrap();

        let error = worker.save_message_in_maildir(message).unwrap_err();

        assert!(error.contains("injected insert failure"), "{error}");
        assert!(worker.cache.get_known_uids().unwrap().is_empty());
        assert_eq!(worker.cache.get_last_seen_uid(), 0);
        assert_no_local_changes(&worker);

        db.execute_batch("DROP TRIGGER fail_insert;").unwrap();
        let meta = worker.save_message_in_maildir(message).unwrap();
        assert_eq!(worker.cache.get_known_uids().unwrap(), HashSet::from([7]));
        assert_eq!(worker.cache.get_last_seen_uid(), 7);
        assert_eq!(
            fs::read(worker.maildir.get_id(meta.id()).unwrap().path()).unwrap(),
            b"body"
        );
        assert_no_local_changes(&worker);
    }
}

#[test]
fn duplicate_uid_insert_preserves_original_download() {
    let fixture = Fixture::new();
    let mut worker = fixture.worker();
    let fetches = fetch("UID 7 RFC822.SIZE 4 INTERNALDATE \"01-Jan-2020 00:00:00 +0000\" FLAGS ()");
    let message = fetches.iter().next().unwrap();
    let original = worker.save_message_in_maildir(message).unwrap();

    let error = worker.save_message_in_maildir(message).unwrap_err();

    assert!(error.contains("UNIQUE constraint failed"), "{error}");
    assert_eq!(worker.cache.get_uid(7).unwrap().id(), original.id());
    assert_eq!(
        fs::read(worker.maildir.get_id(original.id()).unwrap().path()).unwrap(),
        b"body"
    );
    assert_no_local_changes(&worker);
}

#[test]
fn checkpoint_failure_preserves_committed_mapping_and_file() {
    let fixture = Fixture::new();
    let mut worker = fixture.worker();
    fs::rename(fixture.0.join("state"), fixture.0.join("state.saved")).unwrap();
    fs::create_dir(fixture.0.join("state")).unwrap();
    let fetches = fetch("UID 7 RFC822.SIZE 4 INTERNALDATE \"01-Jan-2020 00:00:00 +0000\" FLAGS ()");

    assert!(
        worker
            .save_message_in_maildir(fetches.iter().next().unwrap())
            .is_err()
    );

    let meta = worker.cache.get_uid(7).unwrap();
    assert_eq!(
        fs::read(worker.maildir.get_id(meta.id()).unwrap().path()).unwrap(),
        b"body"
    );
    assert_no_local_changes(&worker);
}

#[test]
fn incomplete_metadata_does_not_leave_an_uncached_download() {
    let fixture = Fixture::new();
    let mut worker = fixture.worker();
    let fetches = fetch("UID 7 FLAGS ()");

    let error = worker
        .save_message_in_maildir(fetches.iter().next().unwrap())
        .unwrap_err();

    assert!(error.contains("No SIZE"), "{error}");
    assert!(worker.cache.get_known_uids().unwrap().is_empty());
    assert_no_local_changes(&worker);
}
