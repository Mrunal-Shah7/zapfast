//! Whether WhatsApp's Advanced chat privacy is on in a chat. Its apps call it
//! "limit sharing" in the protocol.

use anyhow::Result;
use rusqlite::params;

use super::Archive;

impl Archive {
    /// What history says, only until a live signal has said something. Says
    /// whether the chat changed.
    pub fn set_limited_snapshot(&self, id: &str, limited: bool) -> Result<bool> {
        let changed = self.connection.execute(
            "UPDATE chats SET limited = ?2
             WHERE id = ?1 AND limit_updated_at IS NULL AND limited <> ?2",
            params![id, limited],
        )?;
        Ok(changed > 0)
    }

    /// What was heard live, at `received_ms`: the latest one heard counts.
    /// Says whether the chat changed. A chat that is not here stays away.
    pub fn set_limited_live(&self, id: &str, limited: bool, received_ms: i64) -> Result<bool> {
        let changed = self.connection.execute(
            "UPDATE chats SET limited = ?2, limit_updated_at = ?3
             WHERE id = ?1 AND (limited <> ?2 OR limit_updated_at IS NULL)",
            params![id, limited, received_ms],
        )?;
        Ok(changed > 0)
    }

    /// The newest messages of a chat as WhatsApp sent them, the newest first.
    pub fn newest_raws(&self, chat: &str, limit: usize) -> Result<Vec<Vec<u8>>> {
        let mut statement = self.connection.prepare(
            "SELECT raw FROM messages WHERE chat = ?1 AND raw IS NOT NULL
             ORDER BY timestamp DESC, rowid DESC LIMIT ?2",
        )?;
        let rows = statement.query_map(params![chat, limit as i64], |row| row.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHAT: &str = "fixture@s.whatsapp.net";

    fn limited(archive: &Archive, id: &str) -> Option<bool> {
        archive.chat(id).unwrap().map(|chat| chat.limited)
    }

    #[test]
    fn limited_snapshot_never_overrides_a_live_signal() {
        let archive = Archive::in_memory().unwrap();
        archive.ensure_chat(CHAT, "Synthetic").unwrap();
        assert_eq!(limited(&archive, CHAT), Some(false));
        assert!(archive.set_limited_snapshot(CHAT, true).unwrap());
        assert_eq!(limited(&archive, CHAT), Some(true));
        assert!(archive.set_limited_live(CHAT, false, 5).unwrap());
        assert!(!archive.set_limited_snapshot(CHAT, true).unwrap());
        assert_eq!(limited(&archive, CHAT), Some(false));
        // An older clock is no reason to leave the latest one out.
        assert!(archive.set_limited_live(CHAT, true, 1).unwrap());
        assert!(!archive.set_limited_live(CHAT, true, 9).unwrap());
        assert_eq!(limited(&archive, CHAT), Some(true));
    }

    #[test]
    fn a_signal_never_brings_back_a_deleted_chat() {
        let archive = Archive::in_memory().unwrap();
        assert!(!archive.set_limited_live(CHAT, true, 1).unwrap());
        assert!(!archive.set_limited_snapshot(CHAT, true).unwrap());
        assert_eq!(limited(&archive, CHAT), None);
    }

    #[test]
    fn the_limited_mark_survives_a_reopen() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("archive.db");
        let key = [7; 32];
        {
            let archive = Archive::open_with_key(&path, &key).unwrap();
            archive.ensure_chat(CHAT, "Synthetic").unwrap();
            archive.set_limited_live(CHAT, true, 1).unwrap();
        }
        let archive = Archive::open_with_key(&path, &key).unwrap();
        assert_eq!(limited(&archive, CHAT), Some(true));
    }

    /// The privacy id's row goes, and what it knew stays with the number's.
    #[test]
    fn the_mark_moves_with_a_privacy_id() {
        for live in [false, true] {
            let archive = Archive::in_memory().unwrap();
            archive.ensure_chat("77@lid", "Synthetic").unwrap();
            archive
                .ensure_chat("15550001@s.whatsapp.net", "Synthetic")
                .unwrap();
            if live {
                archive.set_limited_live("77@lid", true, 3).unwrap();
            } else {
                archive.set_limited_snapshot("77@lid", true).unwrap();
            }
            archive.put_lid("77", "15550001").unwrap();
            assert_eq!(limited(&archive, "15550001@s.whatsapp.net"), Some(true));
            assert_eq!(limited(&archive, "77@lid"), None);
        }
    }
}
