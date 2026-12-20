use crate::cache::Cache;
use crate::cache::MessageMeta;
use crate::cache::SyncFlags;
use crate::cache::maildir_flags_from_imap;
use crate::config::Account;
use crate::imapw::{FetchResult, Imap, UidResult};
use crate::maildirw::Maildir;
use chrono::prelude::*;
use imap::types::{Fetch, Fetches, Mailbox, Uid, UnsolicitedResponse};
use notify_debouncer_full::notify::event::{Event, EventKind, ModifyKind};
use notify_debouncer_full::notify::{self, Config, PollWatcher, RecursiveMode};
use notify_debouncer_full::{DebounceEventResult, Debouncer, NoCache, new_debouncer_opt};
use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::sync::mpsc::{Receiver, RecvError, Sender, TryRecvError, channel};
use std::thread::{JoinHandle, sleep, spawn};
use std::time::Duration;
use std::vec::Vec;

/// A enum used to pass messages between threads.
#[derive(Debug)]
pub enum SyncMessage {
    Exit,
    ImapChanged,
    ImapError(String),
    MaildirChanged,
    MaildirError(String),
}

/// Check if a file system event from the watcher on the Maildir at `root`
/// represents a change to the messages in that Maildir.
///
/// Platforms report changes differently: macOS (FSEvents) reports a Write
/// on the new/ or cur/ directory itself, while Linux (inotify) only reports
/// Create / Rename / Remove events for the message files. We accept either,
/// but only in new/ and cur/: files in tmp/ are still being delivered and
/// will be renamed into new/ or cur/ when complete, and anything deeper is
/// a separate (nested) mailbox that this sync does not cover. Access and
/// metadata-only (e.g. chmod) events do not change messages and are ignored.
fn is_maildir_change(event: &Event, root: &Path) -> bool {
    if event.need_rescan() {
        return true;
    }
    let new = root.join("new");
    let cur = root.join("cur");
    let relevant =
        |p: &Path| p == new || p == cur || matches!(p.parent(), Some(d) if d == new || d == cur);
    match event.kind {
        EventKind::Access(_) | EventKind::Modify(ModifyKind::Metadata(_)) => false,
        _ => event.paths.iter().any(|p| relevant(p)),
    }
}

/// How long the Maildir watcher waits for changes to settle before
/// reporting them, and how often the polling watcher scans the Maildir.
const MAILDIR_WATCH_DELAY: Duration = Duration::from_secs(10);

/// Start watching the Maildir at `root` with the platform's native watcher,
/// reporting debounced events to `tx`. The watch lasts until the returned
/// value is dropped.
#[cfg(not(any(
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
)))]
fn watch_maildir(
    root: &Path,
    delay: Duration,
    tx: Sender<DebounceEventResult>,
) -> notify::Result<Debouncer<notify::RecommendedWatcher, notify_debouncer_full::RecommendedCache>>
{
    let mut watcher = notify_debouncer_full::new_debouncer(delay, None, tx)?;
    watcher.watch(root, RecursiveMode::Recursive)?;
    Ok(watcher)
}

/// Start watching the Maildir at `root` by polling, reporting debounced
/// events to `tx`. The watch lasts until the returned value is dropped.
///
/// notify's native backend on the BSDs is kqueue, which holds an open file
/// descriptor for every watched file. That runs out of descriptors on any
/// sizable Maildir ("Too many open files"), so poll there instead.
#[cfg(any(
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
fn watch_maildir(
    root: &Path,
    delay: Duration,
    tx: Sender<DebounceEventResult>,
) -> notify::Result<Debouncer<PollWatcher, NoCache>> {
    poll_maildir(root, delay, tx)
}

/// Watch the Maildir at `root` by scanning its new/ and cur/ directories
/// every `delay`. This holds no file descriptors open between scans.
///
/// Only new/ and cur/ are scanned: messages are only ever added, renamed or
/// removed there, and every such change alters the directory listing, which
/// the poller compares between scans. tmp/ and nested mailboxes are skipped,
/// as is_maildir_change() would ignore them anyway.
#[cfg_attr(
    not(any(
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    )),
    allow(dead_code)
)]
fn poll_maildir(
    root: &Path,
    delay: Duration,
    tx: Sender<DebounceEventResult>,
) -> notify::Result<Debouncer<PollWatcher, NoCache>> {
    let config = Config::default().with_poll_interval(delay);
    let mut watcher = new_debouncer_opt(delay, None, tx, NoCache::new(), config)?;
    for dir in ["new", "cur"] {
        watcher.watch(root.join(dir), RecursiveMode::NonRecursive)?;
    }
    Ok(watcher)
}

/// A struct representing a single mailbox to synchronize
/// including the IMAP side and corresponding Maildir
pub struct SyncDir {
    pub config: Account,
    pub mailbox: String,
    pub sender: Sender<SyncMessage>,
    receiver: Receiver<SyncMessage>,
    cache: Cache,
    maildir: Maildir,
    idlethread: Option<JoinHandle<()>>,
    fsthread: Option<JoinHandle<()>>,
}

impl SyncDir {
    /// Make a new SyncDir from the given config and mailbox name
    pub fn new(config: &Account, mailbox: String) -> Result<SyncDir, String> {
        let myconfig = config.clone();
        let cache = Cache::new(&myconfig.account, &mailbox)?;
        let maildir = Maildir::new(&myconfig.maildir, &myconfig.account, &mailbox)?;
        let (sender, receiver) = channel();
        Ok(SyncDir {
            config: myconfig,
            mailbox,
            sender,
            receiver,
            cache,
            maildir,
            idlethread: None,
            fsthread: None,
        })
    }

    /// Log a message to the console
    fn log(&self, msg: &str) {
        println!(
            "{} {}/{}: {}",
            Local::now().format("%Y-%m-%d %H:%M:%S"),
            self.config.account,
            self.mailbox,
            msg
        );
    }

    /// Log an error message to the console
    fn elog(&self, msg: &str) {
        eprintln!(
            "{} {}/{}: {}",
            Local::now().format("%Y-%m-%d %H:%M:%S"),
            self.config.account,
            self.mailbox,
            msg
        );
    }

    /// Spawn a thread on this mailbox and IDLE it. When the IDLE
    /// ends, the thread will send a message to the main sync thread.
    fn idle(&self) -> Result<JoinHandle<()>, String> {
        let mut imap = Imap::new(&self.config)?;
        imap.select_mailbox(self.mailbox.as_str())?;
        //imap.debug(true);
        let sender = self.sender.clone();
        let handle = spawn(move || {
            if let Err(why) = imap.idle() {
                sender.send(SyncMessage::ImapError(why)).ok();
            }
            imap.logout().ok();
            sender.send(SyncMessage::ImapChanged).ok();
        });
        Ok(handle)
    }

    /// Check if we want to IDLE this mailbox
    pub fn should_idle(&self) -> bool {
        self.config.is_mailbox_idled(&self.mailbox)
    }

    /// Spawn a thread on this Maildir and wait for changes. On change,
    /// a message is sent to the parent the main sync thread.
    fn fswait(&self) -> Result<JoinHandle<()>, String> {
        let sender = self.sender.clone();
        // Watch the canonical path so the paths in events (which some
        // platforms report with symlinks resolved) match what we compare
        // against in is_maildir_change().
        let path = self.maildir.path();
        let path = fs::canonicalize(&path).unwrap_or(path);
        let handle = spawn(move || {
            let (tx, rx) = channel::<DebounceEventResult>();
            // Held for as long as we want events.
            let _watcher = match watch_maildir(&path, MAILDIR_WATCH_DELAY, tx) {
                Ok(w) => w,
                Err(e) => {
                    sender
                        .send(SyncMessage::MaildirError(format!(
                            "Cannot watch {}: {}",
                            path.display(),
                            e
                        )))
                        .ok();
                    return;
                }
            };
            loop {
                match rx.recv() {
                    Ok(Err(errors)) => {
                        for e in errors {
                            sender.send(SyncMessage::MaildirError(e.to_string())).ok();
                        }
                    }
                    Ok(Ok(events)) => {
                        if events.iter().any(|e| is_maildir_change(e, &path)) {
                            sender.send(SyncMessage::MaildirChanged).ok();
                        }
                    }
                    Err(e) => {
                        sender
                            .send(SyncMessage::MaildirError(format!("{:?}", e)))
                            .ok();
                        break;
                    }
                }
            }
        });
        Ok(handle)
    }

    /// Save the given message in the Maildir.
    ///
    /// Remove the new local file if its cache insert fails, so a retry does not
    /// mistake it for locally created mail. A crash before cleanup can still
    /// leave an untracked file; that requires durable recovery bookkeeping.
    fn save_message_in_maildir(&mut self, fetch: &Fetch) -> Result<MessageMeta, String> {
        let body = fetch
            .body()
            .ok_or_else(|| "No BODY in FETCH result".to_string())?;
        let id = self
            .maildir
            .save_message(body, &maildir_flags_from_imap(fetch.flags()))?;
        let meta = match self.cache.add(&id, fetch) {
            Ok(meta) => meta,
            Err(error) => {
                self.maildir.delete_message(&id).map_err(|cleanup| {
                    format!(
                        "{}; failed to remove uncached message {}: {}",
                        error, id, cleanup
                    )
                })?;
                return Err(error);
            }
        };

        Ok(meta)
    }

    /// Delete a given UID from the Maildir and clear its entry from cache.
    ///
    /// Unconditionally deletes the cache db entry for this message after
    /// attempting to delete the message from the maildir. The most common
    /// cause of delete errors is the message already being deleted from the
    /// Maildir, so erroring prevents the cache db from being updated. In the
    /// event that deleting the message fails for some other reason, it will
    /// appear to be a new message in the Maildir and will be resynced on
    /// next sync. This might annoy the user, but errs on the side of caution
    /// when things go wrong.
    fn delete_message_from_maildir(&self, uid: u32) -> Result<(), String> {
        // It is ok if we can't find the message in our maildir, it
        // may be deleted from both sides.
        match self.cache.get_uid(uid) {
            Ok(meta) => {
                self.log(&format!("Deleting UID {} from maildir", uid));
                if let Err(why) = self.maildir.delete_message(meta.id()) {
                    self.elog(&format!("Error deleting UID {}: {}", uid, why));
                }
                self.cache.delete_uid(uid)
            }
            Err(e) => match e.downcast_ref::<rusqlite::Error>() {
                Some(rusqlite::Error::QueryReturnedNoRows) => Ok(()),
                _ => Err(e.to_string()),
            },
        }
    }

    /// Fetch the given UID from IMAP and save it in the Maildir.
    ///
    /// Used to fetch new messages from the server.
    fn cache_message_for_uid(&mut self, imap: &mut Imap, uid: Uid) -> Result<(), String> {
        imap.fetch_uid(uid).and_then(|fetches| {
            for fetch in fetches.iter() {
                self.log(&format!("Fetching UID {}: {:?}", uid, fetch.flags()));
                if let Err(e) = self.save_message_in_maildir(fetch) {
                    return Err(format!("Save UID {} in maildir failed: {}", uid, e));
                }
            }
            Ok(())
        })
    }

    /// Compare the given cache MessageMeta and IMAP UidResult, and decide if the
    /// cache version needs to be updated. If so, fetch the updated message and save
    /// it in the Maildir.
    ///
    /// Used to update cache entries for messages we already know about.
    fn update_cache_for_uid(
        &mut self,
        imap: &mut Imap,
        meta: &MessageMeta,
        uidres: &UidResult,
    ) -> Result<(), String> {
        // Check if anything has changed
        if meta.is_equal(uidres) {
            return Ok(());
        }

        if meta.needs_refetch(uidres) {
            // Pull down a whole new copy of the message.
            self.delete_message_from_maildir(meta.uid())?;
            self.cache_message_for_uid(imap, meta.uid())
        } else {
            self.log(&format!(
                "Updating UID {}: {:?} -> {:?}",
                uidres.uid(),
                meta.flags(),
                uidres.flags()
            ));
            self.cache.update(uidres).and_then(|newmeta| {
                if meta.needs_move_from_new_to_cur(uidres)
                    && self.maildir.message_is_in_new(meta.id())?
                {
                    self.maildir
                        .move_message_to_cur(meta.id(), &newmeta.flags())
                } else {
                    self.maildir
                        .set_flags_for_message(newmeta.id(), &newmeta.flags())
                }
            })
        }
    }

    /// For the given IMAP FETCH results, update the cache. Existing messages
    /// are updated if needed, and new messages are downloaded.
    ///
    /// Used to process a full set of IMAP FETCH results. Since the IMAP
    /// server is the source of truth, anything in the given FETCH results
    /// must be either existing / known or new and need to be downloaded.
    fn cache_uids_from_imap(&mut self, imap: &mut Imap, fetches: &Fetches) -> Result<(), String> {
        let mut err = false;
        for fetch in fetches.iter() {
            match FetchResult::from(fetch) {
                FetchResult::Uid(uidres) => {
                    let uid = uidres.uid();
                    let res = if let Ok(meta) = self.cache.get_uid(uid) {
                        self.update_cache_for_uid(imap, &meta, &uidres)
                    } else {
                        self.cache_message_for_uid(imap, uid)
                    };
                    if let Err(e) = res {
                        self.elog(&format!("Cache UID {} failed: {}", uid, e));
                        err = true;
                    }
                }
                FetchResult::Other(f) => self.log(&format!("Got Other FETCH response: {:?}", f)),
            }
        }
        if err {
            Err("Cache failed".to_string())
        } else {
            Ok(())
        }
    }

    /// Delete messages by UID from the cache and from the maildir.
    fn remove_uids_from_cache(&mut self, uids: &[u32]) -> Result<(), String> {
        for uid in uids {
            // Errors deleting from local usually mean the uid was not found
            // which can happen under some dual-edit conditions or when
            // we are told about a deleted message that we never downloded.
            if let Err(e) = self.delete_message_from_maildir(*uid) {
                self.elog(&format!("Error deleting UID {}: {}", uid, e));
            }
        }
        Ok(())
    }

    /// Check for VANISHED messages in the unsolicited responses channel
    fn check_unsolicited_for_vanished(
        &mut self,
        imap: &mut Imap,
    ) -> Result<Vec<std::ops::RangeInclusive<u32>>, String> {
        let mut vanished = Vec::new();
        imap.for_each_unsolicited_response(|u| {
            if let UnsolicitedResponse::Vanished {
                earlier: _,
                mut uids,
            } = u
            {
                vanished.append(&mut uids);
            }
        });
        Ok(vanished)
    }

    /// Compare the given IMAP FETCH results with the cache, and remove any entries
    /// from the cache that are no longer on the server.
    ///
    /// Called after processing the given fetch results and updating the
    /// cache db and Maildir. Any UIDs remaining in the cache db must have
    /// been deleted on the server and should be deleted from the cache db
    /// and the Maildir.
    fn remove_imap_deleted_messages(&mut self, fetches: &Fetches) -> Result<(), String> {
        let mut err = false;
        self.cache.get_known_uids().and_then(|mut cached_uids| {
            // Remove all the fetched uids from the cached values
            // leaving only uids that are in the cache but not on
            // the server anymore.
            for fetch in fetches.iter() {
                match FetchResult::from(fetch) {
                    FetchResult::Uid(uidres) => {
                        let uid = uidres.uid();
                        if !cached_uids.remove(&uid) {
                            self.elog(&format!("UID {} exists on server but not in cache", uid));
                            err = true;
                        }
                    }
                    FetchResult::Other(f) => self.log(&format!("Got Other: {:?}", f)),
                }
            }

            // Remove uids from cache that have been removed on the server
            for uid in cached_uids {
                if let Err(e) = self.delete_message_from_maildir(uid) {
                    self.elog(&format!("Error deleting UID {}: {}", uid, e));
                    err = true;
                }
            }

            if err {
                Err("Error removing absent UIDs".to_string())
            } else {
                Ok(())
            }
        })
    }

    /// Perform a sync from IMAP to the cache. This updates existing cache entries,
    /// removes messages deleted on the server, and downloads new messages.
    ///
    /// This is the main Server -> Local routine for UIDs. After this completes anything
    /// on the server will be in the cache db and in the Maildir.
    fn slow_sync_cache_from_imap(
        &mut self,
        imap: &mut Imap,
        mailbox: &Mailbox,
    ) -> Result<(), String> {
        let last_seen_uid = self.cache.get_last_seen_uid();
        let end: Option<u32> = match last_seen_uid {
            0 => None,
            x => Some(x),
        };

        // Updating existing cache entries
        imap.fetch_uids(1, end, None).and_then(|zc_vec_fetch| {
            if !self.cache.is_valid(mailbox) {
                // We have a new state, so delete the existing one
                self.delete_imap_cache()?;
            }
            self.cache_uids_from_imap(imap, &zc_vec_fetch)?;
            self.remove_imap_deleted_messages(&zc_vec_fetch)
        })?;

        // Fetch new messgaes
        imap.fetch_uids(last_seen_uid + 1, None, None)
            .and_then(|zc_vec_fetch| self.cache_uids_from_imap(imap, &zc_vec_fetch))?;

        self.cache.update_imap_state(mailbox)
    }

    /// Use QRESYNC to update the cache. This updates existing cache entries,
    /// removes deleted items on the server and downloads new messages.
    ///
    /// This is the main Server -> Local routine for UIDs. After this completes
    /// anything on the server will be in the cache db and in the Maildir.
    fn quick_sync_cache_from_imap(
        &mut self,
        imap: &mut Imap,
        mailbox: &Mailbox,
    ) -> Result<(), String> {
        let modseq = if self.cache.is_valid(mailbox) {
            Some(self.cache.get_highest_mod_seq())
        } else {
            self.delete_imap_cache()?;
            None
        };

        imap.fetch_uids(1, None, modseq)
            .and_then(|zc_vec_fetch| self.cache_uids_from_imap(imap, &zc_vec_fetch))?;

        self.check_unsolicited_for_vanished(imap).map(|vanished| {
            for range in vanished {
                for uid in range {
                    if let Err(e) = self.delete_message_from_maildir(uid) {
                        self.elog(&format!("Error deleting UID {}: {}", uid, e));
                    }
                }
            }
        })?;

        self.cache.update_imap_state(mailbox)
    }

    /// Delete the cache of the imap state.
    ///
    /// This is used when we have a cache validation failure, such as when
    /// the UIDVALIDITY does not match anymore.
    fn delete_imap_cache(&mut self) -> Result<(), String> {
        self.log("Deleting Cache of all IMAP messages");
        self.remove_uids_from_cache(
            &self
                .cache
                .get_known_uids()?
                .iter()
                .cloned()
                .collect::<Vec<u32>>(),
        )
    }

    /// Sync the Maildir with the cache. Locally deleted messages are deleted from
    /// the server, local changes are pushed to the server, and new messages are
    /// uploaded to the server.
    ///
    /// This is the main Local -> Server routine for Maildir IDs. Maildir entries
    /// are compared with the cache db and any changes in the Maildir are propagated
    /// to the server.
    fn sync_cache_from_maildir(&mut self, imap: &mut Imap) -> Result<(), String> {
        let mut ids = self.cache.get_known_ids()?;
        let (new, changed) = self.maildir.get_updates(&mut ids)?;
        let mut refetch = HashSet::<u32>::new();

        // ids now contains maildir entries that are in the cache
        // but not on the file system anymore. They need to be deleted
        // from the server.
        for meta in ids.values() {
            // delete from server
            self.log(&format!("Deleting UID {} from server", meta.uid()));
            imap.delete_uid(meta.uid())?;
            // delete from cache
            self.cache.delete_uid(meta.uid())?;
            // the change will come back to us on the IDLE
            // thread, but we'll just ignore it.
        }

        // changed contains maildir entries that are different on
        // disk than in the cache. These need to be synchronized
        // to the server.
        for id in changed {
            let cache_v = self.cache.get_id(&id)?;
            let mail_v = self.maildir.get_id(&id)?;

            // If we need to update flags then send changes.
            let cache_flags = SyncFlags::from(cache_v.flags().as_str());
            let maildir_flags = SyncFlags::from(mail_v.flags());
            let flags_diff = cache_flags.diff(maildir_flags);
            if let Some(flags) = flags_diff.add.as_imap_flags() {
                imap.add_flags_for_uid(cache_v.uid(), &flags)?;
                refetch.insert(cache_v.uid());
            }
            if let Some(flags) = flags_diff.sub.as_imap_flags() {
                imap.remove_flags_for_uid(cache_v.uid(), &flags)?;
                refetch.insert(cache_v.uid());
            }
        }

        // new contains maildir entries that are on the file system
        // but not in the cache. These need to be sent to the server.
        for id in new {
            let mail_v = self.maildir.get_id(&id)?;
            let sflags = SyncFlags::from(mail_v.flags());
            let flags = sflags.as_imap_flags().unwrap_or_default();

            let appended =
                imap.append(&fs::read(mail_v.path()).map_err(|e| e.to_string())?, &flags)?;
            // APPEND succeeded. If we cannot associate the local file with its
            // server UID, remove it and let the next sync download the server copy.
            // A crash before caching or cleanup can still cause a duplicate upload.
            let cached = (|| {
                if appended.uid_validity != Some(self.cache.get_uid_validity()) {
                    return Err("APPEND returned missing or mismatched UIDVALIDITY".to_string());
                }
                let uid = match appended.uids.as_deref() {
                    Some([imap_proto::UidSetMember::Uid(uid)]) if *uid != 0 => *uid,
                    _ => return Err("APPEND did not return a single UID".to_string()),
                };

                let fetches = imap.fetch_uid_meta(uid)?;
                let fetch = fetches
                    .iter()
                    .find(|fetch| {
                        fetch.uid == Some(uid)
                            && matches!(FetchResult::from(*fetch), FetchResult::Uid(_))
                    })
                    .ok_or_else(|| format!("No complete metadata for uploaded UID {}", uid))?;
                // Apply the server's flags before committing the mapping so a
                // local update failure can still use the download fallback.
                let flags = maildir_flags_from_imap(fetch.flags());
                if self.maildir.message_is_in_new(&id)? {
                    self.maildir.move_message_to_cur(&id, &flags)?;
                } else {
                    self.maildir.set_flags_for_message(&id, &flags)?;
                }
                self.cache.add(&id, fetch).map(|_| ())
            })();
            if let Err(error) = cached {
                self.elog(&format!("Cannot cache uploaded message {}: {}", id, error));
                self.maildir.delete_message(&id).map_err(|cleanup| {
                    format!(
                        "{}; failed to remove uploaded message {}: {}",
                        error, id, cleanup
                    )
                })?;
            }
        }

        for uid in refetch {
            imap.fetch_uid_meta(uid)
                .and_then(|zc_vec_fetch| self.cache_uids_from_imap(imap, &zc_vec_fetch))?;
        }

        self.cache.update_maildir_state()
    }

    /// Run loop for the sync engine. Performs a full sync then waits on change
    /// events from the IMAP server or the Maildir.
    ///
    /// On each change, performs a sync between the server and the Mailfir.
    /// Each sync does a UID sync between the IMAP server and the cache db and
    /// Maildir. Then does a Maildir ID sync between the cache db and the IMAP
    /// server. The IMAP server knows about UIDs, and the Maildir knows about
    /// IDs. The cache db holds the mapping between these sets, and allows the
    /// sync engine to identify new and changed elements between each set.
    fn do_sync(&mut self) -> Result<(), String> {
        loop {
            let mut imap = Imap::new(&self.config)?;
            //imap.debug(true);
            if imap.can_qresync() {
                imap.enable_qresync().unwrap();
            }
            let mailbox = imap.select_mailbox(self.mailbox.as_str())?;
            //imap.debug(false);

            self.log(&format!(
                "Synchronizing ({})",
                if imap.can_qresync() { "quick" } else { "slow" }
            ));
            let res = if imap.can_qresync() {
                self.quick_sync_cache_from_imap(&mut imap, &mailbox)
                    .and_then(|_| self.sync_cache_from_maildir(&mut imap))
                    .and_then(|_| imap.logout())
            } else {
                self.slow_sync_cache_from_imap(&mut imap, &mailbox)
                    .and_then(|_| self.sync_cache_from_maildir(&mut imap))
                    .and_then(|_| imap.logout())
            };

            self.log("Done");

            if let Err(e) = res {
                break Err(format!("Error syncing: {}", e));
            };

            // If we are not IDLEing, then we're done
            if !self.should_idle() {
                break Ok(());
            }

            if self.idlethread.is_none() {
                match self.idle() {
                    Ok(handle) => self.idlethread = Some(handle),
                    Err(why) => {
                        break Err(format!("Error in IDLE: {}", why));
                    }
                }
            }

            if self.fsthread.is_none() {
                match self.fswait() {
                    Ok(handle) => self.fsthread = Some(handle),
                    Err(why) => {
                        break Err(format!("Error in watching file system: {}", why));
                    }
                }
            }

            // Block until something happens
            let mut message = self.receiver.recv();

            // Then loop over all pending messages.
            // We do this because sometimes we get multiple notifications
            // from the file system that cause unnecessary synchronization
            loop {
                match message {
                    Ok(SyncMessage::Exit) => return Ok(()),
                    Ok(SyncMessage::ImapChanged) => {
                        self.log("IMAP changed");
                        if self.idlethread.is_some() {
                            self.idlethread.take().unwrap().join().ok();
                        }
                    }
                    Ok(SyncMessage::MaildirChanged) => {
                        self.log("Maildir changed");
                    }
                    Ok(SyncMessage::ImapError(msg)) => {
                        self.elog(&format!("IMAP Error: {}", msg));
                    }
                    Ok(SyncMessage::MaildirError(msg)) => {
                        self.elog(&format!("Maildir Error: {}", msg));
                    }
                    Err(why) => {
                        return Err(format!("Error in recv(): {}", why));
                    }
                }

                match self.receiver.try_recv() {
                    Err(TryRecvError::Empty) => break,
                    any => message = any.map_err(|_| RecvError),
                }
            }
        }
    }

    /// Public interface for the sync engine. Runs a sync loop until it exits.
    /// If the sync loop exited with an error, then it will respawn after a
    /// short delay.
    pub fn sync(&mut self) -> Result<(), String> {
        loop {
            match self.do_sync() {
                Err(why) => {
                    self.elog(&format!("Sync exited with error: {}", why));
                    // sleep 10 to throttle retries
                    sleep(Duration::from_secs(10));
                }
                Ok(_) => break Ok(()),
            }
        }
    }
}

#[cfg(test)]
#[path = "syncdir_test_support.rs"]
mod test_support;

#[cfg(test)]
#[path = "syncdir_download_tests.rs"]
mod download_tests;

#[cfg(test)]
#[path = "syncdir_upload_tests.rs"]
mod upload_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use notify_debouncer_full::notify::event::{
        AccessKind, AccessMode, CreateKind, DataChange, Flag, MetadataKind, RemoveKind, RenameMode,
    };
    use std::any::Any;
    use std::path::PathBuf;

    fn ev(kind: EventKind, paths: &[PathBuf]) -> Event {
        paths
            .iter()
            .fold(Event::new(kind), |e, p| e.add_path(p.clone()))
    }

    #[test]
    fn maildir_change_events() {
        let root = PathBuf::from("/mail/acct/INBOX");
        let p = |s: &str| root.join(s);
        let change = |e| is_maildir_change(&e, &root);

        let create = |s| ev(EventKind::Create(CreateKind::File), &[p(s)]);
        let remove = |s| ev(EventKind::Remove(RemoveKind::File), &[p(s)]);
        let write = |s| {
            ev(
                EventKind::Modify(ModifyKind::Data(DataChange::Any)),
                &[p(s)],
            )
        };
        let rename = |from, to| {
            ev(
                EventKind::Modify(ModifyKind::Name(RenameMode::Both)),
                &[p(from), p(to)],
            )
        };
        let chmod = |s| {
            ev(
                EventKind::Modify(ModifyKind::Metadata(MetadataKind::Permissions)),
                &[p(s)],
            )
        };
        let close = |s| {
            ev(
                EventKind::Access(AccessKind::Close(AccessMode::Write)),
                &[p(s)],
            )
        };

        // Linux (inotify) style: events on the message files
        assert!(change(create("new/1.host")));
        assert!(change(remove("cur/1.host:2,S")));
        assert!(change(write("cur/1.host:2,S")));
        assert!(change(rename("tmp/1.host", "new/1.host")));
        assert!(change(rename("new/1.host", "cur/1.host:2,S")));
        assert!(change(rename("cur/1.host:2,S", "cur/1.host:2,RS")));
        // Unpaired rename halves, as reported when the debouncer cannot match them
        assert!(change(ev(
            EventKind::Modify(ModifyKind::Name(RenameMode::From)),
            &[p("cur/1.host:2,S")]
        )));
        assert!(change(ev(
            EventKind::Modify(ModifyKind::Name(RenameMode::To)),
            &[p("new/1.host")]
        )));
        // macOS (FSEvents) style: writes on the directories
        assert!(change(write("new")));
        assert!(change(write("cur")));
        assert!(change(ev(EventKind::Other, &[]).set_flag(Flag::Rescan)));

        // In-progress deliveries
        assert!(!change(create("tmp/1.host")));
        assert!(!change(write("tmp/1.host")));
        assert!(!change(write("tmp")));
        assert!(!change(remove("tmp/1.host")));
        // Nested mailboxes are synced separately
        assert!(!change(create("Sub/new/1.host")));
        assert!(!change(write("Sub/cur")));
        assert!(!change(create("Sub")));
        // Access and attribute changes
        assert!(!change(close("new/1.host")));
        assert!(!change(chmod("new/1.host")));
    }

    /// Deliver messages into a real Maildir and check that the platform
    /// watcher produces events that we recognize as changes.
    #[test]
    fn maildir_watcher_sees_delivery() {
        check_watcher_sees_delivery("native", |root, delay, tx| {
            watch_maildir(root, delay, tx).map(|w| Box::new(w) as Box<dyn Any>)
        });
    }

    /// As above, for the polling watcher used on the BSDs.
    #[test]
    fn maildir_poll_watcher_sees_delivery() {
        check_watcher_sees_delivery("poll", |root, delay, tx| {
            poll_maildir(root, delay, tx).map(|w| Box::new(w) as Box<dyn Any>)
        });
    }

    type WatchFn = fn(&Path, Duration, Sender<DebounceEventResult>) -> notify::Result<Box<dyn Any>>;

    fn check_watcher_sees_delivery(name: &str, watch: WatchFn) {
        let dir = std::env::temp_dir().join(format!("runt-test-{}-{}", std::process::id(), name));
        let md = maildir::Maildir::from(dir.join("INBOX"));
        md.create_dirs().unwrap();
        let root = fs::canonicalize(md.path()).unwrap();

        let (tx, rx) = channel::<DebounceEventResult>();
        let w = watch(&root, Duration::from_millis(100), tx).unwrap();

        let saw_change = |what: &str| loop {
            match rx.recv_timeout(Duration::from_secs(5)) {
                Ok(Ok(events)) if events.iter().any(|e| is_maildir_change(e, &root)) => break,
                Ok(_) => continue,
                Err(e) => panic!("no change event after {}: {}", what, e),
            }
        };
        let drain = || while rx.recv_timeout(Duration::from_millis(500)).is_ok() {};

        // New message, as delivered by an MDA (tmp/ then rename into new/)
        let id = md.store_new(b"Subject: test\r\n\r\nbody\r\n").unwrap();
        saw_change("store_new");
        drain();

        // Read by a client: moved to cur/ with flags
        md.move_new_to_cur_with_flags(&id, "S").unwrap();
        saw_change("move to cur");
        drain();

        // Flag change: renamed within cur/
        md.set_flags(&id, "RS").unwrap();
        saw_change("set_flags");
        drain();

        // Deleted
        md.delete(&id).unwrap();
        saw_change("delete");

        drop(w);
        fs::remove_dir_all(&dir).ok();
    }
}
