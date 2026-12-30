//! Asking WhatsApp for one person's About, for the Android app's contact info.
//!
//! The text is another person's: it is passed on and neither stored nor logged.

use super::*;

impl Worker {
    /// Every request is answered, so that the interface need not wait for nothing.
    pub(super) fn fetch_about(&mut self, id: String) {
        let (Some(client), Some(jid)) = (self.connected_client(), Self::jid_of(&id)) else {
            self.emit(Event::About { id, about: None });
            return;
        };
        let commands = self.commands.clone();
        let generation = self.contact_generation;
        tokio::spawn(async move {
            let about = match client
                .contacts()
                .get_user_info(std::slice::from_ref(&jid))
                .await
            {
                // One person was asked for: the answer may name them by their other id.
                Ok(info) => info.into_values().find_map(|info| info.status),
                Err(_) => {
                    log::debug!("about not fetched");
                    None
                }
            };
            let _ = commands.send(Command::AboutFetched {
                generation,
                id,
                about,
            });
        });
    }

    /// An answer for an account that is gone is no answer.
    pub(super) fn about_fetched(&mut self, generation: u64, id: String, about: Option<String>) {
        let about = about
            .filter(|about| !about.is_empty())
            .filter(|_| generation == self.contact_generation);
        self.emit(Event::About { id, about });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ADA: &str = "15550000001@s.whatsapp.net";

    async fn abouts(command: Command, ready: bool) -> Vec<(String, Option<String>)> {
        let (mut worker, events, _, _) = super::super::receipt_tests::worker();
        worker.privacy_ready = ready;
        worker.contact_generation = 3;
        worker.handle_command(command).await;
        events
            .try_iter()
            .filter_map(|event| match event {
                Event::About { id, about } => Some((id, about)),
                _ => None,
            })
            .collect()
    }

    fn fetched(generation: u64, about: Option<&str>) -> Command {
        Command::AboutFetched {
            generation,
            id: ADA.into(),
            about: about.map(Into::into),
        }
    }

    #[tokio::test]
    async fn without_a_connection_the_answer_is_none() {
        for id in [ADA, "not an id"] {
            let command = Command::FetchAbout { id: id.into() };
            assert_eq!(abouts(command, true).await, [(id.to_owned(), None)]);
        }
    }

    #[tokio::test]
    async fn an_about_is_passed_on() {
        let some = |about: &str| [(ADA.to_owned(), Some(about.to_owned()))];
        let none = [(ADA.to_owned(), None)];
        assert_eq!(abouts(fetched(3, Some("Hi")), true).await, some("Hi"));
        assert_eq!(abouts(fetched(3, None), true).await, none);
        assert_eq!(abouts(fetched(3, Some("")), true).await, none);
        assert_eq!(abouts(fetched(2, Some("Hi")), true).await, none);
    }

    #[tokio::test]
    async fn an_about_waits_for_the_locks_to_be_known() {
        assert!(abouts(fetched(3, Some("Hi")), false).await.is_empty());
    }

    /// The events of saving a contact, by name, in order.
    async fn save(command: Command) -> Vec<String> {
        let (mut worker, events, _, _) = super::super::receipt_tests::worker();
        worker.privacy_ready = true;
        worker.contact_generation = 3;
        worker.handle_command(command).await;
        events
            .try_iter()
            .filter_map(|event| match event {
                Event::Error(_) => Some("error".to_owned()),
                Event::Contacts(_) => Some("contacts".to_owned()),
                Event::Info(_) => Some("info".to_owned()),
                Event::ContactSaveFinished { id, failure } => {
                    assert_eq!(id, ADA);
                    Some(format!("{failure:?}"))
                }
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn a_save_without_a_client_reports_offline() {
        let command = Command::SaveContact {
            id: ADA.into(),
            full_name: "Ada Fixture".into(),
            first_name: Some("Ada".into()),
            to_phone: false,
        };
        assert_eq!(save(command).await, ["error", "Some(Offline)"]);
    }

    #[tokio::test]
    async fn a_save_reports_its_result_last() {
        let saved = |generation, error: Option<&str>| Command::ContactSaved {
            generation,
            id: ADA.into(),
            name: "Ada Fixture".into(),
            first_name: Some("Ada".into()),
            error: error.map(Into::into),
        };
        assert_eq!(save(saved(3, None)).await, ["contacts", "info", "None"]);
        assert_eq!(save(saved(3, Some("no"))).await, ["error", "Some(Refused)"]);
        assert!(save(saved(2, None)).await.is_empty());
    }
}
