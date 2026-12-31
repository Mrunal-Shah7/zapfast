//! What WhatsApp's server says of the channels the account follows, and its
//! numbers for their posts, kept beside the chats and messages. Only the
//! Android app shows them; the desktop reads none of these tables.

use rusqlite::{OptionalExtension, params};

use super::{Archive, Result};
use crate::model::{ChannelGap, ChannelInfo, ChannelRole, ChatId};

pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS channel_details (
    chat TEXT PRIMARY KEY,
    followed INTEGER NOT NULL DEFAULT 1,
    followers INTEGER,
    verified INTEGER NOT NULL DEFAULT 0,
    invite_code TEXT,
    role TEXT NOT NULL DEFAULT 'follower',
    active INTEGER NOT NULL DEFAULT 1,
    gap_before INTEGER,
    gap_floor INTEGER
);
CREATE TABLE IF NOT EXISTS channel_posts (
    chat TEXT NOT NULL,
    server_id INTEGER NOT NULL,
    id TEXT NOT NULL,
    views INTEGER,
    reactions TEXT NOT NULL DEFAULT '[]',
    votes TEXT NOT NULL DEFAULT '[]',
    PRIMARY KEY (chat, server_id)
);
CREATE UNIQUE INDEX IF NOT EXISTS channel_posts_by_id ON channel_posts (chat, id);
CREATE TRIGGER IF NOT EXISTS delete_channel_posts AFTER DELETE ON messages
    WHEN OLD.chat LIKE '%@newsletter' BEGIN
    DELETE FROM channel_posts WHERE chat = OLD.chat AND id = OLD.id;
END;
";

/// One channel of the server's list of those the account follows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListedChannel {
    pub id: ChatId,
    pub name: String,
    pub followers: Option<u64>,
    pub verified: bool,
    pub invite_code: Option<String>,
    pub role: ChannelRole,
    pub active: bool,
}

/// How many people saw a post, reacted to it and voted in it. `views` is
/// `None` while WhatsApp has not said.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PostCounts {
    pub id: String,
    pub server_id: u64,
    pub views: Option<u64>,
    /// In the server's order.
    pub reactions: Vec<(String, u64)>,
    /// By the hash of each poll option.
    pub votes: Vec<([u8; 32], u64)>,
}

/// The column of a chat row that [`info_from`] reads.
pub(super) const DETAILS_COLUMN: &str = "(SELECT json_object('followed', d.followed, \
     'followers', d.followers, 'verified', d.verified, 'invite', d.invite_code, 'role', d.role, \
     'active', d.active, 'gap_before', d.gap_before, 'gap_floor', d.gap_floor) \
     FROM channel_details d WHERE d.chat = c.id)";

#[derive(serde::Deserialize)]
struct Row {
    followed: i64,
    followers: Option<i64>,
    verified: i64,
    invite: Option<String>,
    role: String,
    active: i64,
    gap_before: Option<i64>,
    gap_floor: Option<i64>,
}

fn role_name(role: ChannelRole) -> &'static str {
    match role {
        ChannelRole::Follower => "follower",
        ChannelRole::Admin => "admin",
        ChannelRole::Creator => "creator",
    }
}

pub(super) fn info_from(details: Option<String>) -> Option<ChannelInfo> {
    let row: Row = serde_json::from_str(&details?)
        .map_err(|_| log::warn!("channel details unreadable"))
        .ok()?;
    Some(ChannelInfo {
        followed: row.followed != 0,
        followers: row.followers.and_then(|count| u64::try_from(count).ok()),
        verified: row.verified != 0,
        invite_code: row.invite,
        role: match row.role.as_str() {
            "admin" => ChannelRole::Admin,
            "creator" => ChannelRole::Creator,
            _ => ChannelRole::Follower,
        },
        active: row.active != 0,
        gap: gap_from(row.gap_before, row.gap_floor),
    })
}

fn gap_from(before: Option<i64>, floor: Option<i64>) -> Option<ChannelGap> {
    Some(ChannelGap {
        before: u64::try_from(before?).ok()?,
        floor_s: floor?,
    })
}

/// SQLite has no unsigned integers; no real count comes near its limit.
fn stored(number: u64) -> i64 {
    i64::try_from(number).unwrap_or(i64::MAX)
}

fn counted(number: i64) -> u64 {
    u64::try_from(number).unwrap_or_default()
}

impl Archive {
    /// Keeps the server's list: each listed channel is followed, with its
    /// details, and has a chat; every other one is not followed any more.
    /// Returns the chats this changed.
    pub fn set_channels_listed(&self, listed: &[ListedChannel]) -> Result<Vec<ChatId>> {
        let before = self.channel_rows()?;
        let transaction = self.connection.unchecked_transaction()?;
        for channel in listed {
            self.ensure_chat(&channel.id, &channel.name)?;
            transaction.execute(
                "INSERT INTO channel_details
                     (chat, followed, followers, verified, invite_code, role, active)
                 VALUES (?1, 1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(chat) DO UPDATE SET followed = 1, followers = excluded.followers,
                     verified = excluded.verified, invite_code = excluded.invite_code,
                     role = excluded.role, active = excluded.active",
                params![
                    channel.id,
                    channel.followers.map(stored),
                    channel.verified,
                    channel.invite_code,
                    role_name(channel.role),
                    channel.active
                ],
            )?;
            // Followed again on the phone: its new posts are kept again.
            transaction.execute(
                "UPDATE chats SET \"left\" = 0 WHERE id = ?1 AND \"left\" != 0",
                params![channel.id],
            )?;
        }
        let ids = serde_json::to_string(&listed.iter().map(|one| &one.id).collect::<Vec<_>>())
            .unwrap_or_else(|_| "[]".into());
        transaction.execute(
            "INSERT INTO channel_details (chat, followed)
             SELECT id, 0 FROM chats WHERE id LIKE '%@newsletter'
                 AND id NOT IN (SELECT value FROM json_each(?1))
             ON CONFLICT(chat) DO UPDATE SET followed = 0",
            params![ids],
        )?;
        transaction.commit()?;
        Ok(self
            .channel_rows()?
            .into_iter()
            .filter(|row| !before.contains(row))
            .map(|(id, ..)| id)
            .collect())
    }

    /// Everything of the channels a list can change, to tell what it did.
    #[allow(clippy::type_complexity)]
    fn channel_rows(&self) -> Result<Vec<(ChatId, bool, Option<String>)>> {
        let mut statement = self.connection.prepare(&format!(
            "SELECT c.id, c.\"left\", {DETAILS_COLUMN} FROM chats c WHERE c.id LIKE '%@newsletter'"
        ))?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
        rows.collect()
    }

    pub fn set_channel_followed(&self, chat: &str, followed: bool) -> Result<()> {
        self.connection.execute(
            "INSERT INTO channel_details (chat, followed) VALUES (?1, ?2)
             ON CONFLICT(chat) DO UPDATE SET followed = excluded.followed",
            params![chat, followed],
        )?;
        Ok(())
    }

    /// The posts missing between the newest page and the older ones, if any.
    pub fn channel_gap(&self, chat: &str) -> Result<Option<ChannelGap>> {
        Ok(self
            .connection
            .query_row(
                "SELECT gap_before, gap_floor FROM channel_details WHERE chat = ?1",
                params![chat],
                |row| Ok(gap_from(row.get(0)?, row.get(1)?)),
            )
            .optional()?
            .flatten())
    }

    pub fn set_channel_gap(&self, chat: &str, gap: Option<ChannelGap>) -> Result<()> {
        self.connection.execute(
            "INSERT INTO channel_details (chat, gap_before, gap_floor) VALUES (?1, ?2, ?3)
             ON CONFLICT(chat) DO UPDATE SET gap_before = excluded.gap_before,
                 gap_floor = excluded.gap_floor",
            params![
                chat,
                gap.as_ref().map(|gap| stored(gap.before)),
                gap.as_ref().map(|gap| gap.floor_s)
            ],
        )?;
        Ok(())
    }

    /// The id a post with this server number is stored under.
    pub fn channel_post_by_server(&self, chat: &str, server_id: u64) -> Result<Option<String>> {
        self.connection
            .query_row(
                "SELECT id FROM channel_posts WHERE chat = ?1 AND server_id = ?2",
                params![chat, stored(server_id)],
                |row| row.get(0),
            )
            .optional()
    }

    /// Notes a stored post's server number, keeping counts it already has.
    pub fn put_channel_post(&self, chat: &str, server_id: u64, id: &str) -> Result<()> {
        self.connection.execute(
            "DELETE FROM channel_posts WHERE chat = ?1 AND id = ?2 AND server_id != ?3",
            params![chat, id, stored(server_id)],
        )?;
        self.connection.execute(
            "INSERT INTO channel_posts (chat, server_id, id) VALUES (?1, ?2, ?3)
             ON CONFLICT(chat, server_id) DO UPDATE SET id = excluded.id",
            params![chat, stored(server_id), id],
        )?;
        Ok(())
    }

    /// Whether anything changed. `views` of `None` keeps the count that is
    /// there: WhatsApp's live updates never carry it.
    pub fn set_channel_counts(
        &self,
        chat: &str,
        server_id: u64,
        views: Option<u64>,
        reactions: &[(String, u64)],
        votes: &[([u8; 32], u64)],
    ) -> Result<bool> {
        let votes: Vec<_> = votes
            .iter()
            .map(|(hash, count)| (hex(hash), count))
            .collect();
        let changed = self.connection.execute(
            "UPDATE channel_posts SET views = COALESCE(?3, views), reactions = ?4, votes = ?5
             WHERE chat = ?1 AND server_id = ?2
                 AND (views IS NOT COALESCE(?3, views) OR reactions != ?4 OR votes != ?5)",
            params![
                chat,
                stored(server_id),
                views.map(stored),
                serde_json::to_string(reactions).unwrap_or_else(|_| "[]".into()),
                serde_json::to_string(&votes).unwrap_or_else(|_| "[]".into())
            ],
        )?;
        Ok(changed > 0)
    }

    pub fn channel_counts(&self, chat: &str) -> Result<Vec<PostCounts>> {
        let mut statement = self.connection.prepare(
            "SELECT id, server_id, views, reactions, votes FROM channel_posts
             WHERE chat = ?1 ORDER BY server_id",
        )?;
        let rows = statement.query_map(params![chat], |row| {
            let votes: Vec<(String, u64)> = parsed(&row.get::<_, String>(4)?);
            Ok(PostCounts {
                id: row.get(0)?,
                server_id: counted(row.get(1)?),
                views: row.get::<_, Option<i64>>(2)?.map(counted),
                reactions: parsed(&row.get::<_, String>(3)?),
                votes: votes
                    .into_iter()
                    .filter_map(|(hash, count)| Some((unhex(&hash)?, count)))
                    .collect(),
            })
        })?;
        rows.collect()
    }

    /// The time of the newest stored post that is not among `except`.
    pub fn newest_channel_time(
        &self,
        chat: &str,
        except: &std::collections::HashSet<String>,
    ) -> Result<Option<i64>> {
        let except = serde_json::to_string(except).unwrap_or_else(|_| "[]".into());
        self.connection.query_row(
            "SELECT MAX(timestamp) FROM messages WHERE chat = ?1
                 AND id NOT IN (SELECT value FROM json_each(?2))",
            params![chat, except],
            |row| row.get(0),
        )
    }

    /// What a deleted channel leaves nothing of; clearing one keeps it.
    pub(super) fn forget_channel(&self, chat: &str) -> Result<()> {
        self.connection
            .execute("DELETE FROM channel_details WHERE chat = ?1", params![chat])?;
        Ok(())
    }
}

fn parsed<T: serde::de::DeserializeOwned>(text: &str) -> Vec<T> {
    serde_json::from_str(text).unwrap_or_default()
}

fn hex(bytes: &[u8; 32]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn unhex(text: &str) -> Option<[u8; 32]> {
    let bytes = (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(text.get(at..at + 2)?, 16).ok())
        .collect::<Option<Vec<_>>>()?;
    bytes.try_into().ok()
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::model::Chat;

    const NEWS: &str = "1@newsletter";
    const OLD: &str = "2@newsletter";

    fn listed(id: &str) -> ListedChannel {
        ListedChannel {
            id: id.into(),
            name: "News".into(),
            followers: Some(12_480),
            verified: true,
            invite_code: Some("abc".into()),
            role: ChannelRole::Admin,
            active: true,
        }
    }

    fn info(archive: &Archive, id: &str) -> Option<ChannelInfo> {
        archive
            .chat(id)
            .unwrap()
            .and_then(|chat: Chat| chat.channel)
    }

    #[test]
    fn listed_channels_keep_details_and_followed() {
        let archive = Archive::in_memory().unwrap();
        archive.ensure_chat(OLD, "Old").unwrap();
        archive.ensure_chat("1555@s.whatsapp.net", "Ada").unwrap();
        let mut changed = archive.set_channels_listed(&[listed(NEWS)]).unwrap();
        changed.sort();
        // One had no post yet, and so no chat.
        assert_eq!(changed, [NEWS, OLD]);
        assert_eq!(
            info(&archive, NEWS),
            Some(ChannelInfo {
                followed: true,
                followers: Some(12_480),
                verified: true,
                invite_code: Some("abc".into()),
                role: ChannelRole::Admin,
                active: true,
                gap: None,
            })
        );
        assert!(!info(&archive, OLD).unwrap().followed);
        assert_eq!(info(&archive, "1555@s.whatsapp.net"), None);
        assert!(
            archive
                .set_channels_listed(&[listed(NEWS)])
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn a_channel_listed_again_loses_its_left_mark_and_keeps_its_gap() {
        let archive = Archive::in_memory().unwrap();
        archive.set_channels_listed(&[listed(NEWS)]).unwrap();
        let gap = ChannelGap {
            before: 7,
            floor_s: 100,
        };
        archive.set_channel_gap(NEWS, Some(gap.clone())).unwrap();
        archive.set_left(NEWS, true).unwrap();
        archive.set_channels_listed(&[]).unwrap();
        assert!(!info(&archive, NEWS).unwrap().followed);
        archive.set_channels_listed(&[listed(NEWS)]).unwrap();
        let chat = archive.chat(NEWS).unwrap().unwrap();
        assert!(!chat.left);
        assert_eq!(chat.channel.unwrap().gap, Some(gap));
        archive.set_channel_gap(NEWS, None).unwrap();
        assert_eq!(archive.channel_gap(NEWS).unwrap(), None);
    }

    #[test]
    fn chat_row_reads_odd_channel_details() {
        let details = |role: &str, before: &str| {
            format!(
                r#"{{"followed":1,"followers":-1,"verified":0,"invite":null,"role":"{role}","active":2,"gap_before":{before},"gap_floor":5}}"#
            )
        };
        let odd = info_from(Some(details("guest", "null"))).unwrap();
        assert_eq!((odd.role, odd.followers), (ChannelRole::Follower, None));
        assert!(odd.active && odd.gap.is_none());
        assert!(
            info_from(Some(details("creator", "9")))
                .unwrap()
                .gap
                .is_some()
        );
        assert_eq!(info_from(Some("{}".into())), None);
        assert_eq!(info_from(None), None);
    }

    #[test]
    fn counts_change_once_and_keep_the_views() {
        let archive = Archive::in_memory().unwrap();
        let hash = [0xab; 32];
        let likes = vec![("👍".to_owned(), 412), ("❤️".to_owned(), 96)];
        archive.put_channel_post(NEWS, 5, "m").unwrap();
        let set = |views, votes: &[([u8; 32], u64)]| {
            archive
                .set_channel_counts(NEWS, 5, views, &likes, votes)
                .unwrap()
        };
        assert!(set(Some(8_100), &[(hash, 7)]));
        assert!(!set(Some(8_100), &[(hash, 7)]));
        assert!(!set(None, &[(hash, 7)]), "a live update has no views");
        assert!(
            !archive
                .set_channel_counts(NEWS, 6, None, &likes, &[])
                .unwrap()
        );
        // The same post under a number of its own, and another id for it.
        archive.put_channel_post(NEWS, 5, "real").unwrap();
        let counts = archive.channel_counts(NEWS).unwrap();
        assert_eq!(
            counts,
            [PostCounts {
                id: "real".into(),
                server_id: 5,
                views: Some(8_100),
                reactions: likes.clone(),
                votes: vec![(hash, 7)],
            }]
        );
        assert_eq!(
            archive.channel_post_by_server(NEWS, 5).unwrap().as_deref(),
            Some("real")
        );
        archive.put_channel_post(NEWS, 8, "real").unwrap();
        assert_eq!(archive.channel_post_by_server(NEWS, 5).unwrap(), None);
    }

    #[test]
    fn a_deleted_post_and_a_deleted_channel_leave_nothing() {
        let archive = Archive::in_memory().unwrap();
        archive.set_channels_listed(&[listed(NEWS)]).unwrap();
        for (id, time) in [("a", 100), ("b", 200)] {
            archive
                .insert_message(&crate::archive::tests::message(NEWS, id, time, false), None)
                .unwrap();
            archive
                .put_channel_post(NEWS, u64::try_from(time).unwrap(), id)
                .unwrap();
        }
        let without = |ids: &[&str]| {
            let except: HashSet<_> = ids.iter().map(ToString::to_string).collect();
            archive.newest_channel_time(NEWS, &except).unwrap()
        };
        assert_eq!(without(&[]), Some(200));
        assert_eq!(without(&["b"]), Some(100));
        assert_eq!(without(&["a", "b"]), None);
        archive
            .connection
            .execute("DELETE FROM messages WHERE id = 'a'", [])
            .unwrap();
        assert_eq!(archive.channel_counts(NEWS).unwrap().len(), 1);
        archive.clear_chat(NEWS).unwrap();
        assert!(archive.channel_counts(NEWS).unwrap().is_empty());
        assert!(info(&archive, NEWS).unwrap().followed, "clearing keeps it");
        archive.delete_chat(NEWS).unwrap();
        archive.ensure_chat(NEWS, "News").unwrap();
        assert_eq!(info(&archive, NEWS), None);
    }
}
