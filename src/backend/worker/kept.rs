//! Chats that stay on this device when it is no longer linked.
//!
//! A core-only build (Android) keeps the archive at a logout: the chats can
//! be read, nothing is sent, and no pairing starts before the app asks for
//! it. The desktop clears the account and pairs again, as it always has
//! ([`Worker::keeps_chats`]).
//!
//! Whether there are kept chats is worked out at every start, from whose
//! archive this is and whose session, and never remembered: a logout writes
//! the archive in a batch and deletes the session's files at once, so a
//! process that ends in between would leave a note behind that is wrong.

use super::*;
use crate::backend::sticker_import::ImportError;
use crate::backend::{LocalData, ProfileChange, ProfileOutcome};
use whatsapp_rust::store::DeviceStore;

/// How long another number's link may take to connect, so that it can be
/// ended there too.
const OTHER_NUMBER_WAIT: Duration = Duration::from_secs(30);

/// Whose session lies on the disk.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Session {
    /// No session, or one that no phone has confirmed.
    None,
    Of(Jid),
    /// It may be the account's: nothing is concluded from it.
    Unreadable,
}

/// Reads whose session there is, without connecting. Makes no file.
pub(super) async fn session_of(path: &Path) -> Session {
    match path.try_exists() {
        Ok(false) => return Session::None,
        Ok(true) => {}
        Err(_) => return Session::Unreadable,
    }
    let Ok(store) = device_store::open(path).await else {
        return Session::Unreadable;
    };
    match store.load().await {
        Ok(device) => device
            .and_then(|device| device.pn)
            .map_or(Session::None, Session::Of),
        Err(_) => Session::Unreadable,
    }
}

/// Whether two ids are one number: either may name a device, or none.
fn same_number(a: &Jid, b: &Jid) -> bool {
    a.user_base() == b.user_base()
}

/// What this device holds, from its session, the archive's own number and
/// whether there are chats.
pub(super) fn local_data(session: &Session, me: Option<&str>, chats: bool) -> LocalData {
    let own = me.and_then(Worker::jid_of);
    match (session, own) {
        (Session::Unreadable, _) => LocalData::Linked,
        // The first connection ended before its first batch of writes did.
        (Session::Of(_), None) => LocalData::Linked,
        (Session::Of(session), Some(own)) if same_number(session, &own) => LocalData::Linked,
        (_, Some(_)) => LocalData::Kept(me.map(str::to_owned)),
        (Session::None, None) if me.is_none() && !chats => LocalData::Empty,
        _ => LocalData::Kept(None),
    }
}

/// What becomes of a command while nothing is linked.
enum WhileKept {
    /// It is about the link itself.
    AsEver(Command),
    /// It reads the archive, or finds no connection and says so.
    Unlinked(Command),
    Done,
}

impl Worker {
    pub(super) fn is_kept(&self) -> bool {
        matches!(self.local, LocalData::Kept(_))
    }

    pub(super) fn say_local_data(&mut self, local: LocalData) {
        self.local = local.clone();
        self.emit(Event::LocalData(local));
    }

    /// The start's own look, before the first link status. True when a link
    /// may start.
    pub(super) async fn begin_local_data(&mut self) -> bool {
        if !self.keeps_chats {
            self.say_local_data(if self.me_pn.is_some() {
                LocalData::Linked
            } else {
                LocalData::Empty
            });
            return true;
        }
        let me = match self.archive.meta("me_pn") {
            Ok(me) => me,
            Err(error) => {
                log::error!("could not read whose archive this is: {error}");
                self.set_status(LinkStatus::Failed(
                    "The message archive could not be read".to_owned(),
                ));
                return false;
            }
        };
        let session = session_of(&self.dirs.session_db()).await;
        let chats = self.archive.chats().map_or(true, |chats| !chats.is_empty());
        let local = local_data(&session, me.as_deref(), chats);
        let kept = matches!(local, LocalData::Kept(_));
        if kept {
            // Another number's link that was not ended before the process was.
            if matches!(session, Session::Of(_)) {
                self.delete_session();
            }
            self.settle_kept();
        }
        self.say_local_data(local);
        if kept {
            log::info!("link: none, the chats are kept");
            self.set_status(LinkStatus::LoggedOut);
        }
        !kept
    }

    /// The link is over, and the chats stay.
    pub(super) async fn keep_account(&mut self) {
        self.put_back_reactions();
        self.end_session().await;
        let chats = self.archive.chats().map_or(true, |chats| !chats.is_empty());
        let local = local_data(&Session::None, self.me_pn.as_deref(), chats);
        let empty = local == LocalData::Empty;
        if !empty {
            self.settle_kept();
        }
        self.say_local_data(local);
        self.set_status(LinkStatus::LoggedOut);
        if empty {
            self.start_bot().await;
        }
    }

    /// Nothing that was on its way, or waited, goes out by itself when this
    /// device is linked again. Doing it twice changes nothing.
    pub(super) fn settle_kept(&mut self) {
        match self.archive.settle_unsent() {
            Ok(0) => {}
            Ok(failed) => log::info!("link: {failed} messages were not sent"),
            Err(error) => log::warn!("could not settle what was not sent: {error}"),
        }
        self.outbox_sending = None;
        // Without this nothing would ever show: only a connection asks for
        // the locked chats.
        if !self.privacy_ready && self.privacy_reveal_at.is_none() {
            self.privacy_reveal_at = Some(Instant::now() + PRIVACY_GRACE);
        }
        self.emit_chats();
        self.emit(Event::Outbox(Vec::new()));
    }

    /// Own reactions WhatsApp has not answered for go back to what it is
    /// known to have.
    fn put_back_reactions(&mut self) {
        for ((chat, id), attempts) in std::mem::take(&mut self.reaction_attempts) {
            let chat = self.canonical_str(&chat);
            self.show_own_reaction(&chat, &id, &attempts.known.1);
        }
    }

    pub(super) fn delete_session(&self) {
        let session = self.dirs.session_db();
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let mut path = session.clone().into_os_string();
            path.push(suffix);
            let _ = std::fs::remove_file(path);
        }
    }

    pub(super) async fn start_pairing(&mut self) {
        if !self.is_kept() || self.client.is_some() {
            return;
        }
        self.delete_session();
        self.start_bot().await;
        self.unlinked_without_a_client();
    }

    /// A pairing that could not begin leaves the chats as they were.
    pub(super) fn unlinked_without_a_client(&mut self) {
        if self.is_kept() && self.client.is_none() {
            self.set_status(LinkStatus::LoggedOut);
        }
    }

    // --- a phone confirmed the pairing -------------------------------------

    /// Whether `pn` may have this archive. Another number may not: its link
    /// is ended as soon as it is up, and nothing of it is filed.
    pub(super) fn pairing_confirmed(&mut self, pn: &Jid) -> bool {
        if let LocalData::Kept(own) = &self.local {
            let own = own.as_deref().and_then(Self::jid_of);
            if !own.is_some_and(|own| same_number(&own, pn)) {
                log::info!("link: another number");
                self.other_number = Some(Instant::now());
                self.set_status(LinkStatus::Connecting);
                return false;
            }
            // Chats may have been locked on the phone meanwhile: they are
            // held back until it has said so, as on a first link.
            let _ = self.archive.set_meta("chat_privacy_ready_v1", "");
            self.privacy_ready = false;
            self.privacy_confirmed = false;
            self.privacy_reveal_at = Some(Instant::now() + PRIVACY_GRACE);
        }
        self.say_local_data(LocalData::Linked);
        true
    }

    /// Takes every event of another number's link. True when `event` was one.
    pub(super) async fn other_number_event(&mut self, event: &wa_events::Event) -> bool {
        if self.other_number.is_none() {
            return false;
        }
        if matches!(event, wa_events::Event::Connected(_)) {
            if let Some(client) = self.client.clone() {
                let _ = client.logout().await;
            }
            self.end_other_number().await;
        }
        true
    }

    /// It never connected.
    pub(super) async fn expire_other_number(&mut self) {
        if self
            .other_number
            .is_some_and(|since| since.elapsed() >= OTHER_NUMBER_WAIT)
        {
            self.end_other_number().await;
        }
    }

    async fn end_other_number(&mut self) {
        // Raises the session first: what its link still says is not heard.
        self.end_session().await;
        self.other_number = None;
        self.emit(Event::OtherNumber);
        let local = self.local.clone();
        self.say_local_data(local);
        self.set_status(LinkStatus::LoggedOut);
    }

    // --- commands while nothing is linked ------------------------------------

    /// Runs `command` as there is no link. Once pairing has begun there is a
    /// client, and many handlers ask only for that before they write: they do
    /// not see it.
    pub(super) async fn handle_while_kept(&mut self, command: Command) {
        match self.while_kept(command) {
            WhileKept::AsEver(command) => self.run_command(command).await,
            WhileKept::Unlinked(command) => {
                let client = self.client.take();
                self.run_command(command).await;
                if self.client.is_none() {
                    self.client = client;
                }
            }
            WhileKept::Done => {}
        }
    }

    fn while_kept(&mut self, command: Command) -> WhileKept {
        match command {
            Command::PairWithPhone(_)
            | Command::PairCode { .. }
            | Command::Relink
            | Command::Reconnect
            | Command::StartPairing
            | Command::SetProxy(_)
            | Command::Unlink
            | Command::RemoveAccount
            | Command::Shutdown => WhileKept::AsEver(command),
            Command::SendText {
                chat,
                text,
                quoting,
                ..
            } => {
                self.refuse(chat, quoting, Unsent::Text(text), Refusal::Unlinked);
                WhileKept::Done
            }
            Command::SendUpload(request) => {
                self.upload_refused(request.caller, request.chat, Refusal::Unlinked);
                WhileKept::Done
            }
            Command::SendVoice {
                chat,
                caller: Some(caller),
                ..
            } => {
                self.upload_refused(caller, chat, Refusal::Unlinked);
                WhileKept::Done
            }
            // Each would change the archive at once and the phone never, or
            // wait for a later link. A screen takes it back from the chat.
            Command::MarkRead { chat, .. }
            | Command::MarkReadTo { chat, .. }
            | Command::MarkUnread(chat)
            | Command::MarkPlayed { chat, .. }
            | Command::SetPinned(chat, _)
            | Command::SetMuted(chat, _)
            | Command::SetLocked(chat, _)
            | Command::SetFavorite(chat, _) => {
                self.emit_chat(&chat);
                WhileKept::Done
            }
            Command::SaveSticker { .. }
            | Command::ForgetSticker { .. }
            | Command::RemoveRecentSticker { .. } => {
                let _ = self.commands.send(Command::RecentStickers);
                WhileKept::Done
            }
            Command::MakeSticker {
                chat,
                quoting,
                caller,
                ..
            } => WhileKept::Unlinked(Command::StickerMade {
                result: Err(ImportError::Other("Not linked to WhatsApp".to_owned())),
                chat,
                quoting,
                caller,
            }),
            command => WhileKept::Unlinked(command),
        }
    }

    // --- answers ------------------------------------------------------------

    pub(super) fn profile_answer(&self, change: ProfileChange, outcome: ProfileOutcome) {
        self.emit(Event::ProfileAnswer { change, outcome });
    }

    /// Whether the phone keeps chats archived, as far as it has said.
    pub(super) fn say_keeps_archived(&self) {
        self.emit(Event::PhoneKeepsArchived(
            self.phone_unarchive_chats.map(|unarchive| !unarchive),
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::super::receipt_tests::{PEER, own_message, worker as plain_worker};
    use super::*;
    use crate::model::ReplyTarget;
    use whatsapp_rust::wacore::store::Device;

    const ME: &str = "15550000001@s.whatsapp.net";
    const OTHER: &str = "15550000002@s.whatsapp.net";

    type Events = std::sync::mpsc::Receiver<Event>;
    type Inbox = mpsc::UnboundedReceiver<Command>;

    fn jid(id: &str) -> Jid {
        id.parse().unwrap()
    }

    fn open_archive(worker: &mut Worker) {
        let path = worker.dirs.archive_db();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        worker.archive = Archive::open_encrypted_for_test(&path, &[7; 32]).unwrap();
    }

    /// A linked account with a chat, as Android has it.
    fn linked() -> (Worker, Events, Inbox) {
        let (mut worker, events, inbox, _wa) = plain_worker();
        worker.keeps_chats = true;
        open_archive(&mut worker);
        worker.archive.set_meta("me_pn", ME).unwrap();
        worker.me_pn = Some(ME.to_owned());
        worker.archive.ensure_chat(PEER, "Ada").unwrap();
        let mut message = own_message("sent", 10);
        message.status = Delivery::Sent;
        worker.archive.insert_message(&message, None).unwrap();
        (worker, events, inbox)
    }

    /// The process ends and comes back: only the disk is the same.
    fn restarted(old: Worker) -> (Worker, Events, Inbox) {
        let dirs = old.dirs.clone();
        drop(old);
        let (mut worker, events, inbox, _wa) = plain_worker();
        worker.keeps_chats = true;
        worker.dirs = dirs;
        open_archive(&mut worker);
        worker.load_state();
        events.try_iter().for_each(drop);
        (worker, events, inbox)
    }

    async fn save_session(worker: &Worker, pn: Option<&str>) {
        let path = worker.dirs.session_db();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let store = device_store::open(&path).await.unwrap();
        let mut device = Device::new();
        device.pn = pn.map(jid);
        store.save(&device).await.unwrap();
    }

    fn told(events: &Events) -> Vec<Event> {
        events.try_iter().collect()
    }

    fn local(events: &[Event]) -> Vec<LocalData> {
        events
            .iter()
            .filter_map(|event| match event {
                Event::LocalData(local) => Some(local.clone()),
                _ => None,
            })
            .collect()
    }

    fn kept() -> LocalData {
        LocalData::Kept(Some(ME.to_owned()))
    }

    fn status_of(worker: &Worker, id: &str) -> Delivery {
        worker.archive.message(PEER, id).unwrap().unwrap().status
    }

    /// What waits to be sent, in each of its places.
    fn queues(worker: &Worker) -> [usize; 5] {
        [
            worker.archive.outbox().unwrap().len(),
            worker.archive.pending_reads().unwrap().len()
                + worker.archive.pending_unreads().unwrap().len(),
            worker.archive.pending_message_removals(ME).unwrap().len(),
            usize::from(worker.archive.pending_favorites().unwrap().is_some()),
            worker.archive.unpushed_favorite_stickers().unwrap().len(),
        ]
    }

    /// Something in each of them, and a message in the outbox.
    fn fill_queues(worker: &Worker) {
        let mut waiting = own_message("waiting", 20);
        waiting.status = Delivery::Pending;
        worker.archive.insert_message(&waiting, None).unwrap();
        worker
            .archive
            .queue_outgoing(PEER, "waiting", None, 20)
            .unwrap();
        // An upload on its way is pending, and in no queue.
        let mut upload = own_message("upload", 21);
        upload.status = Delivery::Pending;
        worker.archive.insert_message(&upload, None).unwrap();
        worker.archive.mark_read(PEER).unwrap();
        worker
            .archive
            .ensure_chat("15550000009@s.whatsapp.net", "Grace")
            .unwrap();
        worker
            .archive
            .mark_unread("15550000009@s.whatsapp.net")
            .unwrap();
        worker
            .archive
            .queue_message_removal(ME, PEER, "gone")
            .unwrap();
        worker.archive.set_favorite(PEER, true).unwrap();
        worker
            .archive
            .set_favorite_sticker("hash", true, 1, None, false)
            .unwrap();
        assert!(queues(worker).iter().all(|waiting| *waiting > 0));
    }

    #[test]
    fn what_is_here_follows_from_the_session_and_the_archive() {
        let of = |id: &str| Session::Of(jid(id));
        let empty = LocalData::Empty;
        let linked = LocalData::Linked;
        for (session, me, chats, expected) in [
            (Session::Unreadable, None, false, linked.clone()),
            (Session::Unreadable, Some(ME), true, linked.clone()),
            (of(ME), Some(ME), true, linked.clone()),
            // Either side may name a device.
            (
                of("15550000001:12@s.whatsapp.net"),
                Some(ME),
                true,
                linked.clone(),
            ),
            (
                of(ME),
                Some("15550000001:3@s.whatsapp.net"),
                true,
                linked.clone(),
            ),
            (of(ME), None, false, linked.clone()),
            (of(ME), None, true, linked.clone()),
            (of(ME), Some("no number"), true, linked),
            (Session::None, Some(ME), true, kept()),
            (Session::None, Some(ME), false, kept()),
            (of(OTHER), Some(ME), true, kept()),
            (Session::None, None, true, LocalData::Kept(None)),
            (Session::None, None, false, empty),
        ] {
            assert_eq!(
                local_data(&session, me, chats),
                expected,
                "{session:?} {me:?} {chats}"
            );
        }
    }

    #[tokio::test]
    async fn a_session_is_read_without_making_one() {
        let (worker, _events, _inbox) = linked();
        let path = worker.dirs.session_db();
        assert_eq!(session_of(&path).await, Session::None);
        assert!(!path.exists());
        save_session(&worker, None).await;
        assert_eq!(session_of(&path).await, Session::None);
        save_session(&worker, Some(ME)).await;
        assert_eq!(session_of(&path).await, Session::Of(jid(ME)));
    }

    #[tokio::test]
    async fn a_logout_keeps_the_chats_and_sends_nothing_later() {
        let (mut worker, events, _inbox) = linked();
        fill_queues(&worker);
        worker.archive.set_draft(PEER, "half a thought", 1).unwrap();
        worker.archive.pin(PEER, "sent", 30, 0).unwrap();
        save_session(&worker, Some(ME)).await;
        let media = worker.dirs.media_cache_dir();
        std::fs::create_dir_all(&media).unwrap();
        std::fs::write(media.join("photo"), b"x").unwrap();
        told(&events);

        worker.on_logged_out().await;

        let events = told(&events);
        assert_eq!(local(&events), [kept()]);
        let place = |wanted: fn(&Event) -> bool| events.iter().position(wanted).unwrap();
        assert!(
            place(|event| matches!(event, Event::LocalData(_)))
                < place(|event| matches!(event, Event::Link(LinkStatus::LoggedOut)))
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, Event::Outbox(list) if list.is_empty()))
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, Event::Chats(list) if list.is_empty()))
        );
        assert_eq!(queues(&worker), [0; 5]);
        assert_eq!(status_of(&worker, "waiting"), Delivery::Failed);
        assert_eq!(status_of(&worker, "upload"), Delivery::Failed);
        assert_eq!(status_of(&worker, "sent"), Delivery::Sent);
        assert_eq!(worker.me_pn.as_deref(), Some(ME));
        assert_eq!(worker.archive.drafts().unwrap().len(), 1);
        assert!(media.join("photo").exists());
        assert!(!worker.dirs.session_db().exists());
        assert!(worker.client.is_none(), "no pairing begins by itself");
    }

    #[tokio::test]
    async fn a_first_logout_with_nothing_to_keep_says_so() {
        let (mut worker, events, _inbox, _wa) = plain_worker();
        worker.keeps_chats = true;
        open_archive(&mut worker);
        worker.me_pn = None;
        worker.on_logged_out().await;
        assert_eq!(local(&told(&events)), [LocalData::Empty]);
        assert!(worker.client.is_some(), "it pairs, as ever");
        worker.stop_bot().await;
    }

    #[tokio::test]
    async fn the_desktop_clears_and_pairs() {
        let (mut worker, events, _inbox) = linked();
        worker.keeps_chats = false;
        worker.on_logged_out().await;
        assert!(worker.archive.chats().unwrap().is_empty());
        assert_eq!(local(&told(&events)), [LocalData::Empty]);
        assert!(worker.client.is_some());
        worker.stop_bot().await;
    }

    /// The archive's batch may be lost with the process, when the session's
    /// files are gone already.
    #[tokio::test]
    async fn a_logout_cut_short_is_finished_at_the_next_start() {
        for session in [None, Some(None), Some(Some(OTHER))] {
            let (worker, _events, _inbox) = linked();
            fill_queues(&worker);
            if let Some(pn) = session {
                save_session(&worker, pn).await;
            }
            let (mut worker, events, _inbox) = restarted(worker);
            assert!(!worker.begin_local_data().await, "no link may start");
            let events = told(&events);
            assert_eq!(local(&events), [kept()]);
            assert!(matches!(
                events.last(),
                Some(Event::Link(LinkStatus::LoggedOut))
            ));
            assert_eq!(queues(&worker), [0; 5]);
            assert_eq!(status_of(&worker, "waiting"), Delivery::Failed);
            assert_eq!(
                worker.dirs.session_db().exists(),
                matches!(session, Some(None)),
                "another number's keys go"
            );
        }
    }

    #[tokio::test]
    async fn a_linked_start_changes_nothing() {
        let (worker, _events, _inbox) = linked();
        fill_queues(&worker);
        save_session(&worker, Some("15550000001:12@s.whatsapp.net")).await;
        let before = queues(&worker);
        let (mut worker, events, _inbox) = restarted(worker);
        assert!(worker.begin_local_data().await);
        assert_eq!(local(&told(&events)), [LocalData::Linked]);
        assert_eq!(queues(&worker), before);
        assert!(worker.dirs.session_db().exists());
        assert_eq!(status_of(&worker, "waiting"), Delivery::Pending);
    }

    #[tokio::test]
    async fn deleted_messages_stay_deleted() {
        let (mut worker, _events, _inbox) = linked();
        worker
            .archive
            .confirm_message_removal(ME, &[PEER.to_owned()], "removed")
            .unwrap();
        worker.on_logged_out().await;
        assert!(worker.archive.message_removed(PEER, "removed").unwrap());
    }

    #[tokio::test]
    async fn an_unanswered_reaction_goes_back() {
        let (mut worker, _events, _inbox) = linked();
        worker.show_own_reaction(PEER, "sent", "👍");
        worker.reaction_attempts.insert(
            (PEER.to_owned(), "sent".to_owned()),
            ReactionAttempts {
                waiting: HashMap::from([(1, "👍".to_owned())]),
                newest: (1, "👍".to_owned()),
                known: (0, String::new()),
            },
        );
        worker.on_logged_out().await;
        let message = worker.archive.message(PEER, "sent").unwrap().unwrap();
        assert!(own_reaction(&message).is_empty());
    }

    #[tokio::test]
    async fn pages_show_though_the_locks_were_not_known() {
        let (mut worker, _events, _inbox) = linked();
        worker.privacy_ready = false;
        worker.privacy_confirmed = false;
        worker.on_logged_out().await;
        assert!(worker.privacy_reveal_at.is_some());
    }

    fn commands() -> Vec<Command> {
        let chat = || PEER.to_owned();
        let message = || "sent".to_owned();
        vec![
            Command::MarkRead {
                chat: chat(),
                receipts: true,
            },
            Command::MarkReadTo {
                chat: chat(),
                message: message(),
                receipts: true,
            },
            Command::MarkUnread(chat()),
            Command::MarkPlayed {
                chat: chat(),
                message: message(),
                sender: chat(),
                receipts: true,
            },
            Command::SetPinned(chat(), true),
            Command::SetMuted(chat(), Some(0)),
            Command::SetLocked(chat(), true),
            Command::SetFavorite(chat(), true),
            Command::SetArchived(chat(), true),
            Command::React {
                chat: chat(),
                message: message(),
                emoji: "👍".to_owned(),
            },
            Command::Revoke {
                chat: chat(),
                id: message(),
            },
            Command::DeleteLocal {
                chat: chat(),
                id: message(),
            },
            Command::SetStar {
                chat: chat(),
                message: message(),
                starred: true,
            },
            Command::EditText {
                chat: chat(),
                id: message(),
                text: "changed".to_owned(),
                mentions: Vec::new(),
            },
            Command::DeleteChat(chat()),
            Command::ClearChat(chat()),
            Command::ForgetSticker {
                path: "/none".into(),
            },
            Command::RemoveRecentSticker {
                path: "/none".into(),
            },
            Command::SaveSticker {
                path: "/none".into(),
            },
            Command::SetProfile {
                name: Some("New".to_owned()),
                about: None,
            },
            Command::RemoveProfilePicture,
        ]
    }

    /// Without a client, and with one that pairs: a page is then still open
    /// over the link screen.
    #[tokio::test]
    async fn nothing_changes_or_waits_while_the_chats_are_kept() {
        for pairs in [false, true] {
            let (mut worker, events, _inbox) = linked();
            worker.on_logged_out().await;
            if pairs {
                worker.handle_command(Command::StartPairing).await;
                assert!(worker.client.is_some());
            }
            let chat = worker.archive.chat(PEER).unwrap();
            let message = worker.archive.message(PEER, "sent").unwrap();
            told(&events);
            for command in commands() {
                let what = format!("{command:?}");
                worker.handle_command(command).await;
                assert_eq!(worker.archive.chat(PEER).unwrap(), chat, "{what}");
                assert_eq!(
                    worker.archive.message(PEER, "sent").unwrap(),
                    message,
                    "{what}"
                );
                assert_eq!(queues(&worker), [0; 5], "{what}");
                assert_eq!(worker.client.is_some(), pairs, "{what}");
            }
            let offline = told(&events)
                .iter()
                .filter(|event| {
                    matches!(
                        event,
                        Event::ProfileAnswer {
                            outcome: ProfileOutcome::Offline,
                            ..
                        }
                    )
                })
                .count();
            assert_eq!(offline, 2);
            worker.stop_bot().await;
        }
    }

    #[tokio::test]
    async fn what_is_written_is_given_back() {
        let (mut worker, events, _inbox) = linked();
        worker.on_logged_out().await;
        told(&events);
        let quoting = Some(ReplyTarget {
            id: "sent".to_owned(),
            chat: None,
        });
        worker
            .handle_command(Command::SendText {
                chat: PEER.to_owned(),
                text: "Hello".to_owned(),
                quoting: quoting.clone(),
                mentions: Vec::new(),
                preview: None,
            })
            .await;
        worker
            .handle_command(Command::SendVoice {
                chat: PEER.to_owned(),
                samples: vec![0.0; 16],
                quoting: None,
                caller: Some("voice".to_owned()),
            })
            .await;
        let events = told(&events);
        assert!(events.iter().any(|event| matches!(
            event,
            Event::SendRefused { unsent: Unsent::Text(text), reason: Refusal::Unlinked, quoting: back, .. }
                if text == "Hello" && *back == quoting
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            Event::UploadOutcome {
                caller,
                result: UploadResult::Failed(UploadFailure::Refused(Refusal::Unlinked)),
                ..
            } if caller == "voice"
        )));
        assert_eq!(queues(&worker), [0; 5]);
    }

    #[tokio::test]
    async fn pairing_begins_once_and_only_when_asked() {
        let (mut worker, events, _inbox) = linked();
        worker.on_logged_out().await;
        for command in [Command::Reconnect, Command::Relink] {
            worker.handle_command(command).await;
            assert!(worker.client.is_none());
        }
        told(&events);
        worker.handle_command(Command::StartPairing).await;
        let first = worker.client.clone().unwrap();
        worker.handle_command(Command::StartPairing).await;
        assert!(Arc::ptr_eq(&first, worker.client.as_ref().unwrap()));
        assert!(worker.is_kept(), "until a phone confirms it");
        assert!(local(&told(&events)).is_empty());
        worker.stop_bot().await;
    }

    #[tokio::test]
    async fn pairing_is_nothing_to_a_linked_account() {
        let (mut worker, _events, _inbox) = linked();
        save_session(&worker, Some(ME)).await;
        worker.handle_command(Command::StartPairing).await;
        assert!(worker.client.is_none());
        assert!(worker.dirs.session_db().exists());
    }

    #[tokio::test]
    async fn the_same_number_goes_on_with_its_chats() {
        let (mut worker, events, _inbox) = linked();
        worker.on_logged_out().await;
        told(&events);
        assert!(worker.pairing_confirmed(&jid("15550000001:7@s.whatsapp.net")));
        assert_eq!(local(&told(&events)), [LocalData::Linked]);
        assert!(!worker.is_kept());
        assert!(!worker.privacy_ready, "until the phone says what is locked");
        assert!(worker.privacy_reveal_at.is_some());
        assert_eq!(worker.archive.chats().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn another_number_leaves_nothing_here() {
        for connects in [true, false] {
            let (mut worker, events, _inbox) = linked();
            worker.on_logged_out().await;
            told(&events);
            let session = worker.account_session;
            assert!(!worker.pairing_confirmed(&jid(OTHER)));
            save_session(&worker, Some(OTHER)).await;
            // Whatever its phone sends meanwhile.
            let late = wa_events::Event::LoggedOut(Box::new(
                wa_events::LoggedOut::builder()
                    .on_connect(false)
                    .reason(wa_events::ConnectFailureReason::LoggedOut)
                    .build(),
            ));
            assert!(worker.other_number_event(&late).await);
            assert!(worker.other_number.is_some());
            if connects {
                worker.end_other_number().await;
            } else {
                worker.expire_other_number().await;
                assert!(worker.other_number.is_some(), "it has its time");
                worker.other_number = Some(Instant::now() - OTHER_NUMBER_WAIT);
                worker.expire_other_number().await;
            }
            let events = told(&events);
            assert!(
                events
                    .iter()
                    .any(|event| matches!(event, Event::OtherNumber))
            );
            assert_eq!(local(&events), [kept()]);
            assert!(matches!(
                events.last(),
                Some(Event::Link(LinkStatus::LoggedOut))
            ));
            assert_ne!(worker.account_session, session, "nothing late is heard");
            assert!(worker.other_number.is_none());
            assert!(!worker.dirs.session_db().exists());
            assert_eq!(worker.archive.meta("me_pn").unwrap().as_deref(), Some(ME));
            assert_eq!(worker.archive.chats().unwrap().len(), 1);
        }
    }

    #[tokio::test]
    async fn chats_of_nobody_known_take_no_number() {
        let (mut worker, _events, _inbox) = linked();
        worker.say_local_data(LocalData::Kept(None));
        assert!(!worker.pairing_confirmed(&jid(ME)));
    }

    #[tokio::test]
    async fn an_unlink_without_a_link_is_not_confirmed() {
        let (mut worker, events, _inbox) = linked();
        worker.handle_command(Command::Unlink).await;
        let events = told(&events);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, Event::UnlinkAnswer { confirmed: false }))
        );
        assert_eq!(local(&events), [kept()]);
    }

    #[test]
    fn the_phones_archive_setting_is_told() {
        let (mut worker, events, _inbox) = linked();
        for (unarchive, told_as) in [
            (None, None),
            (Some(true), Some(false)),
            (Some(false), Some(true)),
        ] {
            worker.phone_unarchive_chats = unarchive;
            worker.say_keeps_archived();
            assert!(
                told(&events)
                    .iter()
                    .any(|event| matches!(event, Event::PhoneKeepsArchived(on) if *on == told_as))
            );
        }
    }
}
