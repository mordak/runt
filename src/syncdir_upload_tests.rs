use super::test_support::*;
use super::*;

#[test]
fn upload_keeps_local_file_and_persists_uid_mapping() {
    let fixture = Fixture::new();
    let mut worker = fixture.worker();
    worker.cache.update_imap_state(&mailbox()).unwrap();
    let id = worker.maildir.save_message(b"body", "FS").unwrap();
    let path = worker.maildir.get_id(&id).unwrap().path().clone();
    let (mut imap, commands) = imap(
        "+ ready\r\na2 OK [APPENDUID 42 7] appended\r\n\
         * 2 FETCH (UID 99 RFC822.SIZE 12 INTERNALDATE \"02-Jan-2020 00:00:00 +0000\" FLAGS ())\r\n\
         * 1 FETCH (UID 7 FLAGS (\\Flagged \\Seen))\r\n\
         * 1 FETCH (UID 7 RFC822.SIZE 4 INTERNALDATE \"01-Jan-2020 00:00:00 +0000\" FLAGS (\\Flagged \\Seen))\r\n\
         a3 OK fetched\r\n",
    );

    worker.sync_cache_from_maildir(&mut imap).unwrap();

    assert_eq!(fs::read(&path).unwrap(), b"body");
    assert_eq!(worker.maildir.get_id(&id).unwrap().path(), &path);
    let meta = worker.cache.get_uid(7).unwrap();
    assert_eq!(meta.id(), id);
    assert_eq!(meta.size(), 4);
    assert_eq!(meta.flags(), "FS");
    assert_eq!(meta.internal_date_millis(), 1_577_836_800_000);
    assert_eq!(worker.cache.get_last_seen_uid(), 7);
    assert!(!worker.should_idle());

    // A restart must retain the association and must not APPEND the file again.
    drop(worker);
    let mut worker = fixture.worker();
    assert_eq!(worker.cache.get_uid(7).unwrap().id(), id);
    worker.sync_cache_from_maildir(&mut imap).unwrap();
    let commands = String::from_utf8(commands.lock().unwrap().clone()).unwrap();
    assert_eq!(commands.matches(" APPEND ").count(), 1);
    assert!(commands.contains("UID FETCH 7 (UID RFC822.SIZE INTERNALDATE FLAGS)"));

    // The next server-to-local sync must also keep the original file and ID.
    let (mut remote, commands) = self::imap(
        "* 1 FETCH (UID 7 RFC822.SIZE 4 INTERNALDATE \"01-Jan-2020 00:00:00 +0000\" FLAGS (\\Flagged \\Seen))\r\n\
         a2 OK fetched\r\n\
         * 1 FETCH (UID 7 RFC822.SIZE 4 INTERNALDATE \"01-Jan-2020 00:00:00 +0000\" FLAGS (\\Flagged \\Seen))\r\n\
         a3 OK fetched\r\n",
    );
    worker
        .slow_sync_cache_from_imap(&mut remote, &mailbox())
        .unwrap();
    worker.sync_cache_from_maildir(&mut remote).unwrap();
    assert_eq!(worker.maildir.get_id(&id).unwrap().path(), &path);
    assert_eq!(fs::read(path).unwrap(), b"body");
    let commands = String::from_utf8(commands.lock().unwrap().clone()).unwrap();
    assert!(!commands.contains("BODY.PEEK"));
    assert!(!commands.contains("APPEND"));
}

#[test]
fn upload_checkpoint_failure_preserves_mapping_and_file() {
    let fixture = Fixture::new();
    let mut worker = fixture.worker();
    worker.cache.update_imap_state(&mailbox()).unwrap();
    let id = worker.maildir.save_message(b"body", "").unwrap();
    fs::rename(fixture.0.join("state"), fixture.0.join("state.saved")).unwrap();
    fs::create_dir(fixture.0.join("state")).unwrap();
    let (mut imap, commands) = imap(
        "+ ready\r\na2 OK [APPENDUID 42 7] appended\r\n\
         * 1 FETCH (UID 7 RFC822.SIZE 4 INTERNALDATE \"01-Jan-2020 00:00:00 +0000\" FLAGS ())\r\n\
         a3 OK fetched\r\n",
    );

    // The final maildir timestamp write still fails, but that must not undo the
    // upload or treat the successful cache insert as a reason to delete the file.
    assert!(worker.sync_cache_from_maildir(&mut imap).is_err());
    assert_eq!(worker.cache.get_uid(7).unwrap().id(), id);
    assert_no_local_changes(&worker);

    drop(worker);
    fs::remove_dir(fixture.0.join("state")).unwrap();
    fs::rename(fixture.0.join("state.saved"), fixture.0.join("state")).unwrap();
    let mut worker = fixture.worker();
    assert_eq!(worker.cache.get_last_seen_uid(), 0);
    worker.sync_cache_from_maildir(&mut imap).unwrap();
    assert_eq!(
        fs::read(worker.maildir.get_id(&id).unwrap().path()).unwrap(),
        b"body"
    );
    let commands = String::from_utf8(commands.lock().unwrap().clone()).unwrap();
    assert_eq!(commands.matches(" APPEND ").count(), 1);
}

#[test]
fn upload_preserves_local_file_on_error() {
    for (response, expected_error) in [
        ("+ ready\r\na2 NO quota exceeded\r\n", "quota exceeded"),
        ("+ ready\r\na2 OK appended\r\n", "UIDVALIDITY"),
        (
            "+ ready\r\na2 OK [APPENDUID 43 7] appended\r\n",
            "UIDVALIDITY",
        ),
        (
            "+ ready\r\na2 OK [APPENDUID 42 7:8] appended\r\n",
            "single UID",
        ),
        (
            "+ ready\r\na2 OK [APPENDUID 42 7] appended\r\na3 NO fetch failed\r\n",
            "fetch failed",
        ),
        (
            "+ ready\r\na2 OK [APPENDUID 42 7] appended\r\n\
             * 1 FETCH (UID 7 FLAGS ())\r\na3 OK fetched\r\n",
            "No complete metadata",
        ),
        (
            "+ ready\r\na2 OK [APPENDUID 42 7] appended\r\n\
             * 1 FETCH (UID 99 RFC822.SIZE 4 INTERNALDATE \"01-Jan-2020 00:00:00 +0000\" FLAGS ())\r\na3 OK fetched\r\n",
            "No complete metadata",
        ),
    ] {
        let fixture = Fixture::new();
        let mut worker = fixture.worker();
        worker.cache.update_imap_state(&mailbox()).unwrap();
        let id = worker.maildir.save_message(b"body", "").unwrap();
        let (mut imap, _) = imap(response);

        let error = worker.sync_cache_from_maildir(&mut imap).unwrap_err();

        assert!(error.contains(expected_error), "{error}");
        assert_eq!(
            fs::read(worker.maildir.get_id(&id).unwrap().path()).unwrap(),
            b"body"
        );
        assert!(worker.cache.get_known_uids().unwrap().is_empty());
        assert_eq!(worker.cache.get_last_seen_uid(), 0);
    }
}
