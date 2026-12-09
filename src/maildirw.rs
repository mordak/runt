use crate::cache::MessageMeta;
use maildir::MailEntry;
use maildir::Maildir as SubMaildir;
use std::collections::HashMap;
use std::fs::File;
use std::path::PathBuf;
//use std::time::SystemTime;

/// A wrapper around a maildir implementation
pub struct Maildir {
    maildir: SubMaildir,
    _lock: File,
}

/// A struct representing a mail message in the Maildir.
pub struct IdResult {
    //id: String,
    flags: String,
    size: u64,
    //modified_millis: u128,
    path: PathBuf,
}

impl IdResult {
    /*
    pub fn id(&self) -> &str {
        &self.id
    }
    */
    pub fn flags(&self) -> &str {
        &self.flags
    }
    pub fn size(&self) -> u64 {
        self.size
    }
    /*
    pub fn modified_millis(&self) -> u128 {
        self.modified_millis
    }
    */
    pub fn path(&self) -> &PathBuf {
        &self.path
    }
}

/// Determine if the given cache db entry for the message and the maildir
/// entry for the message are equivalent.
fn meta_equal(maildir_meta: &MailEntry, cache_meta: &MessageMeta) -> Result<bool, String> {
    if let Ok(fs_metadata) = maildir_meta.path().metadata() {
        if fs_metadata.len() != cache_meta.size() as u64 {
            return Ok(false);
        }
    } else {
        return Err(format!(
            "Could not get filesystem meta for {}",
            maildir_meta.id()
        ));
    }

    if maildir_meta.flags() != cache_meta.flags() {
        return Ok(false);
    }
    Ok(true)
}

impl Maildir {
    /// Make a new Maildir for the given root directory, account, and mailbox.
    pub fn new(root: &str, account: &str, mailbox: &str) -> Result<Maildir, String> {
        let mut maildirpath = PathBuf::from(root);
        maildirpath.push(account);
        maildirpath.push(mailbox);
        let maildir = SubMaildir::from(maildirpath);
        maildir
            .create_dirs()
            .map_err(|e| format!("Could not create maildir structure: {}", e))?;
        let lock = crate::mailbox_lock::acquire(maildir.path())?;
        Ok(Maildir {
            maildir,
            _lock: lock,
        })
    }

    /// Get the path to the Maildir
    pub fn path(&self) -> PathBuf {
        self.maildir.path().to_path_buf()
    }

    /// Save a message in the maildir. On success, returns the ID of the new message.
    pub fn save_message(&mut self, body: &[u8], flags: &str) -> Result<String, String> {
        if flags.contains('S') {
            self.maildir.store_cur_with_flags(body, flags)
        } else {
            self.maildir.store_new(body)
        }
        .map_err(|e| format!("Message store failed: {}", e))
    }

    /// Move a message ID to the cur Maildir directory and set its flags.
    pub fn move_message_to_cur(&mut self, id: &str, flags: &str) -> Result<(), String> {
        self.maildir
            .move_new_to_cur_with_flags(id, flags)
            .map_err(|e| format!("Move message to cur failed for id{}: {}", id, e))
    }

    /// Set the flags for the given message ID.
    pub fn set_flags_for_message(&mut self, id: &str, flags: &str) -> Result<(), String> {
        self.maildir
            .set_flags(id, flags)
            .map_err(|e| format!("Setting flags failed for id {}: {}", id, e))
    }

    /// Delete a message ID.
    pub fn delete_message(&self, id: &str) -> Result<(), String> {
        self.maildir
            .delete(id)
            .map_err(|e| format!("Maildir delete failed for ID {}: {}", id, e))
    }

    /// For the given cached entries map (id -> meta), remove entries
    /// that have not changed, and return a vector of new ids not present
    /// in the cache.
    pub fn get_updates(
        &self,
        cache: &mut HashMap<String, MessageMeta>,
    ) -> Result<(Vec<String>, Vec<String>), String> {
        // maildir's iterators hide directory-open errors as empty directories,
        // so check both directories before treating missing messages as deletions.
        // A race remains: a directory can become unavailable after this check but
        // before the crate opens it again, and still be mistaken for an empty one.
        for directory in ["new", "cur"] {
            let path = self.maildir.path().join(directory);
            std::fs::read_dir(&path)
                .map_err(|e| format!("Cannot read {}: {}", path.display(), e))?;
        }

        let mut new = Vec::new();
        let mut changed = Vec::new();
        for mailentry_res in self.maildir.list_new().chain(self.maildir.list_cur()) {
            let mailentry = mailentry_res.map_err(|e| e.to_string())?;

            if let Some(cache_meta) = cache.get(mailentry.id()) {
                // If the meta is different then add it to the changed list
                if !meta_equal(&mailentry, cache_meta)? {
                    changed.push(mailentry.id().to_string());
                }

                // Remove the entry from the cachemap since it is still on disk.
                if cache.remove(mailentry.id()).is_none() {
                    return Err(format!("Cache id mismatch: {}", mailentry.id()));
                }
            } else {
                new.push(mailentry.id().to_string());
            }
        }
        Ok((new, changed))
    }

    /// Determine if a given message ID is in the Maildir 'new' folder.
    pub fn message_is_in_new(&self, id: &str) -> Result<bool, String> {
        for mailentry_res in self.maildir.list_new() {
            let mailentry = mailentry_res.map_err(|e| e.to_string())?;
            if mailentry.id() == id {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Fetch the Maildir meta for the given message ID.
    pub fn get_id(&self, id: &str) -> Result<IdResult, String> {
        if let Some(entry) = self.maildir.find(id) {
            let meta = entry.path().metadata().map_err(|e| e.to_string())?;

            let size = meta.len();
            /*
            let modified_millis = meta
                .modified()
                .map_err(|e| e.to_string())?
                .duration_since(SystemTime::UNIX_EPOCH)
                .map_err(|e| e.to_string())?
                .as_millis();
            */

            Ok(IdResult {
                //id: entry.id().to_string(),
                flags: entry.flags().to_string(),
                size,
                //modified_millis,
                path: entry.path().clone(),
            })
        } else {
            Err(format!("Not found: {}", id))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn get_updates_requires_both_directories() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "runt-maildir-test-{}-{}",
            std::process::id(),
            nonce
        ));
        let mut maildir = Maildir::new(root.to_str().unwrap(), "test", "INBOX").unwrap();
        let new_id = maildir.save_message(b"body", "").unwrap();
        let cur_id = maildir.save_message(b"body", "S").unwrap();
        let cached = || {
            HashMap::from([
                (
                    new_id.clone(),
                    MessageMeta::from_fields(1, 4, 0, "".into(), new_id.clone()),
                ),
                (
                    cur_id.clone(),
                    MessageMeta::from_fields(2, 4, 0, "S".into(), cur_id.clone()),
                ),
            ])
        };

        let mut cache = cached();
        let (new, changed) = maildir.get_updates(&mut cache).unwrap();
        assert!(new.is_empty() && changed.is_empty() && cache.is_empty());

        for directory in ["new", "cur"] {
            let path = maildir.path().join(directory);
            let saved = maildir.path().join(format!("{}.saved", directory));
            fs::rename(&path, &saved).unwrap();
            let result = maildir.get_updates(&mut cached());
            fs::rename(&saved, &path).unwrap();
            assert!(result.is_err(), "missing {} must abort the scan", directory);
        }

        // Actual message deletions must still be detected after a complete scan.
        maildir.delete_message(&new_id).unwrap();
        let mut cache = cached();
        let (new, changed) = maildir.get_updates(&mut cache).unwrap();
        assert!(new.is_empty() && changed.is_empty());
        assert_eq!(cache.len(), 1);
        assert!(cache.contains_key(&new_id));
        fs::remove_dir_all(root).unwrap();
    }
}
