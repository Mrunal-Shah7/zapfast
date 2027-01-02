//! Messages written while they could not be sent, kept until the connection
//! returns so they go out in the order they were written, even after a
//! restart.
//!
//! The message itself is an ordinary pending row in `messages`, with its raw
//! protobuf; this table only records that it still waits, and in which order.
//! Rows go with their chat (cleared or deleted) and move with it when a
//! privacy id is merged into a phone-number chat.

use super::{Archive, Result, params};

pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS outbox (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    chat TEXT NOT NULL,
    id TEXT NOT NULL,
    expiration INTEGER,
    queued_at INTEGER NOT NULL,
    UNIQUE (chat, id)
);
";

/// One waiting message, in the order it was written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutboxRow {
    pub seq: i64,
    pub chat: String,
    pub id: String,
    /// The disappearing-message timer the message was written under.
    pub expiration: Option<u32>,
}

impl Archive {
    /// Records that a stored pending message waits for the connection.
    pub fn queue_outgoing(
        &self,
        chat: &str,
        id: &str,
        expiration: Option<u32>,
        at: i64,
    ) -> Result<()> {
        self.connection.execute(
            "INSERT OR IGNORE INTO outbox (chat, id, expiration, queued_at) VALUES (?1, ?2, ?3, ?4)",
            params![chat, id, expiration, at],
        )?;
        Ok(())
    }

    /// Puts a message that was sent, but may not have arrived, back at the front of the queue, and marks
    /// it as waiting.
    pub fn requeue_outgoing(
        &self,
        chat: &str,
        id: &str,
        expiration: Option<u32>,
        at: i64,
    ) -> Result<()> {
        self.connection.execute(
            "INSERT OR IGNORE INTO outbox (seq, chat, id, expiration, queued_at)
             VALUES ((SELECT COALESCE(MIN(seq), 1) - 1 FROM outbox), ?1, ?2, ?3, ?4)",
            params![chat, id, expiration, at],
        )?;
        // `set_status` only goes forward.
        self.connection.execute(
            "UPDATE messages SET status = ?3 WHERE chat = ?1 AND id = ?2 AND status = ?4",
            params![
                chat,
                id,
                super::status_rank(crate::model::Delivery::Pending),
                super::status_rank(crate::model::Delivery::Sent)
            ],
        )?;
        Ok(())
    }

    /// Every waiting message, oldest first.
    pub fn outbox(&self) -> Result<Vec<OutboxRow>> {
        let mut statement = self
            .connection
            .prepare("SELECT seq, chat, id, expiration FROM outbox ORDER BY seq")?;
        let rows = statement.query_map([], |row| {
            Ok(OutboxRow {
                seq: row.get(0)?,
                chat: row.get(1)?,
                id: row.get(2)?,
                expiration: row.get(3)?,
            })
        })?;
        rows.collect()
    }

    /// The oldest waiting message, if any.
    pub fn first_outgoing(&self) -> Result<Option<OutboxRow>> {
        Ok(self.outbox()?.into_iter().next())
    }

    /// Whether any message waits.
    pub fn outbox_is_empty(&self) -> Result<bool> {
        self.connection
            .query_row("SELECT NOT EXISTS (SELECT 1 FROM outbox)", [], |row| {
                row.get(0)
            })
    }

    /// Forgets a waiting message: it is being sent, failed, or is gone.
    pub fn dequeue(&self, chat: &str, id: &str) -> Result<()> {
        self.connection.execute(
            "DELETE FROM outbox WHERE chat = ?1 AND id = ?2",
            params![chat, id],
        )?;
        Ok(())
    }

    /// Gives up everything that was on its way to WhatsApp or waited for it:
    /// own messages without an answer end as failed, and no read mark,
    /// deletion or favorite is sent later. What the owner deleted stays
    /// deleted. Returns how many messages had not been sent.
    pub fn settle_unsent(&self) -> Result<usize> {
        let batch = super::Batch::begin(&self.connection)?;
        let failed = batch.execute(
            "UPDATE messages SET status = ?1 WHERE from_me = 1 AND status = ?2",
            params![
                super::status_rank(crate::model::Delivery::Failed),
                super::status_rank(crate::model::Delivery::Pending)
            ],
        )?;
        batch.execute_batch(
            "DELETE FROM outbox;
             UPDATE chats SET pending_read = NULL, pending_unread = NULL
                 WHERE pending_read IS NOT NULL OR pending_unread IS NOT NULL;
             DELETE FROM pending_message_removals WHERE confirmed = 0;
             DELETE FROM favorite_changes;
             UPDATE favorite_stickers SET pushed = 1 WHERE pushed = 0;",
        )?;
        batch.commit()?;
        Ok(failed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_outbox_keeps_order_survives_a_restart_and_dequeues() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("fixture.db");
        let key = [23; 32];
        {
            let archive = Archive::open_with_key(&path, &key).unwrap();
            assert!(archive.outbox_is_empty().unwrap());
            archive
                .queue_outgoing("2@s.whatsapp.net", "b", None, 10)
                .unwrap();
            archive
                .queue_outgoing("1@s.whatsapp.net", "a", Some(86_400), 11)
                .unwrap();
            // The same message is never queued twice.
            archive
                .queue_outgoing("2@s.whatsapp.net", "b", None, 12)
                .unwrap();
        }
        let archive = Archive::open_with_key(&path, &key).unwrap();
        let rows = archive.outbox().unwrap();
        assert_eq!(
            rows.iter()
                .map(|row| (row.chat.as_str(), row.id.as_str(), row.expiration))
                .collect::<Vec<_>>(),
            [
                ("2@s.whatsapp.net", "b", None),
                ("1@s.whatsapp.net", "a", Some(86_400)),
            ]
        );
        assert_eq!(archive.first_outgoing().unwrap().unwrap().id, "b");
        archive.dequeue("2@s.whatsapp.net", "b").unwrap();
        assert_eq!(archive.first_outgoing().unwrap().unwrap().id, "a");
        archive.dequeue("1@s.whatsapp.net", "a").unwrap();
        assert!(archive.outbox_is_empty().unwrap());
    }
}
