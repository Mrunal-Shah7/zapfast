//! The account's timer for new one-to-one chats, for the Android app: asking
//! WhatsApp for it, changing it, and telling the interface what it is.

use super::*;
use whatsapp_rust::usync::{
    UsyncContext, UsyncMode, UsyncProtocol, UsyncProtocolKind, UsyncProtocolResult, UsyncQuery,
    UsyncUser,
};

/// The setting and when it was made, in seconds.
pub type DefaultTimer = (u32, i64);

impl Worker {
    pub(super) fn emit_default_timer(&self) {
        self.emit(Event::DefaultTimer {
            seconds: self.default_ephemeral_expiration(),
        });
    }

    /// Keeps the newer of what is stored and `(seconds, setting time)`.
    pub(super) fn store_default_timer(&self, (seconds, at): DefaultTimer) {
        let stored = self
            .archive
            .meta("default_ephemeral_setting_timestamp")
            .ok()
            .flatten()
            .and_then(|value| value.parse::<i64>().ok())
            .unwrap_or_default();
        if at < stored {
            return;
        }
        let _ = self
            .archive
            .set_meta("default_ephemeral_expiration", &seconds.to_string());
        let _ = self
            .archive
            .set_meta("default_ephemeral_setting_timestamp", &at.to_string());
    }

    /// WhatsApp tells of the setting only when it changes, so each connection
    /// asks for the account's own.
    pub(super) fn read_default_timer(&self) {
        let (Some(client), Some(own)) = (
            self.client.clone(),
            self.me_pn.as_deref().and_then(Self::jid_of),
        ) else {
            return;
        };
        let session = self.account_session;
        let commands = self.commands.clone();
        tokio::spawn(async move {
            let value = ask(&client, own).await;
            log::info!(
                "default timer: {}",
                if value.is_some() {
                    "read"
                } else {
                    "not answered"
                }
            );
            let _ = commands.send(Command::DefaultTimerRead { session, value });
        });
    }

    pub(super) fn default_timer_read(&self, session: u64, value: Option<DefaultTimer>) {
        if session != self.account_session {
            return;
        }
        if let Some(value) = value {
            self.store_default_timer(value);
        }
        self.emit_default_timer();
    }

    pub(super) fn set_default_timer(&self, seconds: u32) {
        let Some(client) = self.connected_client() else {
            self.emit(Event::DefaultTimerFailed { offline: true });
            return;
        };
        let session = self.account_session;
        let commands = self.commands.clone();
        let waker = self.waker.clone();
        tokio::spawn(async move {
            let saved = client.set_default_disappearing_mode(seconds).await.is_ok();
            let _ = commands.send(Command::DefaultTimerSet {
                seconds,
                session,
                saved,
            });
            waker.wake();
        });
    }

    pub(super) fn default_timer_set(&self, seconds: u32, session: u64, saved: bool) {
        if session != self.account_session {
            return;
        }
        if saved {
            self.store_default_timer((seconds, crate::util::now()));
            self.emit(Event::DefaultTimerSaved { seconds });
            self.emit_default_timer();
        } else {
            log::warn!("WhatsApp did not take the default timer");
            self.emit(Event::DefaultTimerFailed { offline: false });
        }
    }
}

async fn ask(client: &Client, own: Jid) -> Option<DefaultTimer> {
    let query = UsyncQuery::new(
        UsyncMode::Query,
        UsyncContext::Background,
        vec![UsyncProtocol::DisappearingMode],
        vec![UsyncUser::from_jid(own.to_non_ad())],
    )
    .ok()?;
    let answer = client.query_usync(query).await.ok()?;
    let mode = answer
        .users
        .first()?
        .protocol(UsyncProtocolKind::DisappearingMode)?;
    let UsyncProtocolResult::DisappearingMode(outcome) = mode else {
        return None;
    };
    let value = outcome.value()?;
    let seconds = if value.ephemerality_disabled {
        0
    } else {
        value.duration_seconds
    };
    Some((seconds, value.setting_timestamp))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn worker() -> (Worker, std::sync::mpsc::Receiver<Event>) {
        let (worker, events, _commands, _wa) = super::super::receipt_tests::worker();
        (worker, events)
    }

    /// Saved seconds, then each value told, then each failure.
    fn told(events: &std::sync::mpsc::Receiver<Event>) -> Vec<String> {
        events
            .try_iter()
            .filter_map(|event| match event {
                Event::DefaultTimer { seconds } => Some(format!("is {seconds:?}")),
                Event::DefaultTimerSaved { seconds } => Some(format!("saved {seconds}")),
                Event::DefaultTimerFailed { offline } => Some(format!("failed {offline}")),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn set_default_timer_offline_fails() {
        let (mut worker, events) = worker();
        worker
            .handle_command(Command::SetDefaultTimer { seconds: 86_400 })
            .await;
        assert_eq!(told(&events), ["failed true"]);
        assert_eq!(worker.default_ephemeral_expiration(), None);
    }

    #[test]
    fn default_timer_set_stores_and_reports() {
        let (worker, events) = worker();
        let session = worker.account_session;
        worker.default_timer_set(604_800, session, true);
        worker.default_timer_set(0, session, false);
        worker.default_timer_set(0, session + 1, true);
        assert_eq!(
            told(&events),
            ["saved 604800", "is Some(604800)", "failed false"]
        );
    }

    #[test]
    fn default_timer_read_keeps_the_newer() {
        let (worker, events) = worker();
        let session = worker.account_session;
        worker.default_timer_read(session, None);
        worker.default_timer_read(session, Some((86_400, 200)));
        worker.default_timer_read(session, Some((0, 100)));
        worker.default_timer_read(session, None);
        assert_eq!(
            told(&events),
            [
                "is None",
                "is Some(86400)",
                "is Some(86400)",
                "is Some(86400)"
            ]
        );
    }
}
