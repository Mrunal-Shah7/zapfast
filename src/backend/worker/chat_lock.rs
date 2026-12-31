//! Locking a chat with an answer, for the Android app: the lock shows at once
//! and is taken back when WhatsApp does not accept it. The desktop's
//! `SetLocked` tells nobody how it ended.

use super::*;
use crate::backend::LockOutcome;

/// How long WhatsApp has to take a lock before it counts as refused.
const LOCK_PATIENCE: Duration = Duration::from_secs(30);
/// How long after that a late acceptance is still applied, without a second
/// answer.
const LOCK_LATE_PATIENCE: Duration = Duration::from_secs(300);

/// A lock on its way: what it was, and which attempt it belongs to.
#[derive(Clone, Debug)]
pub struct LockAttempt {
    pub chat: ChatId,
    pub locked: bool,
    /// The clock the archive compares with the phone's changes, in
    /// milliseconds.
    sent_at: i64,
    before: bool,
    generation: u64,
    session: u64,
}

impl Worker {
    fn lock_answer(&self, chat: ChatId, locked: bool, outcome: LockOutcome) {
        self.emit(Event::LockAnswer {
            chat,
            locked,
            outcome,
        });
    }

    pub(super) fn lock_chat(&mut self, chat: ChatId, locked: bool) {
        let Some(client) = self.connected_client() else {
            return self.lock_answer(chat, locked, LockOutcome::Offline);
        };
        let Some((jid, attempt)) = self.begin_lock(&chat, locked) else {
            return;
        };
        let commands = self.commands.clone();
        let waker = self.waker.clone();
        tokio::spawn(async move {
            let call = async {
                let actions = client.chat_actions();
                if locked {
                    actions.lock_chat(&jid).await
                } else {
                    actions.unlock_chat(&jid).await
                }
            };
            tokio::pin!(call);
            match tokio::time::timeout(LOCK_PATIENCE, &mut call).await {
                Ok(result) => {
                    let _ = commands.send(Command::LockSent {
                        attempt,
                        accepted: result.is_ok(),
                    });
                }
                Err(_) => {
                    let _ = commands.send(Command::LockSent {
                        attempt: attempt.clone(),
                        accepted: false,
                    });
                    waker.wake();
                    if let Ok(Ok(())) = tokio::time::timeout(LOCK_LATE_PATIENCE, &mut call).await {
                        let _ = commands.send(Command::LockLate { attempt });
                    }
                }
            }
            waker.wake();
        });
    }

    /// Shows the lock at once. `None` when it was answered here: there is
    /// nothing to send.
    fn begin_lock(&mut self, chat: &ChatId, locked: bool) -> Option<(Jid, LockAttempt)> {
        let row = self
            .archive
            .chat(chat)
            .ok()
            .flatten()
            .filter(|row| !row.is_channel() && row.id != "status@broadcast");
        let (Some(row), Some(jid)) = (row, Self::jid_of(chat)) else {
            self.lock_answer(chat.clone(), locked, LockOutcome::Refused);
            return None;
        };
        if row.locked == locked {
            self.lock_answer(chat.clone(), locked, LockOutcome::Accepted);
            return None;
        }
        let generation = self.lock_generation.entry(chat.clone()).or_default();
        *generation = generation.wrapping_add(1);
        let attempt = LockAttempt {
            chat: chat.clone(),
            locked,
            sent_at: jiff::Timestamp::now().as_millisecond(),
            before: row.locked,
            generation: *generation,
            session: self.account_session,
        };
        let _ = self.archive.set_locked_at(chat, locked, attempt.sent_at);
        self.emit_chat(chat);
        Some((jid, attempt))
    }

    /// Neither from an account that has left nor followed by another attempt.
    fn is_newest(&self, attempt: &LockAttempt) -> bool {
        attempt.session == self.account_session
            && self.lock_generation.get(&attempt.chat) == Some(&attempt.generation)
    }

    pub(super) fn lock_sent(&mut self, attempt: LockAttempt, accepted: bool) {
        if !self.is_newest(&attempt) {
            return;
        }
        let outcome = if accepted {
            LockOutcome::Accepted
        } else {
            log::warn!("WhatsApp did not take a chat lock");
            // A change the phone made since is newer, and stays.
            let _ = self
                .archive
                .set_locked_at(&attempt.chat, attempt.before, attempt.sent_at);
            self.emit_chat(&attempt.chat);
            LockOutcome::Refused
        };
        self.lock_answer(attempt.chat, attempt.locked, outcome);
    }

    /// Taken after all: it was answered already, so it only shows.
    pub(super) fn lock_late(&mut self, attempt: LockAttempt) {
        if self.is_newest(&attempt) {
            let _ = self
                .archive
                .set_locked_at(&attempt.chat, attempt.locked, attempt.sent_at);
            self.emit_chat(&attempt.chat);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ADA: &str = "15550000001@s.whatsapp.net";

    fn worker_with_chat() -> (Worker, std::sync::mpsc::Receiver<Event>) {
        let (mut worker, events, _commands, _wa) = super::super::receipt_tests::worker();
        worker.ensure_chat(ADA, None);
        let _ = events.try_iter().count();
        (worker, events)
    }

    fn answers(events: &std::sync::mpsc::Receiver<Event>) -> Vec<LockOutcome> {
        events
            .try_iter()
            .filter_map(|event| match event {
                Event::LockAnswer { outcome, .. } => Some(outcome),
                _ => None,
            })
            .collect()
    }

    fn is_locked(worker: &Worker) -> bool {
        worker.archive.chat(ADA).unwrap().unwrap().locked
    }

    fn begin(worker: &mut Worker, locked: bool) -> LockAttempt {
        worker.begin_lock(&ADA.to_owned(), locked).unwrap().1
    }

    #[tokio::test]
    async fn lock_chat_offline_changes_nothing() {
        let (mut worker, events) = worker_with_chat();
        worker
            .handle_command(Command::LockChat {
                chat: ADA.into(),
                locked: true,
            })
            .await;
        assert_eq!(answers(&events), [LockOutcome::Offline]);
        assert!(!is_locked(&worker));
    }

    #[test]
    fn lock_chat_unknown_chat_is_refused() {
        let (mut worker, events) = worker_with_chat();
        for id in ["15550000009@s.whatsapp.net", "status@broadcast"] {
            assert!(worker.begin_lock(&id.to_owned(), true).is_none());
        }
        worker.archive.ensure_chat("12@newsletter", "News").unwrap();
        assert!(
            worker
                .begin_lock(&"12@newsletter".to_owned(), true)
                .is_none()
        );
        assert_eq!(answers(&events), [LockOutcome::Refused; 3]);
    }

    #[test]
    fn lock_chat_already_in_that_state_answers_at_once() {
        let (mut worker, events) = worker_with_chat();
        assert!(worker.begin_lock(&ADA.to_owned(), false).is_none());
        assert_eq!(answers(&events), [LockOutcome::Accepted]);
    }

    #[test]
    fn a_lock_shows_at_once_and_stays_when_accepted() {
        let (mut worker, events) = worker_with_chat();
        let attempt = begin(&mut worker, true);
        assert!(is_locked(&worker));
        worker.lock_sent(attempt, true);
        assert_eq!(answers(&events), [LockOutcome::Accepted]);
        assert!(is_locked(&worker));
    }

    #[test]
    fn lock_sent_err_puts_the_lock_back() {
        let (mut worker, events) = worker_with_chat();
        let attempt = begin(&mut worker, true);
        worker.lock_sent(attempt, false);
        assert_eq!(answers(&events), [LockOutcome::Refused]);
        assert!(!is_locked(&worker));
    }

    #[test]
    fn lock_sent_err_keeps_a_newer_phone_change() {
        let (mut worker, _events) = worker_with_chat();
        let attempt = begin(&mut worker, true);
        worker
            .archive
            .set_locked_at(ADA, true, attempt.sent_at + 1)
            .unwrap();
        worker.lock_sent(attempt, false);
        assert!(is_locked(&worker));
    }

    #[test]
    fn an_answer_to_an_older_attempt_or_account_says_nothing() {
        let (mut worker, events) = worker_with_chat();
        let first = begin(&mut worker, true);
        let second = begin(&mut worker, false);
        worker.lock_sent(first.clone(), false);
        worker.lock_late(first);
        assert!(answers(&events).is_empty());
        assert!(!is_locked(&worker));
        worker.account_session += 1;
        worker.lock_sent(second, true);
        assert!(answers(&events).is_empty());
    }

    #[test]
    fn lock_late_applies_without_a_second_answer() {
        let (mut worker, events) = worker_with_chat();
        let attempt = begin(&mut worker, true);
        worker.lock_sent(attempt.clone(), false);
        worker.lock_late(attempt);
        assert_eq!(answers(&events), [LockOutcome::Refused]);
        assert!(is_locked(&worker));
    }
}
