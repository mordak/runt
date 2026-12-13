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
fn upload_applies_server_flags_and_moves_to_cur() {
    for (local_flags, server_flags, expected) in [
        ("", "", ""),
        ("", "\\Flagged", "F"),
        ("FS", "\\Seen", "S"),
        ("FS", "\\Flagged", "F"),
    ] {
        let fixture = Fixture::new();
        let mut worker = fixture.worker();
        worker.cache.update_imap_state(&mailbox()).unwrap();
        let id = worker.maildir.save_message(b"line\n", local_flags).unwrap();
        let (mut imap, commands) = imap(&format!(
            "+ ready\r\na2 OK [APPENDUID 42 7] appended\r\n\
             * 1 FETCH (UID 7 RFC822.SIZE 6 INTERNALDATE \"01-Jan-2020 00:00:00 +0000\" FLAGS ({server_flags}))\r\n\
             a3 OK fetched\r\n"
        ));

        worker.sync_cache_from_maildir(&mut imap).unwrap();

        let local = worker.maildir.get_id(&id).unwrap();
        assert_eq!(
            local.path().parent().unwrap(),
            worker.maildir.path().join("cur")
        );
        assert_eq!(local.flags(), expected);
        assert_eq!(fs::read(local.path()).unwrap(), b"line\n");
        let meta = worker.cache.get_uid(7).unwrap();
        assert_eq!(meta.id(), id);
        assert_eq!(meta.flags(), expected);
        assert_eq!(meta.size(), 6);
        assert_no_local_changes(&worker);

        drop(worker);
        let mut worker = fixture.worker();
        assert_no_local_changes(&worker);
        worker.sync_cache_from_maildir(&mut imap).unwrap();
        let commands = String::from_utf8(commands.lock().unwrap().clone()).unwrap();
        assert_eq!(commands.matches(" APPEND ").count(), 1);
        assert!(!commands.contains("STORE"));
    }
}

#[test]
fn flag_changes_are_refetched_despite_different_message_sizes() {
    let fixture = Fixture::new();
    let mut worker = fixture.worker();
    let fetches =
        fetch("UID 7 RFC822.SIZE 6 INTERNALDATE \"01-Jan-2020 00:00:00 +0000\" FLAGS (\\Seen)");
    let meta = worker
        .save_message_in_maildir(fetches.iter().next().unwrap())
        .unwrap();

    // Local-only flags are ignored, as is the difference between body and SIZE.
    worker
        .maildir
        .set_flags_for_message(meta.id(), "PS")
        .unwrap();
    assert_no_local_changes(&worker);
    worker
        .maildir
        .set_flags_for_message(meta.id(), "F")
        .unwrap();
    // Local S -> F: expect +FLAGS (\Flagged) and -FLAGS (\Seen), then a refetch.
    let (mut imap, commands) = imap(
        "a2 OK stored\r\na3 OK stored\r\n\
         * 1 FETCH (UID 7 RFC822.SIZE 6 INTERNALDATE \"01-Jan-2020 00:00:00 +0000\" FLAGS (\\Flagged))\r\n\
         a4 OK fetched\r\n",
    );

    worker.sync_cache_from_maildir(&mut imap).unwrap();

    assert_eq!(worker.cache.get_uid(7).unwrap().flags(), "F");
    assert_eq!(worker.maildir.get_id(meta.id()).unwrap().flags(), "F");
    assert_no_local_changes(&worker);
    let commands = String::from_utf8(commands.lock().unwrap().clone()).unwrap();
    assert!(
        commands.contains("UID STORE 7 +FLAGS (\\Flagged)"),
        "{commands}"
    );
    assert!(
        commands.contains("UID STORE 7 -FLAGS (\\Seen)"),
        "{commands}"
    );
    assert!(commands.contains("UID FETCH 7"));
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

    // The stale checkpoint makes the next slow sync see UID 7 again, but it
    // must take the update path rather than downloading a second copy.
    let (mut remote, commands) = self::imap(
        "* 1 FETCH (UID 7 RFC822.SIZE 4 INTERNALDATE \"01-Jan-2020 00:00:00 +0000\" FLAGS ())\r\n\
         a2 OK fetched\r\n\
         * 1 FETCH (UID 7 RFC822.SIZE 4 INTERNALDATE \"01-Jan-2020 00:00:00 +0000\" FLAGS ())\r\n\
         a3 OK fetched\r\n",
    );
    worker
        .slow_sync_cache_from_imap(&mut remote, &mailbox())
        .unwrap();
    let commands = String::from_utf8(commands.lock().unwrap().clone()).unwrap();
    assert!(!commands.contains("BODY.PEEK"), "{commands}");
    assert_eq!(worker.cache.get_uid(7).unwrap().id(), id);
    assert_eq!(
        fs::read(worker.maildir.get_id(&id).unwrap().path()).unwrap(),
        b"body"
    );
    assert_no_local_changes(&worker);
}

#[test]
fn rejected_upload_preserves_local_file() {
    let fixture = Fixture::new();
    let mut worker = fixture.worker();
    worker.cache.update_imap_state(&mailbox()).unwrap();
    let id = worker.maildir.save_message(b"body", "").unwrap();
    let (mut imap, _) = imap("+ ready\r\na2 NO quota exceeded\r\n");

    let error = worker.sync_cache_from_maildir(&mut imap).unwrap_err();

    assert!(error.contains("quota exceeded"), "{error}");
    assert_eq!(
        fs::read(worker.maildir.get_id(&id).unwrap().path()).unwrap(),
        b"body"
    );
    assert!(worker.cache.get_known_uids().unwrap().is_empty());

    // The kept file is still uncached, so the next sync must retry the upload.
    let (mut imap, commands) = self::imap(
        "+ ready\r\na2 OK [APPENDUID 42 7] appended\r\n\
         * 1 FETCH (UID 7 RFC822.SIZE 4 INTERNALDATE \"01-Jan-2020 00:00:00 +0000\" FLAGS ())\r\n\
         a3 OK fetched\r\n",
    );
    worker.sync_cache_from_maildir(&mut imap).unwrap();
    let commands = String::from_utf8(commands.lock().unwrap().clone()).unwrap();
    assert_eq!(commands.matches(" APPEND ").count(), 1, "{commands}");
    assert_eq!(worker.cache.get_uid(7).unwrap().id(), id);
    assert_eq!(
        fs::read(worker.maildir.get_id(&id).unwrap().path()).unwrap(),
        b"body"
    );
    assert_no_local_changes(&worker);
}

#[test]
fn uploaded_message_is_removed_when_metadata_is_unusable() {
    // (response, whether a UID FETCH should be attempted after the APPEND)
    for (response, expect_fetch) in [
        ("+ ready\r\na2 OK appended\r\n", false),
        ("+ ready\r\na2 OK [APPENDUID 43 7] appended\r\n", false),
        ("+ ready\r\na2 OK [APPENDUID 42 7:8] appended\r\n", false),
        ("+ ready\r\na2 OK [APPENDUID 42 7,8] appended\r\n", false),
        (
            "+ ready\r\na2 OK [APPENDUID 42 7] appended\r\na3 NO fetch failed\r\n",
            true,
        ),
        (
            "+ ready\r\na2 OK [APPENDUID 42 7] appended\r\na3 OK fetched\r\n",
            true,
        ),
        (
            "+ ready\r\na2 OK [APPENDUID 42 7] appended\r\n\
             * 1 FETCH (UID 7 FLAGS ())\r\na3 OK fetched\r\n",
            true,
        ),
        (
            "+ ready\r\na2 OK [APPENDUID 42 7] appended\r\n\
             * 1 FETCH (UID 99 RFC822.SIZE 4 INTERNALDATE \"01-Jan-2020 00:00:00 +0000\" FLAGS ())\r\na3 OK fetched\r\n",
            true,
        ),
    ] {
        let fixture = Fixture::new();
        let mut worker = fixture.worker();
        worker.cache.update_imap_state(&mailbox()).unwrap();
        let id = worker.maildir.save_message(b"body", "").unwrap();
        let (mut imap, commands) = imap(response);

        worker.sync_cache_from_maildir(&mut imap).unwrap();

        assert!(worker.maildir.get_id(&id).is_err(), "{response}");
        assert!(worker.cache.get_known_uids().unwrap().is_empty());
        assert_eq!(worker.cache.get_last_seen_uid(), 0);
        assert_no_local_changes(&worker);
        drop(worker);
        let mut worker = fixture.worker();
        worker.sync_cache_from_maildir(&mut imap).unwrap();
        let commands = String::from_utf8(commands.lock().unwrap().clone()).unwrap();
        assert_eq!(commands.matches(" APPEND ").count(), 1);
        assert!(!commands.contains("STORE"));
        assert_eq!(
            commands.contains("UID FETCH"),
            expect_fetch,
            "{response}\n{commands}"
        );
    }
}

#[test]
fn failed_upload_cache_insert_falls_back_to_download() {
    let fixture = Fixture::new();
    let mut worker = fixture.worker();
    worker.cache.update_imap_state(&mailbox()).unwrap();
    let id = worker.maildir.save_message(b"body", "").unwrap();
    let db = rusqlite::Connection::open(fixture.0.join("db.sqlite")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_insert BEFORE INSERT ON v1 BEGIN
         SELECT RAISE(FAIL, 'injected insert failure'); END;",
    )
    .unwrap();
    let (mut imap, commands) = imap(
        "+ ready\r\na2 OK [APPENDUID 42 7] appended\r\n\
         * 1 FETCH (UID 7 RFC822.SIZE 4 INTERNALDATE \"01-Jan-2020 00:00:00 +0000\" FLAGS ())\r\n\
         a3 OK fetched\r\n",
    );
    worker.sync_cache_from_maildir(&mut imap).unwrap();
    assert!(worker.maildir.get_id(&id).is_err());
    assert!(worker.cache.get_known_uids().unwrap().is_empty());
    assert_eq!(worker.cache.get_last_seen_uid(), 0);
    assert_no_local_changes(&worker);
    let commands = String::from_utf8(commands.lock().unwrap().clone()).unwrap();
    assert_eq!(commands.matches(" APPEND ").count(), 1);

    db.execute_batch("DROP TRIGGER fail_insert;").unwrap();
    let (mut imap, commands) = self::imap(
        "* 1 FETCH (UID 7 RFC822.SIZE 4 INTERNALDATE \"01-Jan-2020 00:00:00 +0000\" FLAGS () BODY[] {4}\r\nbody)\r\n\
         a2 OK fetched\r\n",
    );
    worker.cache_message_for_uid(&mut imap, 7).unwrap();
    let meta = worker.cache.get_uid(7).unwrap();
    assert_eq!(
        fs::read(worker.maildir.get_id(meta.id()).unwrap().path()).unwrap(),
        b"body"
    );
    worker.sync_cache_from_maildir(&mut imap).unwrap();
    assert_no_local_changes(&worker);
    let commands = String::from_utf8(commands.lock().unwrap().clone()).unwrap();
    assert!(!commands.contains(" APPEND "));
}
