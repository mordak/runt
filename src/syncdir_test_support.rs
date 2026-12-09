use super::*;
use std::io::{Cursor, Read, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

struct Replay {
    responses: Cursor<Vec<u8>>,
    commands: Arc<Mutex<Vec<u8>>>,
}

impl Read for Replay {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        self.responses.read(buffer)
    }
}

impl Write for Replay {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.commands.lock().unwrap().extend_from_slice(buffer);
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl imap::extensions::idle::SetReadTimeout for Replay {
    fn set_read_timeout(&mut self, _: Option<Duration>) -> imap::error::Result<()> {
        Ok(())
    }
}

fn session(responses: &str) -> (imap::Session<imap::Connection>, Arc<Mutex<Vec<u8>>>) {
    let commands = Arc::new(Mutex::new(Vec::new()));
    let stream: imap::Connection = Box::new(Replay {
        responses: Cursor::new(format!("a1 OK login\r\n{responses}").into_bytes()),
        commands: commands.clone(),
    });
    let session = imap::Client::new(stream).login("test", "test").unwrap();
    (session, commands)
}

pub(super) struct Fixture(pub(super) PathBuf);

impl Fixture {
    pub(super) fn new() -> Self {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path =
            std::env::temp_dir().join(format!("runt-sync-test-{}-{}", std::process::id(), nonce));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    pub(super) fn worker(&self) -> SyncDir {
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

pub(super) fn mailbox() -> Mailbox {
    let mut mailbox = Mailbox::default();
    mailbox.uid_validity = Some(42);
    mailbox.uid_next = Some(7);
    mailbox.highest_mod_seq = Some(1);
    mailbox
}

pub(super) fn imap(responses: &str) -> (Imap, Arc<Mutex<Vec<u8>>>) {
    let (session, commands) = session(responses);
    (Imap::for_test(session, "INBOX"), commands)
}

// Parse real FETCH responses without connecting to a server.
pub(super) fn fetch(attributes: &str) -> Fetches {
    let responses = format!("* 1 FETCH ({attributes} BODY[] {{4}}\r\nbody)\r\na2 OK fetched\r\n");
    let (mut session, _) = session(&responses);
    session
        .uid_fetch("7", "(UID RFC822.SIZE INTERNALDATE FLAGS BODY.PEEK[])")
        .unwrap()
}

pub(super) fn assert_no_local_changes(worker: &SyncDir) {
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
