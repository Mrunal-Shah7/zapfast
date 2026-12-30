//! Sending a contact: its bubble shows at once, WhatsApp is asked which of its
//! numbers have an account, and the card goes out naming those.

use super::*;
use crate::vcard::{self, CardNumber};

/// A card with more numbers is refused.
const MOST_NUMBERS: usize = 20;

/// Without an answer by then, the card goes out naming no account.
const CHECK_LIMIT: Duration = Duration::from_secs(10);

/// A contact whose numbers are being checked; its row is stored already.
pub(super) struct PendingContact {
    name: String,
    numbers: Vec<String>,
    message: wa::Message,
    expiration: Option<u32>,
}

impl Worker {
    pub(super) fn send_contact(
        &mut self,
        chat: ChatId,
        name: String,
        numbers: Vec<String>,
        quoting: Option<crate::model::ReplyTarget>,
    ) {
        let name = name.trim().to_owned();
        let unsent = || Unsent::Contact { name: name.clone() };
        let numbered = numbers
            .iter()
            .all(|number| number.contains(|c: char| c.is_ascii_digit()));
        if name.is_empty() || numbers.is_empty() || numbers.len() > MOST_NUMBERS || !numbered {
            self.refuse(chat, quoting, unsent(), Refusal::Invalid);
            return;
        }
        let (context, shown) = match self.quote_target(&chat, quoting.as_ref()) {
            Ok(Some((context, shown))) => (Some(context), Some(shown)),
            Ok(None) => (None, None),
            Err(reason) => {
                self.refuse(chat, quoting, unsent(), reason);
                return;
            }
        };
        let (Some(client), Some(_)) = (self.connected_client(), Self::jid_of(&chat)) else {
            self.refuse(chat, quoting, unsent(), Refusal::Offline);
            return;
        };
        let id = client.generate_message_id().into_string();
        self.hold_contact(&chat, &id, name, numbers, context, shown);

        let phones = checkable(
            self.pending_contacts
                .get(&(chat.clone(), id.clone()))
                .map_or(&[], |pending| &pending.numbers),
        );
        let commands = self.commands.clone();
        tokio::spawn(async move {
            let jids: Vec<Jid> = phones.iter().flatten().map(Jid::pn).collect();
            let answered = if jids.is_empty() {
                Vec::new()
            } else {
                match tokio::time::timeout(CHECK_LIMIT, client.contacts().is_on_whatsapp(&jids))
                    .await
                {
                    Ok(Ok(results)) => results
                        .iter()
                        .filter(|result| result.is_registered)
                        .map(|result| registered_number("", &result.jid, result.pn_jid.as_ref()))
                        .collect(),
                    _ => {
                        log::info!("a contact's numbers were not checked; it names no account");
                        Vec::new()
                    }
                }
            };
            let _ = commands.send(Command::ContactCardChecked {
                chat,
                id,
                accounts: accounts_of(&phones, &answered),
            });
        });
    }

    /// Stores the contact's row, so that it shows, and keeps what its card is
    /// written from once its numbers are checked.
    fn hold_contact(
        &mut self,
        chat: &str,
        id: &str,
        name: String,
        numbers: Vec<String>,
        context: Option<wa::ContextInfo>,
        shown: Option<Quoted>,
    ) {
        let card = card_of(&name, &numbers, &[]);
        let mut message = outgoing_contact(&name, &card, context);
        let expiration = self.apply_ephemeral(chat, &mut message);
        let row = Message {
            id: id.to_owned(),
            chat: chat.to_owned(),
            sender: self.me(),
            sender_name: None,
            from_me: true,
            timestamp: crate::util::now(),
            content: Content::Contact {
                display_name: name.clone(),
                vcard: card,
            },
            status: Delivery::Pending,
            delivered_at: None,
            read_at: None,
            quoted: shown,
            reactions: Vec::new(),
            history_order: None,
            edited: false,
            mentions: Vec::new(),
            forwarded: false,
            thumbnail: None,
        };
        self.store_message(row, Some(message.encode_to_vec()), None);
        self.pending_contacts.insert(
            (chat.to_owned(), id.to_owned()),
            PendingContact {
                name,
                numbers,
                message,
                expiration,
            },
        );
    }

    /// Sends the contact, naming the accounts found. The row and the message
    /// kept for sending again after a lost link get the same card.
    pub(super) fn contact_card_checked(
        &mut self,
        chat: ChatId,
        id: String,
        accounts: Vec<Option<String>>,
    ) {
        // A logout forgets them all, with their rows.
        let Some(pending) = self.pending_contacts.remove(&(chat.clone(), id.clone())) else {
            return;
        };
        // The chat may have moved to its phone number meanwhile.
        let chat = self.canonical_str(&chat);
        let row = self.archive.message(&chat, &id).ok().flatten();
        let Some(mut row) = row.filter(|row| {
            row.status == Delivery::Pending && matches!(row.content, Content::Contact { .. })
        }) else {
            // Deleted while its numbers were checked: it was never sent.
            self.awaiting_ack.remove(&id);
            self.unconfirmed.remove(&id);
            return;
        };
        let PendingContact {
            name,
            numbers,
            mut message,
            expiration,
        } = pending;
        let card = card_of(&name, &numbers, &accounts);
        if let Some(contact) = message.contact_message.as_option_mut() {
            contact.vcard = Some(card.clone());
        }
        row.content = Content::Contact {
            display_name: name,
            vcard: card,
        };
        self.store_message(row, Some(message.encode_to_vec()), None);

        let error = if !self.destination_writable(&chat) {
            "This conversation is read-only in ZapFast"
        } else if let (Some(client), Some(jid)) = (self.connected_client(), Self::jid_of(&chat)) {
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
            return;
        } else {
            "Not connected to WhatsApp"
        };
        let _ = self.commands.send(Command::Sent {
            chat,
            id,
            error: Some(error.to_owned()),
        });
    }

    /// Gives a location or a contact back when its chat cannot be written to.
    pub(super) fn refuse_unwritable(&self, command: Command) {
        // Until the private chats are known no chat can be judged.
        let reason = if self.privacy_ready {
            Refusal::ReadOnly
        } else {
            Refusal::Offline
        };
        match command {
            Command::SendLocation {
                chat,
                latitude,
                longitude,
                quoting,
            } => {
                let unsent = Unsent::Location {
                    latitude,
                    longitude,
                };
                self.refuse(chat, quoting, unsent, reason);
            }
            Command::SendContact {
                chat,
                name,
                quoting,
                ..
            } => self.refuse(chat, quoting, Unsent::Contact { name }, reason),
            _ => {}
        }
    }
}

/// A contact message: the name shown and the card. A quote rides inside it,
/// where a phone puts it.
fn outgoing_contact(name: &str, card: &str, context: Option<wa::ContextInfo>) -> wa::Message {
    let mut contact = wa::message::ContactMessage::default();
    contact.display_name = Some(name.to_owned());
    contact.vcard = Some(card.to_owned());
    let mut message = wa::Message::default();
    message.contact_message = MessageField::some(contact);
    if let Some(context) = context {
        let _ = message.set_context_info(context);
    }
    message
}

fn card_of(name: &str, numbers: &[String], accounts: &[Option<String>]) -> String {
    let numbers: Vec<_> = numbers
        .iter()
        .enumerate()
        .map(|(index, number)| CardNumber {
            number: number.clone(),
            account: accounts.get(index).cloned().flatten(),
        })
        .collect();
    vcard::write(name, &numbers)
}

/// The digits to ask WhatsApp about, for each number. One without its country
/// code would name somebody else's.
fn checkable(numbers: &[String]) -> Vec<Option<String>> {
    numbers
        .iter()
        .map(|number| {
            number
                .trim()
                .starts_with('+')
                .then(|| crate::util::international_phone(number))
                .flatten()
        })
        .collect()
}

/// The account of each number asked about, from the `answered` ones that have
/// an account: their numbers, empty where WhatsApp named none.
fn accounts_of(phones: &[Option<String>], answered: &[String]) -> Vec<Option<String>> {
    // The only number asked about is the one answered, whatever it is called.
    let alone = phones.iter().flatten().count() == 1;
    phones
        .iter()
        .map(|phone| {
            let phone = phone.as_ref()?;
            if alone {
                let account = answered.first()?;
                return Some(if account.is_empty() { phone } else { account }.clone());
            }
            answered
                .iter()
                .find(|account| *account == phone)
                .or_else(|| {
                    answered.iter().find(|account| {
                        without_ninth_digit(phone).as_ref() == Some(*account)
                            || without_ninth_digit(account).as_ref() == Some(phone)
                    })
                })
                .cloned()
        })
        .collect()
}

/// A Brazilian mobile as it was before its number gained a ninth digit, which
/// is how WhatsApp still has many of them (see [`registered_number`]).
fn without_ninth_digit(phone: &str) -> Option<String> {
    (phone.len() == 13 && phone.starts_with("55") && phone.as_bytes()[4] == b'9')
        .then(|| format!("{}{}", &phone[..4], &phone[5..]))
}

#[cfg(test)]
mod tests {
    use super::super::receipt_tests::{self, PEER};
    use super::*;

    const ID: &str = "contact-fixture";

    fn send(name: &str, numbers: &[&str], quoting: Option<&str>) -> Command {
        Command::SendContact {
            chat: PEER.into(),
            name: name.into(),
            numbers: numbers.iter().map(|number| (*number).into()).collect(),
            quoting: quoting.map(crate::model::ReplyTarget::from),
        }
    }

    fn only_refusal(events: &std::sync::mpsc::Receiver<Event>) -> (Unsent, Refusal) {
        let mut events: Vec<_> = events.try_iter().collect();
        assert_eq!(events.len(), 1, "{events:?}");
        match events.remove(0) {
            Event::SendRefused { unsent, reason, .. } => (unsent, reason),
            other => panic!("expected a refusal: {other:?}"),
        }
    }

    fn unsent(name: &str) -> Unsent {
        Unsent::Contact { name: name.into() }
    }

    /// A worker with a contact whose two numbers are being checked.
    fn checking() -> (
        Worker,
        std::sync::mpsc::Receiver<Event>,
        mpsc::UnboundedReceiver<Command>,
    ) {
        let (mut worker, events, commands, _) = receipt_tests::worker();
        worker.archive.ensure_chat(PEER, "Fixture").unwrap();
        worker.hold_contact(
            PEER,
            ID,
            "Alice".into(),
            vec!["+15550101234".into(), "+15550105678".into()],
            None,
            None,
        );
        (worker, events, commands)
    }

    fn checked(accounts: &[Option<&str>]) -> Command {
        Command::ContactCardChecked {
            chat: PEER.into(),
            id: ID.into(),
            accounts: accounts.iter().map(|a| a.map(str::to_owned)).collect(),
        }
    }

    /// The card in the row, and the one in the message that goes out.
    fn cards(worker: &Worker) -> (String, String) {
        let row = worker.archive.message(PEER, ID).unwrap().unwrap();
        let Content::Contact { vcard, .. } = row.content else {
            panic!("a contact's row");
        };
        let raw = worker.archive.raw(PEER, ID).unwrap().unwrap();
        let message = wa::Message::decode_from_slice(&raw).unwrap();
        let sent = message.contact_message.as_option().unwrap();
        (vcard, sent.vcard.clone().unwrap())
    }

    #[tokio::test]
    async fn send_contact_refuses_bad_input_first() {
        let (mut worker, events, _, _) = receipt_tests::worker();
        let many = vec!["+15550101234"; MOST_NUMBERS + 1];
        for (name, numbers) in [
            ("  ", &["+15550101234"][..]),
            ("Alice", &[]),
            ("Alice", &many),
            ("Alice", &["+15550101234", " - "]),
        ] {
            // Before the missing quote, and before the missing connection.
            worker
                .handle_command(send(name, numbers, Some("missing-quote")))
                .await;
            assert_eq!(
                only_refusal(&events),
                (unsent(name.trim()), Refusal::Invalid)
            );
        }
        assert!(worker.archive.messages(PEER, None, 10).unwrap().is_empty());
    }

    #[tokio::test]
    async fn send_contact_is_refused_offline_and_quoting_gone() {
        let (mut worker, events, _, _) = receipt_tests::worker();
        for (quoting, reason) in [
            (Some("missing-quote"), Refusal::QuoteUnavailable),
            (None, Refusal::Offline),
        ] {
            worker
                .handle_command(send(" Alice ", &["+15550101234"], quoting))
                .await;
            assert_eq!(only_refusal(&events), (unsent("Alice"), reason));
        }
        assert!(worker.pending_contacts.is_empty());
        assert!(worker.archive.messages(PEER, None, 10).unwrap().is_empty());
    }

    #[tokio::test]
    async fn send_contact_is_refused_blocked_and_read_only() {
        let (mut worker, events, _, _) = receipt_tests::worker();
        worker.blocklist.ids = Some([PEER.into()].into());
        worker
            .handle_command(send("Alice", &["+15550101234"], None))
            .await;
        assert_eq!(only_refusal(&events), (unsent("Alice"), Refusal::Blocked));

        worker.blocklist.ids = Some(Default::default());
        worker.archive.ensure_chat(PEER, "Fixture").unwrap();
        worker.archive.set_left(PEER, true).unwrap();
        worker
            .handle_command(send("Alice", &["+15550101234"], None))
            .await;
        assert_eq!(only_refusal(&events), (unsent("Alice"), Refusal::ReadOnly));
    }

    #[tokio::test]
    async fn send_location_is_refused_read_only() {
        let (mut worker, events, _, _) = receipt_tests::worker();
        worker.archive.ensure_chat(PEER, "Fixture").unwrap();
        worker.archive.set_left(PEER, true).unwrap();
        for (ready, reason) in [(true, Refusal::ReadOnly), (false, Refusal::Offline)] {
            worker.privacy_ready = ready;
            worker
                .handle_command(Command::SendLocation {
                    chat: PEER.into(),
                    latitude: 1.25,
                    longitude: 2.5,
                    quoting: None,
                })
                .await;
            let spot = Unsent::Location {
                latitude: 1.25,
                longitude: 2.5,
            };
            assert_eq!(only_refusal(&events), (spot, reason));
        }
    }

    #[tokio::test]
    async fn a_checked_card_names_only_the_accounts_found() {
        let (mut worker, _events, mut commands) = checking();
        let (shown, _) = cards(&worker);
        assert!(!shown.contains("waid"), "{shown}");

        worker
            .handle_command(checked(&[Some("15550101234"), None]))
            .await;
        let (shown, sent) = cards(&worker);
        assert_eq!(shown, sent);
        assert!(shown.contains("TEL;type=CELL;waid=15550101234:+15550101234\r\n"));
        assert!(shown.contains("TEL;type=CELL:+15550105678\r\n"));
        // The test worker has no client, so the send ends as a failed one.
        assert!(matches!(
            commands.try_recv(),
            Ok(Command::Sent { id, error: Some(_), .. }) if id == ID
        ));
        // A second answer finds nothing to send.
        worker.handle_command(checked(&[None, None])).await;
        assert!(commands.try_recv().is_err());
        assert_eq!(cards(&worker).0, shown);
    }

    #[tokio::test]
    async fn a_contact_deleted_during_its_check_is_not_sent() {
        let (mut worker, _events, mut commands) = checking();
        worker
            .archive
            .execute_for_tests(&format!("DELETE FROM messages WHERE id = '{ID}'"));
        worker
            .handle_command(checked(&[Some("15550101234"), None]))
            .await;
        assert!(commands.try_recv().is_err());
        assert!(worker.archive.message(PEER, ID).unwrap().is_none());
        assert!(!worker.awaiting_ack.contains_key(ID));
        assert!(!worker.unconfirmed.contains_key(ID));
    }

    #[tokio::test]
    async fn a_contact_whose_chat_was_blocked_during_its_check_fails() {
        let (mut worker, _events, mut commands) = checking();
        worker.blocklist.ids = Some([PEER.into()].into());
        worker.handle_command(checked(&[None, None])).await;
        assert!(matches!(
            commands.try_recv(),
            Ok(Command::Sent { error: Some(error), .. }) if error.contains("read-only")
        ));
    }

    #[tokio::test]
    async fn a_logout_forgets_a_contact_being_checked() {
        let (mut worker, _events, mut commands) = checking();
        worker.on_logged_out().await;
        assert!(worker.pending_contacts.is_empty());
        while commands.try_recv().is_ok() {}
        worker
            .handle_command(checked(&[Some("15550101234"), None]))
            .await;
        assert!(commands.try_recv().is_err());
        assert!(worker.archive.message(PEER, ID).unwrap().is_none());
    }

    #[tokio::test]
    async fn a_contact_lost_with_the_connection_goes_out_again_with_its_accounts() {
        let (mut worker, _events, _commands) = checking();
        worker
            .handle_command(checked(&[Some("15550101234"), None]))
            .await;
        // Written to the link without an error, and the link drops before WhatsApp answers.
        worker
            .handle_command(Command::Sent {
                chat: PEER.into(),
                id: ID.into(),
                error: None,
            })
            .await;
        worker.link_dropped();
        let waiting = worker.archive.outbox().unwrap();
        assert_eq!(waiting.len(), 1);
        assert_eq!(waiting[0].id, ID);
        assert!(cards(&worker).1.contains("waid=15550101234:"));
    }

    #[test]
    fn a_contact_goes_out_as_a_card_and_comes_back_as_one() {
        let mut context = wa::ContextInfo::default();
        context.stanza_id = Some("quoted".to_owned());
        let card = card_of("Alice", &["+15550101234".into()], &[]);
        let message = outgoing_contact("Alice", &card, Some(context));
        assert_eq!(
            classify(&message),
            Some(Content::Contact {
                display_name: "Alice".into(),
                vcard: card,
            })
        );
        let context = context_of(&message).expect("contact context");
        assert_eq!(context.stanza_id.as_deref(), Some("quoted"));
    }

    #[test]
    fn results_match_numbers_by_digits() {
        let phones = |numbers: &[&str]| {
            checkable(&numbers.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>())
        };
        let answered =
            |numbers: &[&str]| numbers.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>();
        let some = |account: &str| Some(account.to_owned());

        // Only a number with its country code is asked about.
        let asked = phones(&["+1 (555) 010-1234", "0171 1234567", "15550105678", "+0"]);
        assert_eq!(asked, [some("15550101234"), None, None, None]);
        assert_eq!(
            accounts_of(&asked, &answered(&["15550101234"])),
            [some("15550101234"), None, None, None]
        );
        assert_eq!(accounts_of(&asked, &[]), [None, None, None, None]);
        // The only one asked about, answered without a number.
        assert_eq!(
            accounts_of(&asked, &answered(&[""]))[0],
            some("15550101234")
        );

        // Several, in any order, one of them without an account.
        let asked = phones(&["+15550101234", "+5571988887777", "+15550105678"]);
        assert_eq!(
            accounts_of(&asked, &answered(&["557188887777", "", "15550101234"])),
            [some("15550101234"), some("557188887777"), None]
        );
        // Both forms of one number, each with the account it names.
        let asked = phones(&["+5571988887777", "+557188887777"]);
        assert_eq!(
            accounts_of(&asked, &answered(&["557188887777", "5571988887777"])),
            [some("5571988887777"), some("557188887777")]
        );
    }
}
