//! WhatsApp's Advanced chat privacy, "limit sharing" in its protocol: whether a
//! chat has it on. Its apps then keep the chat from being exported, and so
//! does the Android app. Four things tell a linked device of it: history, a
//! message about the setting, the context of every message, and a group's
//! details.

use super::*;

/// Where a word on the setting came from: history never overrides the rest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Source {
    Live,
    History,
}

/// One word on the setting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Signal {
    limited: bool,
    /// When it was set, in whatever unit the phone counts: only compared.
    set_at: Option<i64>,
}

fn signal(setting: &wa::LimitSharing) -> Option<Signal> {
    // Without a value it says nothing.
    Some(Signal {
        limited: setting.sharing_limited?,
        set_at: setting.limit_sharing_setting_timestamp,
    })
}

/// What a message says of the setting: as the message that changes it, or by
/// the way.
fn of_message(message: &wa::Message) -> Option<Signal> {
    use wa::message::protocol_message::Type;
    let base = message.get_base_message();
    let wrapped = message
        .limit_sharing_message
        .as_option()
        .and_then(|wrapper| wrapper.message.as_option());
    [Some(base), wrapped]
        .into_iter()
        .flatten()
        .filter_map(|message| message.protocol_message.as_option())
        .filter(|protocol| protocol.r#type == Some(Type::LIMIT_SHARING))
        .find_map(|protocol| signal(protocol.limit_sharing.as_option()?))
        .or_else(|| {
            // A wrapped message may have its context on either side.
            [message, base]
                .into_iter()
                .filter_map(|message| message.message_context_info.as_option())
                .find_map(|context| {
                    context
                        .limit_sharing_v2
                        .as_option()
                        .and_then(signal)
                        .or_else(|| signal(context.limit_sharing.as_option()?))
                })
        })
}

/// The newest word by its setting time, of equals the first; else, of those
/// without one, the last.
fn newest(signals: impl Iterator<Item = Signal>) -> Option<Signal> {
    signals.reduce(|best, next| {
        let later = next.set_at > best.set_at || (next.set_at.is_none() && best.set_at.is_none());
        if later { next } else { best }
    })
}

/// What a chat's history says of it: the word with the newest setting time,
/// else the chat's own record, else the newest message.
pub(super) fn of_history(conversation: &wa::Conversation) -> Option<bool> {
    let own = conversation.limit_sharing.map(|limited| Signal {
        limited,
        set_at: conversation.limit_sharing_setting_timestamp,
    });
    let mut messages = conversation
        .messages
        .iter()
        .filter_map(|entry| {
            let info = entry.message.as_option()?;
            let signal = of_message(info.message.as_option()?)?;
            Some((info.message_timestamp.unwrap_or(0), signal))
        })
        .collect::<Vec<_>>();
    messages.sort_by_key(|(at, _)| *at);
    let said = newest(messages.into_iter().map(|(_, signal)| signal));
    match (own, said) {
        (Some(own), Some(said)) if said.set_at > own.set_at => Some(said.limited),
        (Some(own), _) => Some(own.limited),
        // An older message says what was then: without the chat's own record
        // that it was off is no news.
        (None, said) => said.map(|said| said.limited).filter(|limited| *limited),
    }
}

/// How many of a chat's newest messages are read for a word on the setting.
const SAVED: usize = 20;

impl Worker {
    /// Files a word on a chat's setting. It never makes a chat: one that was
    /// deleted stays away, and there is nothing of it to export.
    pub(super) fn apply_limited(&mut self, chat: &str, limited: bool, source: Source) {
        let changed = match source {
            Source::Live => {
                let now = jiff::Timestamp::now().as_millisecond();
                self.archive.set_limited_live(chat, limited, now)
            }
            Source::History => self.archive.set_limited_snapshot(chat, limited),
        };
        if changed.unwrap_or(false) {
            self.emit_chat(chat);
        }
    }

    /// Once: what the messages saved before the setting was known here say of
    /// it. An account that is linked gets no history again.
    pub(super) fn backfill_limited(&mut self) {
        const KEY: &str = "limited_read";
        if self.archive.meta(KEY).ok().flatten().is_some() {
            return;
        }
        let Ok(chats) = self.archive.chats() else {
            return;
        };
        let mut found = 0;
        for chat in chats.iter().filter(|chat| !chat.is_channel()) {
            let Ok(raws) = self.archive.newest_raws(&chat.id, SAVED) else {
                continue;
            };
            let said = raws
                .iter()
                .filter_map(|raw| wa::Message::decode_from_slice(raw).ok())
                .find_map(|message| of_message(&message));
            if said.is_some_and(|said| said.limited)
                && self
                    .archive
                    .set_limited_snapshot(&chat.id, true)
                    .unwrap_or(false)
            {
                found += 1;
            }
        }
        log::info!("limit sharing: {found} chats had it on");
        let _ = self.archive.set_meta(KEY, "1");
    }

    /// What a message that has just been filed says of its chat.
    pub(super) fn limit_by_message(&mut self, message: &wa::Message, info: &MessageInfo) {
        // A broadcast list's settings are not those of the chat its messages
        // are filed in.
        if info.source.chat.is_status_broadcast() || info.source.chat.is_broadcast_list() {
            return;
        }
        if let Some(signal) = of_message(message)
            && let Some(chat) = self.message_chat(info)
        {
            self.apply_limited(&chat, signal.limited, Source::Live);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::receipt_tests::{PEER, worker};
    use super::*;

    fn setting(limited: Option<bool>, set_at: Option<i64>) -> wa::LimitSharing {
        let mut setting = wa::LimitSharing::default();
        setting.sharing_limited = limited;
        setting.limit_sharing_setting_timestamp = set_at;
        setting
    }

    /// The message that changes the setting.
    fn change(limited: Option<bool>, set_at: Option<i64>) -> wa::Message {
        let mut protocol = wa::message::ProtocolMessage::default();
        protocol.r#type = Some(wa::message::protocol_message::Type::LIMIT_SHARING);
        protocol.limit_sharing = MessageField::some(setting(limited, set_at));
        let mut message = wa::Message::default();
        message.protocol_message = MessageField::some(protocol);
        message
    }

    /// The same in the wrapper of its own.
    fn wrapped_change(limited: bool) -> wa::Message {
        let mut wrapper = wa::message::FutureProofMessage::default();
        wrapper.message = MessageField::some(change(Some(limited), None));
        let mut message = wa::Message::default();
        message.limit_sharing_message = MessageField::some(wrapper);
        message
    }

    /// A text with the setting in its context.
    fn text(older: Option<bool>, newer: Option<bool>, set_at: Option<i64>) -> wa::Message {
        let mut context = wa::MessageContextInfo::default();
        if older.is_some() {
            context.limit_sharing = MessageField::some(setting(older, set_at));
        }
        if newer.is_some() {
            context.limit_sharing_v2 = MessageField::some(setting(newer, set_at));
        }
        let mut message = wa::Message::default();
        message.conversation = Some("hello".into());
        message.message_context_info = MessageField::some(context);
        message
    }

    /// A disappearing text, with its context on the outer message or within.
    fn disappearing(outer: bool) -> wa::Message {
        let mut inner = text(None, Some(true), None);
        let context = inner.message_context_info.clone();
        if outer {
            inner.message_context_info = Default::default();
        }
        let mut wrapper = wa::message::FutureProofMessage::default();
        wrapper.message = MessageField::some(inner);
        let mut message = wa::Message::default();
        message.ephemeral_message = MessageField::some(wrapper);
        if outer {
            message.message_context_info = context;
        }
        message
    }

    fn info(chat: &str) -> MessageInfo {
        MessageInfo {
            source: MessageSource {
                chat: chat.parse().unwrap(),
                sender: PEER.parse().unwrap(),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn limited(worker: &Worker) -> Option<bool> {
        worker.archive.chat(PEER).unwrap().map(|chat| chat.limited)
    }

    #[test]
    fn each_live_source_sets_the_limited_mark() {
        for message in [
            change(Some(true), None),
            wrapped_change(true),
            text(Some(true), None, None),
            text(Some(false), Some(true), None),
            disappearing(true),
            disappearing(false),
        ] {
            let (mut worker, events, _, _) = worker();
            worker.archive.ensure_chat(PEER, "Synthetic").unwrap();
            worker.limit_by_message(&message, &info(PEER));
            assert_eq!(limited(&worker), Some(true));
            let told = |events: &std::sync::mpsc::Receiver<Event>| {
                events
                    .try_iter()
                    .filter(|event| matches!(event, Event::ChatUpdated(chat) if chat.limited))
                    .count()
            };
            assert_eq!(told(&events), 1);
            worker.limit_by_message(&message, &info(PEER));
            assert_eq!(told(&events), 0, "nothing new");
            worker.limit_by_message(&change(Some(false), None), &info(PEER));
            assert_eq!(limited(&worker), Some(false));
        }
    }

    #[test]
    fn a_signal_without_a_value_is_ignored() {
        let (mut worker, _events, _, _) = worker();
        worker.archive.ensure_chat(PEER, "Synthetic").unwrap();
        worker.limit_by_message(&change(Some(true), None), &info(PEER));
        for message in [change(None, Some(5)), text(None, None, None)] {
            worker.limit_by_message(&message, &info(PEER));
        }
        assert_eq!(limited(&worker), Some(true));
    }

    #[test]
    fn a_signal_never_brings_back_a_deleted_chat() {
        let (mut worker, _events, _, _) = worker();
        worker.limit_by_message(&change(Some(true), None), &info(PEER));
        assert_eq!(limited(&worker), None);
    }

    /// Nor does a list's message mark the chat it is filed in.
    #[test]
    fn a_list_messages_context_marks_nobody() {
        let (mut worker, _events, _, _) = worker();
        worker.archive.ensure_chat(PEER, "Synthetic").unwrap();
        worker.limit_by_message(&text(None, Some(true), None), &info("123@broadcast"));
        assert_eq!(limited(&worker), Some(false));
    }

    /// A group's details say it either way; a notice only that it is on.
    #[tokio::test]
    async fn a_groups_details_and_notices_set_the_limited_mark() {
        use whatsapp_rust::wacore::stanza::groups::GroupNotificationAction;
        let group = "123-456@g.us";
        let (mut worker, _events, _inbox, _wa) = worker();
        worker.archive.ensure_chat(group, "Weekend plans").unwrap();
        let limited = |worker: &Worker| worker.archive.chat(group).unwrap().unwrap().limited;
        for on in [true, false] {
            worker
                .handle_command(Command::GroupInfo {
                    chat: group.into(),
                    name: Some("Weekend plans".into()),
                    description: String::new(),
                    description_generation: 0,
                    request_generation: 0,
                    participants: vec![PEER.into()],
                    read_only: false,
                    ephemeral_expiration: None,
                    ephemeral_setting_timestamp: None,
                    leave_generation: 0,
                    info_locked: false,
                    limited: on,
                    admin: false,
                    subject_generation: 0,
                    settings: Default::default(),
                    settings_generation: 0,
                })
                .await;
            assert_eq!(limited(&worker), on);
        }
        let update = wa_events::GroupUpdate::builder()
            .group_jid(group.parse().unwrap())
            .timestamp(whatsapp_rust::wacore::time::from_secs(100).unwrap())
            .is_lid_addressing_mode(false)
            .action(Box::new(
                GroupNotificationAction::limit_sharing_enabled().build(),
            ))
            .build();
        worker
            .handle_wa_event(Arc::new(wa_events::Event::GroupUpdate(update)))
            .await;
        assert!(limited(&worker));
    }

    fn conversation(
        own: Option<(bool, Option<i64>)>,
        messages: Vec<wa::Message>,
    ) -> wa::Conversation {
        let mut conversation = wa::Conversation::default();
        conversation.id = PEER.into();
        if let Some((limited, set_at)) = own {
            conversation.limit_sharing = Some(limited);
            conversation.limit_sharing_setting_timestamp = set_at;
        }
        conversation.messages = messages
            .into_iter()
            .enumerate()
            .map(|(at, message)| {
                let mut info = wa::WebMessageInfo::default();
                info.message_timestamp = Some(at as u64);
                info.message = MessageField::some(message);
                let mut entry = wa::HistorySyncMsg::default();
                entry.message = MessageField::some(info);
                entry
            })
            .collect();
        conversation
    }

    /// Older messages come when the owner scrolls up, and say what was then.
    #[test]
    fn older_messages_never_change_the_mark() {
        for (metadata, known, expected) in [
            (true, true, true),
            (false, true, false),
            (false, false, true),
        ] {
            let (mut worker, _events, _, _) = worker();
            if known {
                worker.archive.ensure_chat(PEER, "Synthetic").unwrap();
            }
            let mut history = super::super::chat_removal_tests::history(PEER, &[100]);
            history.chats[0].limited = Some(true);
            worker.file_history(history, metadata);
            assert_eq!(limited(&worker), Some(expected), "{metadata} {known}");
        }
    }

    #[test]
    fn saved_messages_are_read_once() {
        let (mut worker, _events, _, _) = worker();
        worker.archive.ensure_chat(PEER, "Synthetic").unwrap();
        let save = |id: &str, at: i64, message: &wa::Message| {
            worker
                .archive
                .insert_message(
                    &crate::archive::tests::message(PEER, id, at, false),
                    Some(&message.encode_to_vec()),
                )
                .unwrap();
        };
        save("old", 1, &text(None, Some(false), None));
        save("new", 2, &text(None, Some(true), None));
        // Without a context it says nothing.
        save("newest", 3, &wa::Message::default());
        worker.backfill_limited();
        assert_eq!(limited(&worker), Some(true));
        worker.archive.set_limited_snapshot(PEER, false).unwrap();
        worker.backfill_limited();
        assert_eq!(limited(&worker), Some(false), "not a second time");
    }

    #[test]
    fn history_sources_resolve_by_setting_time() {
        let on = |set_at| text(None, Some(true), set_at);
        let off = |set_at| text(None, Some(false), set_at);
        for (own, messages, expected) in [
            (None, vec![wa::Message::default()], None),
            (Some((true, None)), vec![], Some(true)),
            // The newest setting, whatever carries it.
            (
                Some((true, Some(5))),
                vec![off(Some(9)), on(Some(7))],
                Some(false),
            ),
            (Some((true, Some(9))), vec![off(Some(5))], Some(true)),
            (
                Some((false, None)),
                vec![change(Some(true), Some(1))],
                Some(true),
            ),
            // Of two set at once, the chat's own record.
            (Some((true, Some(5))), vec![off(Some(5))], Some(true)),
            // Without times: the record, else the newest message.
            (Some((true, None)), vec![off(None)], Some(true)),
            (None, vec![off(None), on(None)], Some(true)),
            // Without a record, off is no news.
            (None, vec![on(None), off(None)], None),
            (None, vec![off(None), wrapped_change(true)], Some(true)),
        ] {
            let conversation = conversation(own, messages);
            assert_eq!(of_history(&conversation), expected, "{own:?}");
        }
    }
}
