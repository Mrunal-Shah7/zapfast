//! The offline queue: text written while ZapFast could not send waits in the
//! archive's outbox and goes out, oldest first and one at a time, once the
//! link is up, the private chats are known and the blocklist has been read.
//!
//! The drain never awaits inside the worker: a group send asks the worker for
//! its recipients, so each queued message is spawned like any other send and
//! the next one starts from that send's `Command::Sent`.

use super::*;

/// A message that had no answer this long after it was written gets none: the link was up.
const ANSWER_WAIT: i64 = 5 * 60;

/// A message of ours on its way: until WhatsApp's server answers for it, a link that drops may
/// have taken it along, though it was written without an error.
pub(super) struct Unconfirmed {
    chat: ChatId,
    /// Its place among them: a second holds more than one.
    order: u64,
    /// `link_drops` when it was handed to the link.
    link: u64,
    /// When it had been written.
    written: Option<i64>,
}

impl Worker {
    pub(super) fn watch_for_answer(&mut self, chat: &str, id: &str) {
        self.watched += 1;
        let watched = Unconfirmed {
            chat: chat.to_owned(),
            order: self.watched,
            link: self.link_drops,
            written: None,
        };
        self.unconfirmed.insert(id.to_owned(), watched);
    }

    /// The link took the message, or refused it. A link that dropped meanwhile may have taken it
    /// for nothing.
    pub(super) fn written(&mut self, id: &str, taken: bool) {
        if !taken {
            self.unconfirmed.remove(id);
            return;
        }
        let Some(watched) = self.unconfirmed.get_mut(id) else {
            return;
        };
        watched.written = Some(crate::util::now());
        if watched.link != self.link_drops {
            self.send_again(vec![id.to_owned()]);
        }
    }

    /// The link is gone: what was written to it without an answer waits for the next one. It
    /// keeps its id, so one that did arrive is not shown twice.
    pub(super) fn link_dropped(&mut self) {
        self.link_drops += 1;
        if matches!(self.status, LinkStatus::LoggedOut) {
            return;
        }
        let mut lost: Vec<(u64, String)> = self
            .unconfirmed
            .iter()
            .filter(|(_, watched)| watched.written.is_some())
            .map(|(id, watched)| (watched.order, id.clone()))
            .collect();
        lost.sort();
        self.send_again(lost.into_iter().map(|(_, id)| id).collect());
    }

    /// Puts `ids`, oldest first, back before everything that waits.
    fn send_again(&mut self, ids: Vec<String>) {
        let now = crate::util::now();
        let mut moved = 0;
        for id in ids.into_iter().rev() {
            let Some(watched) = self.unconfirmed.remove(&id) else {
                continue;
            };
            if watched.written.is_none_or(|at| now - at > ANSWER_WAIT) {
                continue;
            }
            let chat = self.canonical_str(&watched.chat);
            // A receipt, a deletion or an unknown raw form: there is nothing to send again.
            let sent = self.archive.message(&chat, &id).ok().flatten();
            if sent.is_none_or(|message| message.status != Delivery::Sent) {
                continue;
            }
            let Some(mut message) = self
                .archive
                .raw(&chat, &id)
                .ok()
                .flatten()
                .and_then(|raw| wa::Message::decode_from_slice(&raw).ok())
            else {
                continue;
            };
            let expiration = self.apply_ephemeral(&chat, &mut message);
            if let Err(error) = self.archive.requeue_outgoing(&chat, &id, expiration, now) {
                log::warn!("could not queue a message again: {error}");
                continue;
            }
            self.emit_message(&chat, &id);
            self.emit_chat(&chat);
            moved += 1;
        }
        if moved > 0 {
            log::info!("outbox: {moved} without an answer when the link dropped, to be sent again");
            self.emit_outbox();
        }
    }

    /// Whether a text written now has to wait in the outbox: there is no
    /// connection, the private chats are not known yet, or older messages
    /// still wait (a new one never overtakes them).
    pub(super) fn must_queue(&self) -> bool {
        !self.outbox_link_up()
            || !self.privacy_ready
            || self.outbox_sending.is_some()
            || !self.archive.outbox_is_empty().unwrap_or(true)
    }

    /// Whether the link can carry a queued message now.
    pub(super) fn outbox_link_up(&self) -> bool {
        #[cfg(test)]
        if let Some(up) = self.link_up_for_tests {
            return up;
        }
        self.connected_client().is_some()
    }

    /// Tells the interface which messages still wait, oldest first.
    pub(super) fn emit_outbox(&mut self) {
        let waiting = self
            .archive
            .outbox()
            .unwrap_or_default()
            .into_iter()
            .map(|row| (row.chat, row.id))
            .collect();
        self.emit(Event::Outbox(waiting));
    }

    /// Stores a composed text as pending and puts it at the back of the queue.
    pub(super) fn queue_text(&mut self, chat: &ChatId, id: &str, expiration: Option<u32>) {
        if let Err(error) = self
            .archive
            .queue_outgoing(chat, id, expiration, crate::util::now())
        {
            log::warn!("could not queue a message: {error}");
            let _ = self
                .archive
                .set_status(chat, id, Delivery::Failed, crate::util::now());
            self.awaiting_ack.remove(id);
            self.emit_message(chat, id);
            self.emit_chat(chat);
            return;
        }
        self.emit_outbox();
        self.drain_outbox();
    }

    /// Sends the oldest waiting message when nothing else from the queue is
    /// in flight and the link, the private chats and the blocklist are ready.
    /// Messages whose chat can no longer be written to end failed.
    pub(super) fn drain_outbox(&mut self) {
        loop {
            if self.outbox_sending.is_some()
                || !self.outbox_link_up()
                || !self.privacy_ready
                || self.blocklist.ids.is_none()
                || self.blocklist.loading
            {
                return;
            }
            let Ok(Some(row)) = self.archive.first_outgoing() else {
                return;
            };
            let (chat, id) = (row.chat.clone(), row.id.clone());
            let message = match self.archive.raw(&chat, &id) {
                Ok(Some(raw)) => wa::Message::decode_from_slice(&raw).ok(),
                _ => None,
            };
            let jid = Self::jid_of(&chat);
            let (Some(message), Some(jid)) = (message, jid) else {
                // Its row went away (the chat was cleared) or cannot be read.
                let _ = self.archive.dequeue(&chat, &id);
                self.emit_outbox();
                continue;
            };
            if !self.destination_writable(&chat) {
                let _ = self.archive.dequeue(&chat, &id);
                let _ = self
                    .archive
                    .set_status(&chat, &id, Delivery::Failed, crate::util::now());
                self.awaiting_ack.remove(&id);
                self.emit_message(&chat, &id);
                self.emit_chat(&chat);
                self.emit_outbox();
                continue;
            }
            let _ = self.archive.dequeue(&chat, &id);
            self.emit_outbox();
            // Lost after a restart: the server's time still replaces the
            // local stamp once WhatsApp accepts the message.
            self.awaiting_ack
                .insert(id.clone(), AwaitingAck::Message(chat.clone()));
            self.watch_for_answer(&chat, &id);
            self.outbox_sending = Some((chat.clone(), id.clone()));
            self.dispatch_queued(chat, jid, id, message, row.expiration);
            return;
        }
    }

    /// Lets the next waiting message go once `id`, the one in flight, is
    /// settled, sent or failed.
    pub(super) fn advance_outbox(&mut self, id: &str) {
        if self
            .outbox_sending
            .as_ref()
            .is_some_and(|(_, sending)| sending == id)
        {
            self.outbox_sending = None;
            self.drain_outbox();
        }
    }

    fn dispatch_queued(
        &mut self,
        chat: ChatId,
        jid: Jid,
        id: String,
        message: wa::Message,
        expiration: Option<u32>,
    ) {
        #[cfg(test)]
        if self.link_up_for_tests.is_some() {
            self.dispatched_queued.push((chat, id));
            return;
        }
        let Some(client) = self.connected_client() else {
            // Checked just before; a link lost in between sends nothing, and
            // the message ends failed so it can be tried again.
            self.outbox_sending = None;
            let _ = self
                .archive
                .set_status(&chat, &id, Delivery::Failed, crate::util::now());
            self.awaiting_ack.remove(&id);
            self.emit_message(&chat, &id);
            self.emit_chat(&chat);
            return;
        };
        tokio::spawn(send_outgoing(
            client,
            self.commands.clone(),
            chat,
            jid,
            id,
            message,
            expiration,
            None,
        ));
    }
}

/// An id for a message written without any client: the length and prefix of
/// the ids `whatsapp-rust` makes, from 16 random bytes.
pub(super) fn queued_message_id() -> String {
    let bytes: [u8; 16] = rand::random();
    let mut id = String::from("3EB0");
    for byte in bytes {
        id.push_str(&format!("{byte:02X}"));
    }
    id
}

#[cfg(test)]
mod tests {
    use super::*;

    const PEER: &str = "1@s.whatsapp.net";
    const OTHER: &str = "2@s.whatsapp.net";

    fn text(chat: &str, text: &str) -> Command {
        Command::SendText {
            chat: chat.into(),
            text: text.into(),
            quoting: None,
            mentions: Vec::new(),
            preview: None,
        }
    }

    fn ready(worker: &mut Worker) {
        worker.blocklist.ids = Some(Default::default());
        worker.blocklist.loading = false;
    }

    fn queued(worker: &Worker) -> Vec<(String, String)> {
        worker
            .archive
            .outbox()
            .unwrap()
            .into_iter()
            .map(|row| (row.chat, row.id))
            .collect()
    }

    fn text_of(worker: &Worker, chat: &str, id: &str) -> String {
        match worker.archive.message(chat, id).unwrap().unwrap().content {
            Content::Text { text, .. } => text,
            other => panic!("not text: {other:?}"),
        }
    }

    #[test]
    fn queued_ids_look_like_whatsapp_ids() {
        let id = queued_message_id();
        assert_eq!(id.len(), 36);
        assert!(id.starts_with("3EB0"));
        assert!(
            id.chars()
                .all(|c| c.is_ascii_digit() || c.is_ascii_uppercase())
        );
        assert_ne!(id, queued_message_id());
    }

    #[tokio::test]
    async fn an_offline_text_is_stored_pending_and_waits() {
        let (mut worker, events, _commands, _wa) = receipt_tests::worker();
        worker.archive.ensure_chat(PEER, "Fixture").unwrap();
        worker.handle_command(text(PEER, "First fixture")).await;

        let waiting = queued(&worker);
        assert_eq!(waiting.len(), 1);
        let (chat, id) = &waiting[0];
        assert_eq!(chat, PEER);
        let row = worker.archive.message(PEER, id).unwrap().unwrap();
        assert_eq!(row.status, Delivery::Pending);
        assert!(worker.archive.raw(PEER, id).unwrap().is_some());
        let events: Vec<_> = events.try_iter().collect();
        assert!(
            events
                .iter()
                .any(|event| matches!(event, Event::Outbox(w) if w.len() == 1))
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, Event::SendRefused { .. })),
            "{events:?}"
        );
    }

    #[tokio::test]
    async fn texts_written_before_the_private_chats_are_known_wait() {
        let (mut worker, events, _commands, _wa) = receipt_tests::worker();
        worker.archive.ensure_chat(PEER, "Fixture").unwrap();
        worker.privacy_ready = false;
        worker.link_up_for_tests = Some(true);
        ready(&mut worker);
        worker.handle_command(text(PEER, "Early fixture")).await;
        assert_eq!(queued(&worker).len(), 1);
        assert!(worker.dispatched_queued.is_empty());
        assert!(
            !events
                .try_iter()
                .any(|event| matches!(event, Event::SendRefused { .. } | Event::Error(_)))
        );
    }

    #[tokio::test]
    async fn the_queue_drains_in_order_one_at_a_time() {
        let (mut worker, _events, _commands, _wa) = receipt_tests::worker();
        worker.archive.ensure_chat(PEER, "Fixture").unwrap();
        worker.archive.ensure_chat(OTHER, "Other").unwrap();
        for (chat, body) in [(PEER, "one"), (OTHER, "two")] {
            worker.handle_command(text(chat, body)).await;
        }
        // The link returns; a text written now goes behind the waiting ones.
        worker.link_up_for_tests = Some(true);
        ready(&mut worker);
        worker.handle_command(text(PEER, "three")).await;

        // One is in flight, the rest wait.
        assert_eq!(worker.dispatched_queued.len(), 1);
        assert_eq!(queued(&worker).len(), 2);
        let mut order = Vec::new();
        while let Some((chat, id)) = worker.dispatched_queued.pop() {
            order.push(text_of(&worker, &chat, &id));
            assert!(worker.dispatched_queued.is_empty());
            worker
                .handle_command(Command::Sent {
                    chat,
                    id,
                    error: None,
                })
                .await;
        }
        assert_eq!(order, ["one", "two", "three"]);
        assert!(queued(&worker).is_empty());
    }

    #[tokio::test]
    async fn the_drain_waits_for_the_blocklist() {
        let (mut worker, _events, _commands, _wa) = receipt_tests::worker();
        worker.archive.ensure_chat(PEER, "Fixture").unwrap();
        worker.handle_command(text(PEER, "one")).await;
        worker.link_up_for_tests = Some(true);
        worker.blocklist.loading = true;
        worker.drain_outbox();
        assert!(worker.dispatched_queued.is_empty());
        ready(&mut worker);
        worker.drain_outbox();
        assert_eq!(worker.dispatched_queued.len(), 1);
    }

    #[tokio::test]
    async fn a_chat_blocked_or_closed_meanwhile_fails_its_waiting_message() {
        let (mut worker, _events, _commands, _wa) = receipt_tests::worker();
        worker.archive.ensure_chat(PEER, "Fixture").unwrap();
        worker.archive.ensure_chat(OTHER, "Other").unwrap();
        worker
            .handle_command(text(PEER, "to a blocked contact"))
            .await;
        worker.handle_command(text(OTHER, "still fine")).await;
        let blocked_id = queued(&worker)[0].1.clone();
        worker.link_up_for_tests = Some(true);
        ready(&mut worker);
        worker.blocklist.ids.as_mut().unwrap().insert(PEER.into());
        worker.drain_outbox();

        let failed = worker.archive.message(PEER, &blocked_id).unwrap().unwrap();
        assert_eq!(failed.status, Delivery::Failed);
        assert_eq!(worker.dispatched_queued.len(), 1);
        assert_eq!(worker.dispatched_queued[0].0, OTHER);
        assert!(queued(&worker).is_empty());
    }

    #[tokio::test]
    async fn a_waiting_message_whose_chat_was_cleared_is_dropped() {
        let (mut worker, _events, _commands, _wa) = receipt_tests::worker();
        worker.archive.ensure_chat(PEER, "Fixture").unwrap();
        worker.handle_command(text(PEER, "gone")).await;
        let (_, id) = queued(&worker)[0].clone();
        // The row is gone but the queue entry stays, as after a failed purge.
        worker.archive.execute_for_tests(&format!(
            "DELETE FROM messages WHERE chat = '{PEER}' AND id = '{id}'"
        ));
        worker.link_up_for_tests = Some(true);
        ready(&mut worker);
        worker.drain_outbox();
        assert!(worker.dispatched_queued.is_empty());
        assert!(queued(&worker).is_empty());
    }

    #[tokio::test]
    async fn a_lost_link_stops_the_drain_until_the_next_connect() {
        let (mut worker, _events, _commands, _wa) = receipt_tests::worker();
        worker.archive.ensure_chat(PEER, "Fixture").unwrap();
        worker.handle_command(text(PEER, "one")).await;
        worker.handle_command(text(PEER, "two")).await;
        worker.link_up_for_tests = Some(true);
        ready(&mut worker);
        worker.drain_outbox();
        let (chat, id) = worker.dispatched_queued.pop().unwrap();
        worker.link_up_for_tests = Some(false);
        worker
            .handle_command(Command::Sent {
                chat,
                id,
                error: Some("link lost".into()),
            })
            .await;
        assert!(worker.dispatched_queued.is_empty());
        assert_eq!(queued(&worker).len(), 1);
        worker.link_up_for_tests = Some(true);
        worker.drain_outbox();
        assert_eq!(worker.dispatched_queued.len(), 1);
    }
    fn ack(id: &str) -> wa_events::ServerAck {
        wa_events::ServerAck::builder()
            .id(id.to_owned())
            .class("message".to_owned())
            .build()
    }

    fn status(worker: &Worker, id: &str) -> Delivery {
        worker.archive.message(PEER, id).unwrap().unwrap().status
    }

    /// A worker with a link, and `bodies` written to it without an error.
    async fn written(bodies: &[&str]) -> (Worker, Vec<String>) {
        let (mut worker, _events, _commands, _wa) = receipt_tests::worker();
        worker.archive.ensure_chat(PEER, "Fixture").unwrap();
        worker.status = LinkStatus::Connected;
        worker.link_up_for_tests = Some(true);
        ready(&mut worker);
        let mut ids = Vec::new();
        for body in bodies {
            worker.handle_command(text(PEER, body)).await;
            let (chat, id) = worker.dispatched_queued.pop().unwrap();
            ids.push(id.clone());
            worker
                .handle_command(Command::Sent {
                    chat,
                    id,
                    error: None,
                })
                .await;
        }
        (worker, ids)
    }

    fn drop_link(worker: &mut Worker) {
        worker.link_up_for_tests = Some(false);
        worker.set_status(LinkStatus::Disconnected {
            reason: "gone".into(),
        });
    }

    #[tokio::test]
    async fn a_message_without_an_answer_is_sent_again_with_its_id() {
        let (mut worker, ids) = written(&["one", "two", "three", "four", "five", "six"]).await;
        worker.server_ack(&ack(&ids[0]));
        drop_link(&mut worker);
        assert_eq!(status(&worker, &ids[0]), Delivery::Sent);
        assert_eq!(status(&worker, &ids[1]), Delivery::Pending);
        // Written offline, it comes after those that were sent before it.
        worker.handle_command(text(PEER, "seven")).await;
        let waiting: Vec<_> = queued(&worker).into_iter().map(|(_, id)| id).collect();
        assert_eq!(waiting[..5], ids[1..]);
        assert_eq!(waiting.len(), 6);

        worker.link_up_for_tests = Some(true);
        worker.status = LinkStatus::Connected;
        ready(&mut worker);
        worker.drain_outbox();
        assert_eq!(worker.dispatched_queued.pop().unwrap().1, ids[1]);
    }

    #[tokio::test]
    async fn a_message_that_was_delivered_or_is_old_is_not_sent_again() {
        let (mut worker, ids) = written(&["read", "old"]).await;
        worker
            .archive
            .set_status(PEER, &ids[0], Delivery::Read, crate::util::now())
            .unwrap();
        worker.unconfirmed.get_mut(&ids[1]).unwrap().written =
            Some(crate::util::now() - ANSWER_WAIT - 1);
        drop_link(&mut worker);
        assert!(queued(&worker).is_empty());
        assert_eq!(status(&worker, &ids[0]), Delivery::Read);
        assert_eq!(status(&worker, &ids[1]), Delivery::Sent);
    }

    /// The link drops while the message is being written, and the write still succeeds.
    #[tokio::test]
    async fn a_message_written_to_a_link_that_dropped_waits() {
        let (mut worker, _) = written(&[]).await;
        worker.handle_command(text(PEER, "one")).await;
        let (chat, id) = worker.dispatched_queued.pop().unwrap();
        drop_link(&mut worker);
        assert!(queued(&worker).is_empty());
        worker
            .handle_command(Command::Sent {
                chat,
                id: id.clone(),
                error: None,
            })
            .await;
        assert_eq!(status(&worker, &id), Delivery::Pending);
        assert_eq!(queued(&worker), [(PEER.to_owned(), id)]);
    }

    #[tokio::test]
    async fn a_sign_out_sends_nothing_again() {
        let (mut worker, _) = written(&["one"]).await;
        worker.set_status(LinkStatus::LoggedOut);
        assert!(queued(&worker).is_empty());
    }
}
