use super::test_support::*;
use super::*;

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
    // Save a valid UIDVALIDITY so the post-restart slow sync keeps the cache.
    worker.cache.update_imap_state(&mailbox()).unwrap();
    fs::rename(fixture.0.join("state"), fixture.0.join("state.saved")).unwrap();
    fs::create_dir(fixture.0.join("state")).unwrap();
    let fetches = fetch("UID 7 RFC822.SIZE 4 INTERNALDATE \"01-Jan-2020 00:00:00 +0000\" FLAGS ()");

    worker
        .save_message_in_maildir(fetches.iter().next().unwrap())
        .unwrap();

    let meta = worker.cache.get_uid(7).unwrap();
    assert_eq!(
        fs::read(worker.maildir.get_id(meta.id()).unwrap().path()).unwrap(),
        b"body"
    );
    assert_no_local_changes(&worker);

    // A restart with the older checkpoint must still find the committed mapping.
    drop(worker);
    fs::remove_dir(fixture.0.join("state")).unwrap();
    fs::rename(fixture.0.join("state.saved"), fixture.0.join("state")).unwrap();
    let mut worker = fixture.worker();
    assert_eq!(worker.cache.get_last_seen_uid(), 0);
    assert_eq!(worker.cache.get_uid(7).unwrap().id(), meta.id());
    assert_no_local_changes(&worker);

    // The stale checkpoint makes the next slow sync see UID 7 again, but it
    // must take the update path rather than downloading a second copy.
    let (mut imap, commands) = imap(
        "* 1 FETCH (UID 7 RFC822.SIZE 4 INTERNALDATE \"01-Jan-2020 00:00:00 +0000\" FLAGS ())\r\n\
         a2 OK fetched\r\n\
         * 1 FETCH (UID 7 RFC822.SIZE 4 INTERNALDATE \"01-Jan-2020 00:00:00 +0000\" FLAGS ())\r\n\
         a3 OK fetched\r\n",
    );
    worker
        .slow_sync_cache_from_imap(&mut imap, &mailbox())
        .unwrap();
    let commands = String::from_utf8(commands.lock().unwrap().clone()).unwrap();
    assert!(!commands.contains("BODY.PEEK"), "{commands}");
    assert_eq!(worker.cache.get_uid(7).unwrap().id(), meta.id());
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
