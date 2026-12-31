//! Channels for the Android app: what the server says of the followed ones,
//! pages of their posts, live counts, and a mute and a leave that tell how
//! they ended. The desktop sends none of these commands but `SetMuted` and
//! `LeaveGroup`.

use super::*;
use crate::archive::{ListedChannel, PostCounts};
use crate::backend::{ChannelFailure, PageFailure, PageSummary};
use crate::model::{ChannelGap, ChannelRole};
use whatsapp_rust::features::{
    NewsletterMessage, NewsletterMetadata, NewsletterRole, NewsletterState, NewsletterVerification,
};
use whatsapp_rust::wacore::types::message::{EditAttribute, MessageSource};

/// Posts the server is asked for at a time; fewer is the channel's start.
const CHANNEL_PAGE: u32 = 20;
const PAGE_PATIENCE: Duration = Duration::from_secs(30);
const MUTE_PATIENCE: Duration = Duration::from_secs(25);
const LEAVE_PATIENCE: Duration = Duration::from_secs(30);
/// Asked for again this long before live counts would stop.
const WATCH_MARGIN: u64 = 30;
const WATCH_LEAST: u64 = 60;

/// What the worker keeps of channels while it runs.
#[derive(Default)]
pub(super) struct Channels {
    /// Which connection a page or a watch was asked on.
    connection: u64,
    /// Posts that came by themselves on this connection: what was missed
    /// before it lies below them.
    live: HashMap<ChatId, HashSet<String>>,
    /// The page being filed, whose posts go out in its answer.
    page: Option<Filing>,
    /// The feeds on screen, and when to ask for their counts again; `None`
    /// while the server is being asked.
    watched: HashMap<ChatId, Option<Instant>>,
    mutes: HashMap<ChatId, PendingMute>,
    mute_generation: u64,
}

struct Filing {
    chat: ChatId,
    /// Older posts are never unread.
    older: bool,
    filed: Vec<String>,
}

struct PendingMute {
    generation: u64,
    /// What stands on the server as far as known, in the archive's terms.
    previous: Option<i64>,
}

/// A mute on its way.
#[derive(Clone, Debug)]
pub struct MuteAttempt {
    chat: ChatId,
    until: Option<i64>,
    generation: u64,
    session: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PageKind {
    Newest,
    Gap,
    Older,
}

impl Channels {
    /// Answers from before belong to a connection that is gone.
    pub(super) fn reconnect(&mut self) {
        self.connection = self.connection.wrapping_add(1);
        self.live.clear();
        let now = Instant::now();
        for due in self.watched.values_mut() {
            *due = Some(now);
        }
    }

    pub(super) fn forget_account(&mut self) {
        self.reconnect();
        self.watched.clear();
        self.mutes.clear();
    }

    /// Whether posts of `chat` are being filed from a page; keeps `id` for
    /// its answer.
    pub(super) fn files(&mut self, chat: &str, id: &str) -> bool {
        let Some(page) = self.page.as_mut().filter(|page| page.chat == chat) else {
            return false;
        };
        page.filed.push(id.to_owned());
        true
    }

    /// Whether a post being filed may count as unread, when the channel's
    /// read mark is `through`. A channel that was never read has no mark, and
    /// its first page must not light it up.
    pub(super) fn may_be_unread(&self, chat: &str, through: Option<i64>) -> bool {
        self.page
            .as_ref()
            .filter(|page| page.chat == chat)
            .is_none_or(|page| !page.older && through.is_some())
    }

    pub(super) fn mute_pending(&self, chat: &str) -> bool {
        self.mutes.contains_key(chat)
    }
}

pub(super) fn is_channel(chat: &str) -> bool {
    chat.ends_with("@newsletter")
}

pub(super) fn listed(metadata: &NewsletterMetadata) -> ListedChannel {
    let id = metadata.jid.to_string();
    ListedChannel {
        name: if metadata.name.trim().is_empty() {
            fallback_name(&id)
        } else {
            metadata.name.clone()
        },
        id,
        followers: Some(metadata.subscriber_count).filter(|count| *count > 0),
        verified: metadata.verification == NewsletterVerification::Verified,
        invite_code: metadata.invite_code.clone(),
        role: match metadata.role {
            Some(NewsletterRole::Owner) => ChannelRole::Creator,
            Some(NewsletterRole::Admin) => ChannelRole::Admin,
            _ => ChannelRole::Follower,
        },
        active: metadata.state == NewsletterState::Active,
    }
}

/// When the post was first published, in Unix seconds.
fn posted_at(post: &NewsletterMessage) -> i64 {
    i64::try_from(post.original_timestamp.unwrap_or(post.timestamp)).unwrap_or(i64::MAX)
}

/// A post's words as they are now: an edit may come wrapped in one.
fn current_body(message: &wa::Message) -> wa::Message {
    use wa::message::protocol_message::Type;
    message
        .get_base_message()
        .protocol_message
        .as_option()
        .filter(|protocol| protocol.r#type == Some(Type::MESSAGE_EDIT))
        .and_then(|protocol| protocol.edited_message.as_option())
        .unwrap_or(message)
        .clone()
}

/// Both of a channel's mutes: its own on the server, which WhatsApp Web
/// toggles, and the account's setting for the chat.
async fn mute_on_server(client: &Client, jid: &Jid, until: Option<i64>) -> Result<(), bool> {
    let own = client
        .newsletter()
        .set_admin_mute(jid, until.is_some())
        .await;
    if let Err(error) = own {
        log::debug!("channel mute not sent: {error}");
        return Err(false);
    }
    let actions = client.chat_actions();
    let setting = match until {
        None => actions.unmute_chat(jid).await,
        Some(0) => actions.mute_chat(jid).await,
        Some(seconds) => actions.mute_chat_until(jid, seconds * 1000).await,
    };
    setting.map_err(|error| {
        log::debug!("channel mute not synchronized: {error}");
        true
    })
}

impl Worker {
    pub(super) fn channels_listed(&mut self, generation: u64, listed: &[ListedChannel]) {
        if generation != self.channel_list_generation {
            return;
        }
        match self.archive.set_channels_listed(listed) {
            Ok(changed) => changed.iter().for_each(|chat| self.emit_chat(chat)),
            Err(error) => log::warn!("could not store the followed channels: {error}"),
        }
    }

    // Pages.

    fn page_answer(
        &self,
        chat: ChatId,
        request: u64,
        messages: Vec<Message>,
        result: Result<PageSummary, PageFailure>,
    ) {
        self.emit(Event::ChannelPage {
            chat,
            request,
            messages,
            result,
        });
    }

    pub(super) fn fetch_channel_page(&mut self, chat: ChatId, before: Option<u64>, request: u64) {
        let jid = Self::jid_of(&chat).filter(|_| is_channel(&chat));
        let (Some(client), Some(jid)) = (self.connected_client(), jid) else {
            return self.page_answer(chat, request, Vec::new(), Err(PageFailure::Offline));
        };
        let commands = self.commands.clone();
        let waker = self.waker.clone();
        let connection = self.channels.connection;
        tokio::spawn(async move {
            let newsletter = client.newsletter();
            let call = newsletter.get_messages(&jid, CHANNEL_PAGE, before);
            let result = match tokio::time::timeout(PAGE_PATIENCE, call).await {
                Ok(Ok(posts)) => Ok(posts),
                _ => {
                    log::debug!("channel page not fetched");
                    Err(())
                }
            };
            let _ = commands.send(Command::ChannelPageFetched {
                chat,
                before,
                request,
                connection,
                result,
            });
            waker.wake();
        });
    }

    pub(super) fn channel_page_fetched(
        &mut self,
        chat: ChatId,
        before: Option<u64>,
        request: u64,
        connection: u64,
        result: Result<Vec<NewsletterMessage>, ()>,
    ) {
        let Ok(posts) = result else {
            return self.page_answer(chat, request, Vec::new(), Err(PageFailure::Failed));
        };
        if connection != self.channels.connection {
            return self.page_answer(chat, request, Vec::new(), Err(PageFailure::Failed));
        }
        let (messages, counts, summary) = self.file_channel_page(&chat, before, posts);
        if !counts.is_empty() {
            self.emit(Event::ChannelCounts {
                chat: chat.clone(),
                counts,
            });
        }
        self.emit_chat(&chat);
        self.page_answer(chat, request, messages, Ok(summary));
    }

    fn file_channel_page(
        &mut self,
        chat: &ChatId,
        before: Option<u64>,
        mut posts: Vec<NewsletterMessage>,
    ) -> (Vec<Message>, Vec<PostCounts>, PageSummary) {
        posts.sort_by_key(|post| post.server_id);
        let gap = self.archive.channel_gap(chat).ok().flatten();
        let kind = match (before, &gap) {
            (None, _) => PageKind::Newest,
            (Some(before), Some(gap)) if gap.before == before => PageKind::Gap,
            _ => PageKind::Older,
        };
        let live = self.channels.live.get(chat).cloned().unwrap_or_default();
        let newest_before = self.archive.newest_channel_time(chat, &live).ok().flatten();
        self.channels.page = Some(Filing {
            chat: chat.clone(),
            older: kind == PageKind::Older,
            filed: Vec::new(),
        });
        let mut added = 0;
        let mut met_stored = false;
        let mut ids = HashSet::new();
        for post in &posts {
            let known = self.stored_post(chat, post);
            met_stored |= known.as_ref().is_some_and(|id| !live.contains(id));
            let is_new = known.is_none();
            if let Some(id) = self.file_channel_post(chat, post, known) {
                added += u32::from(is_new);
                self.keep_page_counts(chat, post);
                ids.insert(id);
            }
        }
        let filed = self
            .channels
            .page
            .take()
            .map_or(Vec::new(), |page| page.filed);
        self.settle_first_read(chat);

        let end = posts.len() < CHANNEL_PAGE as usize;
        let oldest = posts.first().map(|post| post.server_id);
        let oldest_time = posts.iter().map(posted_at).min();
        let down_to =
            |floor: Option<i64>| floor.is_none_or(|floor| oldest_time.is_none_or(|at| at <= floor));
        let (reached, gap) = match (kind, gap) {
            (PageKind::Older, gap) => (true, gap),
            // A stored post does not count here: two holes that joined have
            // stored posts between them.
            (PageKind::Gap, gap) => {
                let floor_s = gap.map_or(i64::MIN, |gap| gap.floor_s);
                let reached = end || down_to(Some(floor_s));
                (reached, open_gap(reached, oldest, Some(floor_s)))
            }
            (PageKind::Newest, gap) => {
                let reached = end || met_stored || down_to(newest_before);
                let floor = gap.as_ref().map(|gap| gap.floor_s).or(newest_before);
                let next = if reached {
                    gap
                } else {
                    open_gap(false, oldest, floor)
                };
                (reached, next)
            }
        };
        if kind != PageKind::Older
            && let Err(error) = self.archive.set_channel_gap(chat, gap.clone())
        {
            log::warn!("could not store a channel's gap: {error}");
        }
        let counts = self.archive.channel_counts(chat).unwrap_or_default();
        let counts = counts
            .into_iter()
            .filter(|post| ids.contains(&post.id))
            .collect();
        let messages = filed
            .iter()
            .filter_map(|id| self.archive.message(chat, id).ok().flatten())
            .map(|mut message| {
                self.polish(&mut message);
                message
            })
            .collect();
        let summary = PageSummary {
            added,
            reached,
            end,
            oldest,
            gap,
        };
        (messages, counts, summary)
    }

    fn stored_post(&self, chat: &str, post: &NewsletterMessage) -> Option<String> {
        if let Ok(Some(id)) = self.archive.channel_post_by_server(chat, post.server_id) {
            return Some(id);
        }
        let id = post.message_id.as_ref()?.to_string();
        matches!(self.archive.message(chat, &id), Ok(Some(_))).then_some(id)
    }

    /// Stores one post of a page, or what changed in it. Returns the id it
    /// has here, if it is here.
    fn file_channel_post(
        &mut self,
        chat: &ChatId,
        post: &NewsletterMessage,
        known: Option<String>,
    ) -> Option<String> {
        let removed = matches!(
            post.edit,
            EditAttribute::SenderRevoke | EditAttribute::AdminRevoke
        );
        let edited = post.edit == EditAttribute::AdminEdit;
        let Some(id) = known else {
            let message = post.message.as_ref().filter(|_| !removed)?;
            let id = self.file_new_post(chat, post, current_body(message))?;
            if edited {
                self.edit_post(chat, &id, message);
            }
            return Some(id);
        };
        let _ = self.archive.put_channel_post(chat, post.server_id, &id);
        if removed {
            let stands = self
                .archive
                .message(chat, &id)
                .ok()
                .flatten()
                .is_some_and(|stored| stored.content != Content::Revoked);
            if stands && self.revoke_here(chat, &id) {
                self.channels.files(chat, &id);
            }
        } else if edited
            && let Some(message) = &post.message
            && self.edit_post(chat, &id, message)
        {
            self.channels.files(chat, &id);
        }
        Some(id)
    }

    fn file_new_post(
        &mut self,
        chat: &ChatId,
        post: &NewsletterMessage,
        body: wa::Message,
    ) -> Option<String> {
        let jid = Self::jid_of(chat)?;
        let id = post
            .message_id
            .as_ref()
            .map_or_else(|| format!("nl-{}", post.server_id), ToString::to_string);
        let info = MessageInfo {
            id: id.as_str().into(),
            timestamp: whatsapp_rust::wacore::time::from_secs(posted_at(post))?,
            newsletter_server_id: Some(post.server_id),
            // Not news: a poll has votes already.
            is_offline: true,
            source: MessageSource {
                chat: jid.clone(),
                sender: jid,
                is_from_me: post.is_sender,
                ..Default::default()
            },
            ..Default::default()
        };
        self.ingest(&Arc::new(body), &info);
        matches!(self.archive.message(chat, &id), Ok(Some(_))).then_some(id)
    }

    /// Whether the stored post changed.
    fn edit_post(&mut self, chat: &str, id: &str, message: &wa::Message) -> bool {
        let body = current_body(message);
        let Some(mut content) = classify(&body) else {
            return false;
        };
        let Ok(Some(stored)) = self.archive.message(chat, id) else {
            return false;
        };
        content.keep_local_paths(&stored.content);
        if stored.edited && stored.content == content {
            return false;
        }
        let mentions = self.mentions_of(&recorded_mention_ids(body.get_base_message()));
        matches!(
            self.archive
                .set_edited_content(chat, id, &content, &mentions),
            Ok(true)
        )
    }

    fn keep_page_counts(&self, chat: &str, post: &NewsletterMessage) {
        let reactions: Vec<_> = post
            .reactions
            .iter()
            .map(|reaction| (reaction.code.clone(), reaction.count))
            .collect();
        let votes: Vec<_> = post
            .votes
            .iter()
            .map(|vote| (vote.option_hash, vote.count))
            .collect();
        let _ = self.archive.set_channel_counts(
            chat,
            post.server_id,
            post.views_count,
            &reactions,
            &votes,
        );
    }

    /// A channel that was never read starts as read with its first page.
    fn settle_first_read(&self, chat: &str) {
        let never_read = matches!(self.archive.read_through(chat), Ok(None));
        let nothing_new = matches!(self.archive.chat(chat), Ok(Some(row)) if row.unread == 0 && !row.marked_unread);
        if never_read && nothing_new {
            let _ = self.archive.mark_read(chat);
        }
    }

    /// A post was filed, from a page or by itself: notes its server number.
    pub(super) fn note_channel_post(&mut self, chat: &str, id: &str, server_id: Option<u64>) {
        let Some(server_id) = server_id.filter(|_| is_channel(chat)) else {
            return;
        };
        if !matches!(self.archive.message(chat, id), Ok(Some(_))) {
            return;
        }
        if let Err(error) = self.archive.put_channel_post(chat, server_id, id) {
            log::warn!("could not note a channel post: {error}");
        }
        if self.channels.page.is_none() {
            self.channels
                .live
                .entry(chat.to_owned())
                .or_default()
                .insert(id.to_owned());
        }
    }

    // Live counts.

    pub(super) fn watch_channel(&mut self, chat: ChatId, watch: bool) {
        if !watch {
            // The server stops by itself when it is not asked again.
            self.channels.watched.remove(&chat);
            return;
        }
        self.emit(Event::ChannelCounts {
            counts: self.archive.channel_counts(&chat).unwrap_or_default(),
            chat: chat.clone(),
        });
        self.channels.watched.insert(chat, Some(Instant::now()));
        self.renew_channel_watches();
    }

    pub(super) fn renew_channel_watches(&mut self) {
        let Some(client) = self
            .connected_client()
            .filter(|_| !self.channels.watched.is_empty())
        else {
            return;
        };
        let now = Instant::now();
        let connection = self.channels.connection;
        for (chat, due) in &mut self.channels.watched {
            let (Some(jid), true) = (Self::jid_of(chat), due.is_some_and(|due| due <= now)) else {
                continue;
            };
            *due = None;
            let chat = chat.clone();
            let client = client.clone();
            let commands = self.commands.clone();
            let waker = self.waker.clone();
            tokio::spawn(async move {
                let newsletter = client.newsletter();
                let call = newsletter.subscribe_live_updates(jid);
                let seconds = match tokio::time::timeout(PAGE_PATIENCE, call).await {
                    Ok(Ok(seconds)) => Some(seconds),
                    _ => {
                        log::debug!("channel counts not watched");
                        None
                    }
                };
                let _ = commands.send(Command::ChannelWatchStarted {
                    chat,
                    connection,
                    seconds,
                });
                waker.wake();
            });
        }
    }

    pub(super) fn channel_watch_started(
        &mut self,
        chat: &str,
        connection: u64,
        seconds: Option<u64>,
    ) {
        if connection != self.channels.connection {
            return;
        }
        if let Some(due) = self.channels.watched.get_mut(chat) {
            let wait = seconds
                .map_or(WATCH_LEAST, |seconds| seconds.saturating_sub(WATCH_MARGIN))
                .clamp(WATCH_LEAST, 3_600);
            *due = Some(Instant::now() + Duration::from_secs(wait));
        }
    }

    pub(super) fn channel_live_update(&self, update: &wa_events::NewsletterLiveUpdate) {
        let chat = update.newsletter_jid.to_string();
        let mut changed = HashSet::new();
        for post in &update.messages {
            let Ok(Some(id)) = self.archive.channel_post_by_server(&chat, post.server_id) else {
                continue;
            };
            let reactions: Vec<_> = post
                .reactions
                .iter()
                .map(|reaction| (reaction.code.clone(), reaction.count))
                .collect();
            let votes: Vec<_> = post
                .votes
                .iter()
                .map(|vote| (vote.option_hash, vote.count))
                .collect();
            if let Ok(true) =
                self.archive
                    .set_channel_counts(&chat, post.server_id, None, &reactions, &votes)
            {
                changed.insert(id);
            }
        }
        if changed.is_empty() {
            return;
        }
        let counts = self.archive.channel_counts(&chat).unwrap_or_default();
        self.emit(Event::ChannelCounts {
            chat,
            counts: counts
                .into_iter()
                .filter(|post| changed.contains(&post.id))
                .collect(),
        });
    }

    // Mute.

    fn mute_answer(&self, chat: ChatId, muted: bool, failure: Option<ChannelFailure>) {
        self.emit(Event::ChannelMuteFinished {
            chat,
            muted,
            failure,
        });
    }

    pub(super) fn mute_channel(&mut self, chat: ChatId, until: Option<i64>) {
        let before = self
            .archive
            .chat(&chat)
            .ok()
            .flatten()
            .and_then(|row| row.muted_until);
        let _ = self.archive.set_muted(&chat, until);
        self.emit_chat(&chat);
        let (Some(client), Some(jid)) = (self.connected_client(), Self::jid_of(&chat)) else {
            return self.mute_answer(chat, until.is_some(), Some(ChannelFailure::Offline));
        };
        let attempt = self.begin_mute(chat, until, before);
        let commands = self.commands.clone();
        let waker = self.waker.clone();
        tokio::spawn(async move {
            let call = mute_on_server(&client, &jid, until);
            let result = tokio::time::timeout(MUTE_PATIENCE, call).await;
            let _ = commands.send(Command::ChannelMuteSettled {
                attempt,
                ok: matches!(result, Ok(Ok(()))),
            });
            waker.wake();
            // The channel's own mute may stand alone: it goes back too.
            if matches!(result, Err(_) | Ok(Err(true))) {
                let newsletter = client.newsletter();
                let undo = newsletter.set_admin_mute(&jid, until.is_none());
                if !matches!(tokio::time::timeout(MUTE_PATIENCE, undo).await, Ok(Ok(()))) {
                    log::debug!("channel mute not put back");
                }
            }
        });
    }

    fn begin_mute(&mut self, chat: ChatId, until: Option<i64>, before: Option<i64>) -> MuteAttempt {
        self.channels.mute_generation = self.channels.mute_generation.wrapping_add(1);
        let generation = self.channels.mute_generation;
        // What an unanswered mute showed never stood on the server.
        self.channels
            .mutes
            .entry(chat.clone())
            .and_modify(|pending| pending.generation = generation)
            .or_insert(PendingMute {
                generation,
                previous: before,
            });
        MuteAttempt {
            chat,
            until,
            generation,
            session: self.account_session,
        }
    }

    pub(super) fn channel_mute_settled(&mut self, attempt: MuteAttempt, ok: bool) {
        if attempt.session != self.account_session {
            return;
        }
        let Some(pending) = self.channels.mutes.get_mut(&attempt.chat) else {
            return;
        };
        if pending.generation != attempt.generation {
            if ok {
                pending.previous = attempt.until;
            }
            return;
        }
        let previous = pending.previous;
        self.channels.mutes.remove(&attempt.chat);
        if !ok {
            let _ = self.archive.set_muted(&attempt.chat, previous);
            self.emit_chat(&attempt.chat);
        }
        let failure = (!ok).then_some(ChannelFailure::Refused);
        self.mute_answer(attempt.chat, attempt.until.is_some(), failure);
    }

    // Leave.

    fn channel_not_left(&self, chat: ChatId, failure: ChannelFailure) {
        self.emit(Event::Error("Could not leave the channel.".into()));
        // Rolls back the mark the interface made when the menu was used.
        self.emit_chat(&chat);
        self.emit(Event::ChannelLeft {
            chat,
            failure: Some(failure),
        });
    }

    pub(super) fn leave_channel(&mut self, chat: ChatId, archive: bool) {
        let (Some(client), Some(jid)) = (self.connected_client(), Self::jid_of(&chat)) else {
            return self.channel_not_left(chat, ChannelFailure::Offline);
        };
        let commands = self.commands.clone();
        let waker = self.waker.clone();
        let session = self.account_session;
        tokio::spawn(async move {
            let newsletter = client.newsletter();
            let call = newsletter.leave(&jid);
            let mut left = matches!(tokio::time::timeout(LEAVE_PATIENCE, call).await, Ok(Ok(())));
            if !left {
                // It may have been carried out all the same: the list tells.
                log::warn!("could not leave channel");
                let list = newsletter.list_subscribed();
                left = matches!(
                    tokio::time::timeout(LEAVE_PATIENCE, list).await,
                    Ok(Ok(list)) if list.iter().all(|channel| channel.jid != jid)
                );
            }
            let _ = commands.send(Command::ChannelLeaveSettled {
                chat,
                archive,
                session,
                left,
            });
            waker.wake();
        });
    }

    pub(super) fn channel_leave_settled(
        &mut self,
        chat: ChatId,
        archive: bool,
        session: u64,
        left: bool,
    ) {
        if session != self.account_session {
            return;
        }
        if !left {
            return self.channel_not_left(chat, ChannelFailure::Refused);
        }
        let _ = self.archive.set_channel_followed(&chat, false);
        self.finish_leave(&chat, archive);
        self.emit(Event::ChannelLeft {
            chat,
            failure: None,
        });
    }
}

fn open_gap(reached: bool, oldest: Option<u64>, floor_s: Option<i64>) -> Option<ChannelGap> {
    Some(ChannelGap {
        before: oldest.filter(|_| !reached)?,
        floor_s: floor_s?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use whatsapp_rust::features::NewsletterMessageType;
    use whatsapp_rust::wacore::poll::compute_option_hash;

    const NEWS: &str = "1@newsletter";

    type Events = std::sync::mpsc::Receiver<Event>;

    fn setup() -> (Worker, Events) {
        let (worker, events, _inbox, _wa) = super::super::receipt_tests::worker();
        worker.archive.ensure_chat(NEWS, "News").unwrap();
        (worker, events)
    }

    fn text(words: &str) -> wa::Message {
        let mut message = wa::Message::default();
        message.conversation = Some(words.into());
        message
    }

    /// Post `number`, published at `number * 100`.
    fn post(number: u64) -> NewsletterMessage {
        post_as(
            number,
            EditAttribute::Empty,
            Some(text(&format!("post {number}"))),
        )
    }

    fn post_as(number: u64, edit: EditAttribute, body: Option<wa::Message>) -> NewsletterMessage {
        NewsletterMessage::builder()
            .message_id(format!("M{number}").try_into().unwrap())
            .server_id(number)
            .timestamp(number * 100 + 7)
            .original_timestamp(number * 100)
            .message_type(NewsletterMessageType::Text)
            .edit(edit)
            .is_sender(false)
            .maybe_message(body)
            .views_count(number * 10)
            .is_wamo_sub(false)
            .build()
    }

    fn posts(numbers: std::ops::RangeInclusive<u64>) -> Vec<NewsletterMessage> {
        numbers.map(post).collect()
    }

    struct Answer {
        ids: Vec<String>,
        result: Result<PageSummary, PageFailure>,
        others: Vec<Event>,
    }

    async fn answered(
        worker: &mut Worker,
        events: &Events,
        before: Option<u64>,
        result: Result<Vec<NewsletterMessage>, ()>,
    ) -> Answer {
        while events.try_recv().is_ok() {}
        let connection = worker.channels.connection;
        worker
            .handle_command(Command::ChannelPageFetched {
                chat: NEWS.into(),
                before,
                request: 9,
                connection,
                result,
            })
            .await;
        let mut others = Vec::new();
        for event in events.try_iter() {
            match event {
                Event::ChannelPage {
                    chat,
                    request,
                    messages,
                    result,
                } => {
                    assert_eq!((chat.as_str(), request), (NEWS, 9));
                    let ids = messages.into_iter().map(|message| message.id).collect();
                    return Answer {
                        ids,
                        result,
                        others,
                    };
                }
                other => others.push(other),
            }
        }
        panic!("no answer");
    }

    async fn page(
        worker: &mut Worker,
        events: &Events,
        before: Option<u64>,
        posts: Vec<NewsletterMessage>,
    ) -> PageSummary {
        answered(worker, events, before, Ok(posts))
            .await
            .result
            .unwrap()
    }

    fn row(worker: &Worker) -> Chat {
        worker.archive.chat(NEWS).unwrap().unwrap()
    }

    fn gap(before: u64, floor_s: i64) -> Option<ChannelGap> {
        Some(ChannelGap { before, floor_s })
    }

    /// A post that came by itself.
    fn live(worker: &mut Worker, number: u64) {
        let jid: Jid = NEWS.parse().unwrap();
        let info = MessageInfo {
            id: format!("M{number}").into(),
            timestamp: whatsapp_rust::wacore::time::from_secs(i64::try_from(number).unwrap() * 100)
                .unwrap(),
            newsletter_server_id: Some(number),
            source: MessageSource {
                chat: jid.clone(),
                sender: jid,
                ..Default::default()
            },
            ..Default::default()
        };
        worker.ingest(&Arc::new(text("live")), &info);
    }

    #[tokio::test]
    async fn a_page_travels_in_its_answer_and_never_notifies() {
        let (mut worker, events) = setup();
        let answer = answered(&mut worker, &events, None, Ok(posts(1..=20))).await;
        assert_eq!(answer.ids.len(), 20);
        assert_eq!(answer.ids[0], "M1");
        assert_eq!(
            answer.result,
            Ok(PageSummary {
                added: 20,
                reached: true,
                end: false,
                oldest: Some(1),
                gap: None
            })
        );
        assert!(matches!(
            &answer.others[..],
            [Event::ChannelCounts { counts, .. }, Event::ChatUpdated(_)] if counts.len() == 20
                && counts[0].views == Some(10)
        ));
        let first = worker.archive.message(NEWS, "M1").unwrap().unwrap();
        assert_eq!(first.timestamp, 100, "when it was first posted");
    }

    #[tokio::test]
    async fn the_first_page_of_a_channel_is_read() {
        let (mut worker, events) = setup();
        page(&mut worker, &events, None, posts(1..=20)).await;
        assert_eq!(row(&worker).unread, 0);
        // From here on what is newer than the read mark is unread.
        page(&mut worker, &events, None, posts(10..=23)).await;
        assert_eq!(row(&worker).unread, 3);
    }

    #[tokio::test]
    async fn older_posts_are_never_unread() {
        let (mut worker, events) = setup();
        page(&mut worker, &events, None, posts(41..=60)).await;
        worker.archive.mark_read_to(NEWS, "M41").unwrap();
        let unread = row(&worker).unread;
        let summary = page(&mut worker, &events, Some(41), posts(30..=40)).await;
        assert!(summary.end);
        assert_eq!(summary.added, 11);
        assert_eq!(row(&worker).unread, unread);
    }

    #[tokio::test]
    async fn a_channel_post_never_unarchives() {
        let (mut worker, events) = setup();
        worker.keep_chats_archived = false;
        worker.archive.set_archived_at(NEWS, true, 1).unwrap();
        live(&mut worker, 5);
        page(&mut worker, &events, None, posts(1..=20)).await;
        assert!(row(&worker).archived);
    }

    #[tokio::test]
    async fn a_page_matches_by_server_number_and_by_id() {
        let (mut worker, events) = setup();
        page(&mut worker, &events, None, posts(1..=5)).await;
        // Stored before server numbers were kept.
        let old = crate::archive::tests::message(NEWS, "M6", 600, false);
        worker.archive.insert_message(&old, None).unwrap();
        let mut nameless = post(5);
        nameless.message_id = None;
        let summary = page(&mut worker, &events, None, vec![nameless, post(6), post(7)]).await;
        assert_eq!(summary.added, 1);
        assert_eq!(
            worker.archive.channel_post_by_server(NEWS, 6).unwrap(),
            Some("M6".into())
        );
        let mut unnamed = post(8);
        unnamed.message_id = None;
        page(&mut worker, &events, None, vec![unnamed]).await;
        assert!(worker.archive.message(NEWS, "nl-8").unwrap().is_some());
    }

    #[tokio::test]
    async fn a_page_applies_edits_and_removals_once() {
        let (mut worker, events) = setup();
        page(&mut worker, &events, None, posts(1..=3)).await;
        let changed = || {
            vec![
                post_as(1, EditAttribute::AdminEdit, Some(text("better"))),
                post_as(2, EditAttribute::AdminRevoke, None),
                post_as(3, EditAttribute::Empty, Some(text("post 3"))),
                post_as(4, EditAttribute::AdminEdit, Some(text("edited before"))),
                post_as(5, EditAttribute::AdminRevoke, None),
            ]
        };
        let answer = answered(&mut worker, &events, None, Ok(changed())).await;
        assert_eq!(answer.ids, ["M1", "M2", "M4"]);
        assert_eq!(answer.result.unwrap().added, 1);
        let stored = |worker: &Worker, id| worker.archive.message(NEWS, id).unwrap();
        let first = stored(&worker, "M1").unwrap();
        assert_eq!(first.content, Content::text("better"));
        assert!(first.edited && first.timestamp == 100);
        assert_eq!(stored(&worker, "M2").unwrap().content, Content::Revoked);
        assert!(stored(&worker, "M4").unwrap().edited);
        assert!(stored(&worker, "M5").is_none());
        let again = answered(&mut worker, &events, None, Ok(changed())).await;
        assert!(again.ids.is_empty());
    }

    #[tokio::test]
    async fn gap_pages_close_the_gap_when_they_reach_the_floor() {
        let (mut worker, events) = setup();
        page(&mut worker, &events, None, posts(1..=20)).await;
        let newest = page(&mut worker, &events, None, posts(61..=80)).await;
        assert!(!newest.reached);
        assert_eq!(newest.gap, gap(61, 2000));
        assert_eq!(row(&worker).channel.unwrap().gap, newest.gap);
        // Scrolled up elsewhere: an older page changes no gap.
        let older = page(&mut worker, &events, Some(1), Vec::new()).await;
        assert_eq!(older.gap, newest.gap);
        let first = page(&mut worker, &events, Some(61), posts(41..=60)).await;
        assert_eq!(first.gap, gap(41, 2000));
        let second = page(&mut worker, &events, Some(41), posts(21..=40)).await;
        assert_eq!(second.gap, gap(21, 2000));
        let last = page(&mut worker, &events, Some(21), posts(1..=20)).await;
        assert!(last.reached && last.gap.is_none());
        assert_eq!(row(&worker).channel.unwrap().gap, None);
    }

    #[tokio::test]
    async fn a_second_hole_joins_the_open_one() {
        let (mut worker, events) = setup();
        page(&mut worker, &events, None, posts(1..=20)).await;
        page(&mut worker, &events, None, posts(61..=80)).await;
        // The newest page again, now stored: the gap stays.
        let same = page(&mut worker, &events, None, posts(61..=80)).await;
        assert_eq!(same.gap, gap(61, 2000));
        let far = page(&mut worker, &events, None, posts(141..=160)).await;
        assert_eq!(far.gap, gap(141, 2000));
        // It meets the posts between the holes, which do not close it.
        let between = page(&mut worker, &events, Some(141), posts(75..=94)).await;
        assert_eq!(between.gap, gap(75, 2000));
    }

    #[tokio::test]
    async fn a_live_post_does_not_hide_what_was_missed_below_it() {
        let (mut worker, events) = setup();
        page(&mut worker, &events, None, posts(1..=20)).await;
        worker.channels.reconnect();
        live(&mut worker, 80);
        assert_eq!(
            worker.archive.channel_post_by_server(NEWS, 80).unwrap(),
            Some("M80".into())
        );
        let summary = page(&mut worker, &events, None, posts(61..=80)).await;
        assert_eq!((summary.added, summary.gap), (19, gap(61, 2000)));
    }

    #[tokio::test]
    async fn a_page_that_failed_or_came_late_stores_nothing() {
        let (mut worker, events) = setup();
        let failed = answered(&mut worker, &events, None, Err(())).await;
        assert_eq!(failed.result, Err(PageFailure::Failed));
        worker
            .handle_command(Command::ChannelPageFetched {
                chat: NEWS.into(),
                before: None,
                request: 1,
                connection: worker.channels.connection.wrapping_add(1),
                result: Ok(posts(1..=2)),
            })
            .await;
        worker
            .handle_command(Command::FetchChannelPage {
                chat: NEWS.into(),
                before: None,
                request: 2,
            })
            .await;
        let answers: Vec<_> = events
            .try_iter()
            .filter_map(|event| match event {
                Event::ChannelPage {
                    request, result, ..
                } => Some((request, result)),
                _ => None,
            })
            .collect();
        assert_eq!(
            answers,
            [
                (1, Err(PageFailure::Failed)),
                (2, Err(PageFailure::Offline))
            ]
        );
        assert!(worker.archive.message(NEWS, "M1").unwrap().is_none());
    }

    #[tokio::test]
    async fn live_counts_change_what_is_stored_but_not_the_views() {
        let (mut worker, events) = setup();
        page(&mut worker, &events, None, posts(1..=2)).await;
        let hash = compute_option_hash("Yes");
        let update = |count| {
            let message = |server_id| {
                wa_events::NewsletterLiveUpdateMessage::builder()
                    .server_id(server_id)
                    .reactions(vec![
                        wa_events::NewsletterLiveUpdateReaction::builder()
                            .code("👍".into())
                            .count(count)
                            .build(),
                    ])
                    .votes(vec![
                        wa_events::NewsletterLiveUpdatePollVote::builder()
                            .option_hash(hash)
                            .count(3)
                            .build(),
                    ])
                    .build()
            };
            Arc::new(wa_events::Event::NewsletterLiveUpdate(
                wa_events::NewsletterLiveUpdate::builder()
                    .newsletter_jid(NEWS.parse().unwrap())
                    .messages(vec![message(2), message(77)])
                    .build(),
            ))
        };
        while events.try_recv().is_ok() {}
        worker.handle_wa_event(update(4)).await;
        worker.handle_wa_event(update(4)).await;
        let told: Vec<_> = events.try_iter().collect();
        let [Event::ChannelCounts { counts, .. }] = &told[..] else {
            panic!("told once, for the post that is here");
        };
        assert_eq!(
            counts[..],
            [PostCounts {
                id: "M2".into(),
                server_id: 2,
                views: Some(20),
                reactions: vec![("👍".into(), 4)],
                votes: vec![(hash, 3)],
            }]
        );
        worker.watch_channel(NEWS.into(), true);
        assert!(matches!(
            events.try_recv(),
            Ok(Event::ChannelCounts { counts, .. }) if counts.len() == 2
        ));
    }

    #[tokio::test]
    async fn a_watch_is_renewed_until_it_stops() {
        let (mut worker, _events) = setup();
        worker.watch_channel(NEWS.into(), true);
        let due = |worker: &Worker| {
            worker.channels.watched[NEWS].map(|due| due.saturating_duration_since(Instant::now()))
        };
        let connection = worker.channels.connection;
        worker.channel_watch_started(NEWS, connection, Some(120));
        assert!(due(&worker).unwrap() > Duration::from_secs(80));
        worker.channels.reconnect();
        assert_eq!(due(&worker), Some(Duration::ZERO));
        worker.channel_watch_started(NEWS, connection, Some(120));
        assert_eq!(due(&worker), Some(Duration::ZERO), "an answer from before");
        worker.watch_channel(NEWS.into(), false);
        worker.channel_watch_started(NEWS, connection.wrapping_add(1), Some(120));
        assert!(worker.channels.watched.is_empty());
    }

    fn mute_answers(events: &Events) -> Vec<(bool, Option<ChannelFailure>)> {
        events
            .try_iter()
            .filter_map(|event| match event {
                Event::ChannelMuteFinished { muted, failure, .. } => Some((muted, failure)),
                _ => None,
            })
            .collect()
    }

    fn try_mute(worker: &mut Worker, until: Option<i64>) -> MuteAttempt {
        let before = row(worker).muted_until;
        worker.archive.set_muted(NEWS, until).unwrap();
        worker.begin_mute(NEWS.into(), until, before)
    }

    #[tokio::test]
    async fn a_mute_tells_how_it_ended() {
        let (mut worker, events) = setup();
        let taken = try_mute(&mut worker, Some(0));
        worker.channel_mute_settled(taken, true);
        assert_eq!(row(&worker).muted_until, Some(0));
        let refused = try_mute(&mut worker, None);
        worker
            .handle_command(Command::ChannelMutes(vec![(NEWS.into(), true)]))
            .await;
        assert_eq!(row(&worker).muted_until, None, "still on its way");
        worker.channel_mute_settled(refused, false);
        assert_eq!(row(&worker).muted_until, Some(0));
        assert_eq!(
            mute_answers(&events),
            [(true, None), (false, Some(ChannelFailure::Refused))]
        );
        worker
            .handle_command(Command::SetMuted(NEWS.into(), None))
            .await;
        assert_eq!(
            mute_answers(&events),
            [(false, Some(ChannelFailure::Offline))]
        );
        assert_eq!(row(&worker).muted_until, None, "as on the desktop");
    }

    #[tokio::test]
    async fn only_the_newest_mute_answers_and_goes_back_to_what_stood() {
        let (mut worker, events) = setup();
        let first = try_mute(&mut worker, Some(0));
        let second = try_mute(&mut worker, None);
        let third = try_mute(&mut worker, Some(0));
        worker.channel_mute_settled(first.clone(), false);
        worker.channel_mute_settled(second, false);
        assert!(mute_answers(&events).is_empty());
        worker.channel_mute_settled(third, false);
        assert_eq!(row(&worker).muted_until, None);
        worker.channel_mute_settled(first, true);
        let other = try_mute(&mut worker, Some(0));
        worker.account_session += 1;
        worker.channel_mute_settled(other, true);
        assert_eq!(mute_answers(&events).len(), 1);
    }

    #[tokio::test]
    async fn a_leave_tells_how_it_ended() {
        let (mut worker, events) = setup();
        let settled = |session, left| Command::ChannelLeaveSettled {
            chat: NEWS.into(),
            archive: false,
            session,
            left,
        };
        let session = worker.account_session;
        worker
            .handle_command(Command::LeaveGroup {
                chat: NEWS.into(),
                archive: false,
            })
            .await;
        worker.handle_command(settled(session, false)).await;
        assert!(!row(&worker).left);
        worker.handle_command(settled(session + 1, true)).await;
        // A late answer counts on a newer connection too.
        worker.channels.reconnect();
        worker.handle_command(settled(session, true)).await;
        let left = row(&worker);
        assert!(left.left && !left.channel.unwrap().followed);
        let answers: Vec<_> = events
            .try_iter()
            .filter_map(|event| match event {
                Event::ChannelLeft { failure, .. } => Some(failure),
                _ => None,
            })
            .collect();
        assert_eq!(
            answers,
            [
                Some(ChannelFailure::Offline),
                Some(ChannelFailure::Refused),
                None
            ]
        );
    }

    #[tokio::test]
    async fn a_list_tells_of_the_channels_it_changed() {
        let (mut worker, events) = setup();
        let fresh = ListedChannel {
            id: "2@newsletter".into(),
            name: "Fresh".into(),
            followers: None,
            verified: true,
            invite_code: None,
            role: ChannelRole::Follower,
            active: true,
        };
        let generation = worker.channel_list_generation;
        for generation in [generation.wrapping_add(1), generation, generation] {
            worker
                .handle_command(Command::ChannelsListed {
                    generation,
                    channels: vec![fresh.clone()],
                })
                .await;
        }
        let mut told: Vec<_> = events
            .try_iter()
            .filter_map(|event| match event {
                Event::ChatUpdated(chat) => Some((chat.id, chat.channel.unwrap().followed)),
                _ => None,
            })
            .collect();
        told.sort();
        assert_eq!(
            told,
            [(NEWS.to_owned(), false), ("2@newsletter".into(), true)]
        );
    }

    #[tokio::test]
    async fn reading_a_channel_sends_no_receipts() {
        let (mut worker, events) = setup();
        page(&mut worker, &events, None, posts(1..=2)).await;
        live(&mut worker, 3);
        assert_eq!(row(&worker).unread, 1);
        worker.mark_read(NEWS.into(), false);
        assert_eq!(row(&worker).unread, 0);
    }
}
