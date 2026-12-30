//! Who asks to join a group, for its admins: listing them, and letting them
//! in or turning them away. For the Android app.
//!
//! WhatsApp keeps the requests; nothing of them is stored here or logged.

use super::*;
use crate::backend::{GroupAnswer, JoinRequest, MemberAnswer};
use whatsapp_rust::MembershipRequest;

impl Worker {
    /// What an admin's request about a group needs, or why it cannot go out.
    fn as_admin(&self, chat: &str) -> Result<(Arc<Client>, Jid), Failure> {
        if self
            .managed_group(chat)
            .is_some_and(|row| row.can_manage_group())
        {
            self.group_link(chat)
        } else {
            Err(Failure::Refused)
        }
    }

    pub(super) fn list_join_requests(&mut self, chat: ChatId) {
        let (client, jid) = match self.as_admin(&chat) {
            Ok(link) => link,
            Err(failure) => return self.group_managed(chat, GroupAnswer::Requests(Err(failure))),
        };
        let lids = self.lid_to_pn.clone();
        let commands = self.commands.clone();
        let waker = self.waker.clone();
        tokio::spawn(async move {
            let result = client
                .groups()
                .get_membership_requests(jid)
                .await
                .map(|requests| join_requests(&requests, &lids))
                .map_err(|error| group_admin::failure_of(&error));
            let _ = commands.send(Command::GroupManaged {
                chat,
                answer: GroupAnswer::Requests(result),
            });
            waker.wake();
        });
    }

    pub(super) fn answer_join_requests(
        &mut self,
        chat: ChatId,
        people: Vec<ChatId>,
        approve: bool,
    ) {
        let jids: Vec<Jid> = people.iter().filter_map(|id| Self::jid_of(id)).collect();
        let link = if jids.is_empty() || jids.len() != people.len() {
            Err(Failure::Failed)
        } else {
            self.as_admin(&chat)
        };
        let (client, jid) = match link {
            Ok(link) => link,
            Err(failure) => {
                return self.group_managed(
                    chat,
                    GroupAnswer::RequestsAnswered {
                        people,
                        approve,
                        result: Err(failure),
                    },
                );
            }
        };
        log::info!("answering {} requests to join a group", jids.len());
        let lids = self.lid_to_pn.clone();
        let commands = self.commands.clone();
        let waker = self.waker.clone();
        tokio::spawn(async move {
            let groups = client.groups();
            let result = if approve {
                groups.approve_membership_requests(jid, &jids).await
            } else {
                groups.reject_membership_requests(jid, &jids).await
            }
            .map(|answers| group_admin::member_answers(&answers, &lids))
            .map_err(|error| group_admin::failure_of(&error));
            let _ = commands.send(Command::GroupManaged {
                chat,
                answer: GroupAnswer::RequestsAnswered {
                    people,
                    approve,
                    result,
                },
            });
            waker.wake();
        });
    }

    /// Whoever was let in is a member now: the metadata says who that is.
    pub(super) fn join_requests_answered(
        &mut self,
        chat: ChatId,
        people: Vec<ChatId>,
        approve: bool,
        result: Result<Vec<MemberAnswer>, Failure>,
    ) {
        let joined =
            matches!(&result, Ok(answers) if answers.iter().any(|one| one.error.is_none()));
        if approve && joined {
            self.request_group_info(&chat, true);
        }
        self.emit(Event::JoinRequestsAnswered {
            chat,
            people,
            approve,
            result,
        });
    }
}

/// The requests in WhatsApp's order, under canonical chat ids.
fn join_requests(
    requests: &[MembershipRequest],
    lids: &HashMap<String, String>,
) -> Vec<JoinRequest> {
    requests
        .iter()
        .map(|request| JoinRequest {
            id: new_group::canonical_jid(&request.jid, lids),
            asked_at: request.request_time.and_then(|at| i64::try_from(at).ok()),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const GROUP: &str = "120363000000000001@g.us";
    const ME: &str = "15550000000@s.whatsapp.net";
    const ADA: &str = "15550000001@s.whatsapp.net";
    const TOM: &str = "77@lid";

    fn group(admin: bool) -> (Worker, std::sync::mpsc::Receiver<Event>) {
        let (mut worker, events, _commands, _wa) = super::super::receipt_tests::worker();
        worker.me_pn = Some(ME.into());
        worker.archive.ensure_chat(GROUP, "Club").unwrap();
        worker
            .archive
            .set_group_info(GROUP, Some("Club"), &[ME.into()], false)
            .unwrap();
        worker.archive.set_group_rights(GROUP, true, admin).unwrap();
        (worker, events)
    }

    fn list() -> Command {
        Command::ListJoinRequests { chat: GROUP.into() }
    }

    fn answer(people: &[&str]) -> Command {
        Command::AnswerJoinRequests {
            chat: GROUP.into(),
            people: people.iter().map(|id| (*id).to_owned()).collect(),
            approve: true,
        }
    }

    fn failures(events: &std::sync::mpsc::Receiver<Event>) -> Vec<Option<Failure>> {
        events
            .try_iter()
            .filter_map(|event| match event {
                Event::JoinRequests { result, .. } => Some(result.err()),
                Event::JoinRequestsAnswered { result, .. } => Some(result.err()),
                _ => None,
            })
            .collect()
    }

    /// In WhatsApp's order, the window sorts; a privacy id under its number
    /// where that is known.
    #[test]
    fn join_requests_keep_whatsapps_order() {
        let lids = HashMap::from([("900".to_owned(), "15550000001".to_owned())]);
        let asked = |id: &str, request_time| MembershipRequest {
            jid: id.parse().unwrap(),
            request_time,
        };
        assert_eq!(
            join_requests(&[asked(TOM, Some(5)), asked("900@lid", None)], &lids),
            [
                JoinRequest {
                    id: TOM.into(),
                    asked_at: Some(5)
                },
                JoinRequest {
                    id: ADA.into(),
                    asked_at: None
                },
            ]
        );
    }

    #[tokio::test]
    async fn join_requests_are_for_admins_who_are_connected() {
        let (mut worker, events) = group(false);
        worker.handle_command(list()).await;
        worker.handle_command(answer(&[ADA])).await;
        assert_eq!(failures(&events), [Some(Failure::Refused); 2]);
        assert!(worker.group_info_queue.contains(&GROUP.to_owned()));

        let (mut worker, events) = group(true);
        worker.handle_command(list()).await;
        worker.handle_command(answer(&[ADA])).await;
        worker.handle_command(answer(&[])).await;
        assert_eq!(
            failures(&events),
            [
                Some(Failure::Offline),
                Some(Failure::Offline),
                Some(Failure::Failed)
            ]
        );
    }

    /// Each person has an answer of their own; the group is read again only
    /// when somebody joined.
    #[tokio::test]
    async fn an_approval_refreshes_the_group() {
        let one = |id: &str, error: Option<&str>| MemberAnswer {
            id: id.into(),
            error: error.map(str::to_owned),
        };
        for (approve, answers, refreshed) in [
            (true, vec![one(ADA, None), one(TOM, Some("404"))], true),
            (true, vec![one(TOM, Some("404"))], false),
            (false, vec![one(ADA, None)], false),
        ] {
            let (mut worker, events) = group(true);
            worker
                .handle_command(Command::GroupManaged {
                    chat: GROUP.into(),
                    answer: GroupAnswer::RequestsAnswered {
                        people: vec![ADA.into()],
                        approve,
                        result: Ok(answers.clone()),
                    },
                })
                .await;
            assert_eq!(!worker.group_info_queue.is_empty(), refreshed);
            assert!(events.try_iter().any(|event| matches!(event,
                Event::JoinRequestsAnswered { approve: said, result: Ok(got), .. }
                    if said == approve && got == answers)));
        }
    }

    /// Who asks is private until the archive's locks are known.
    #[tokio::test]
    async fn join_requests_wait_for_privacy() {
        let (mut worker, events) = group(true);
        worker.privacy_ready = false;
        worker.handle_command(list()).await;
        worker.handle_command(answer(&[ADA])).await;
        assert!(failures(&events).is_empty());
    }

    #[tokio::test]
    async fn request_notifications_say_requests_changed() {
        use whatsapp_rust::wacore::stanza::groups::{
            GroupNotificationAction, MembershipRequestMethod,
        };
        let method = || MembershipRequestMethod::InviteLink;
        for (action, changed) in [
            (
                GroupNotificationAction::created_membership_requests()
                    .request_method(method())
                    .requests(Vec::new())
                    .build(),
                true,
            ),
            (
                GroupNotificationAction::revoked_membership_requests()
                    .participants(Vec::new())
                    .build(),
                true,
            ),
            (
                GroupNotificationAction::membership_approval_request()
                    .request_method(method())
                    .build(),
                true,
            ),
            (GroupNotificationAction::Unlocked, false),
        ] {
            let (mut worker, events) = group(true);
            let update = wa_events::GroupUpdate::builder()
                .group_jid(GROUP.parse().unwrap())
                .timestamp(whatsapp_rust::wacore::time::from_secs(100).unwrap())
                .is_lid_addressing_mode(false)
                .action(Box::new(action))
                .build();
            worker
                .handle_wa_event(Arc::new(wa_events::Event::GroupUpdate(update)))
                .await;
            assert_eq!(
                events
                    .try_iter()
                    .any(|event| matches!(event, Event::JoinRequestsChanged { .. })),
                changed
            );
        }
    }
}
