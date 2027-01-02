//! Stream one chat to a readable file, optionally with its already-saved attachments.

use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use rusqlite::params;
use zip::write::SimpleFileOptions;

use super::Archive;
use crate::model::Content;

const PAGE: i64 = 128;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub messages: u64,
    pub files: u64,
    pub missing: u64,
}

/// What an export would write, by the archive alone: a file that it holds as
/// downloaded may be gone from the disk.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ExportCounts {
    pub messages: u64,
    /// Attachments downloaded, and their size as their senders gave it.
    pub files: u64,
    pub bytes: u64,
    /// Attachments not downloaded.
    pub missing: u64,
}

/// Why an export ended without a file, for an app that says it in its own words.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExportError {
    Cancelled,
    /// Another export was started.
    Replaced,
    /// The app is locked.
    AppLocked,
    ChatLocked,
    /// Advanced chat privacy is on.
    ChatLimited,
    ChatGone,
    /// Which chats are locked is not known yet.
    NotReady,
    OutOfSpace,
    Other(String),
}

/// A refusal of the export's own, in the words the desktop shows.
#[derive(Debug)]
struct Refusal {
    reason: ExportError,
    text: &'static str,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.text)
    }
}

impl std::error::Error for Refusal {}

fn refuse(reason: ExportError, text: &'static str) -> anyhow::Error {
    Refusal { reason, text }.into()
}

/// The reason behind a failed export.
pub(crate) fn classify(error: &anyhow::Error) -> ExportError {
    fn full(error: &std::io::Error) -> bool {
        // Some layers keep only the kind, others only the system's number.
        error.kind() == std::io::ErrorKind::StorageFull || error.raw_os_error() == Some(28)
    }
    for cause in error.chain() {
        if let Some(refusal) = cause.downcast_ref::<Refusal>() {
            return refusal.reason.clone();
        }
        let io = match cause.downcast_ref::<zip::result::ZipError>() {
            Some(zip::result::ZipError::Io(error)) => Some(error),
            _ => cause.downcast_ref::<std::io::Error>(),
        };
        if io.is_some_and(full) {
            return ExportError::OutOfSpace;
        }
    }
    ExportError::Other(error.to_string())
}

/// What stands at the top of the transcript, and in which times it is written.
pub(crate) enum Style {
    /// UTC.
    Desktop,
    /// The phone's own time zone.
    Android { time_zone: jiff::tz::TimeZone },
}

/// How an export gets on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Report {
    /// What there is to write, before the first message. Android's only.
    Started(ExportCounts),
    Progress(Counts),
}

/// How often Android's export says how far it is: its app drops what it cannot
/// take in, and the last word must not be among that.
const REPORT_EVERY: Duration = Duration::from_millis(100);

impl Archive {
    /// A separate, verified SQLCipher reader. No migrations or new archive may be created.
    pub(crate) fn export_reader(path: &Path) -> Result<Self> {
        ensure!(path.is_file(), "The archive is unavailable");
        let key = super::encryption::key_for(path)?;
        Ok(Self {
            connection: super::encryption::read_only(path, &key)?,
        })
    }

    /// Runs on a blocking task, never on the interface or the account's worker thread.
    pub(crate) fn export_chat(
        &self,
        chat: &str,
        target: &Path,
        include_media: bool,
        cancelled: &AtomicBool,
        progress: impl Fn(Counts),
    ) -> Result<Counts> {
        self.export_chat_with(
            chat,
            target,
            include_media,
            cancelled,
            &Style::Desktop,
            &mut |report| {
                if let Report::Progress(counts) = report {
                    progress(counts);
                }
            },
        )
    }

    /// What an export of `chat` would find, without looking at its files.
    pub(crate) fn count_export(&self, chat: &str, cancelled: &AtomicBool) -> Result<ExportCounts> {
        let upper = self.newest_row(chat)?;
        let mut query = self
            .connection
            .prepare("SELECT content FROM messages WHERE chat = ?1 AND rowid <= ?2")?;
        let mut rows = query.query(params![chat, upper])?;
        let mut counts = ExportCounts::default();
        while let Some(row) = rows.next()? {
            check_cancelled(cancelled)?;
            counts.messages += 1;
            for slot in attachment_slots(&read_content(&row.get::<_, String>(0)?)?) {
                if slot.path.is_some() {
                    counts.files += 1;
                    counts.bytes += slot.size;
                } else {
                    counts.missing += 1;
                }
            }
        }
        Ok(counts)
    }

    /// Messages above it arrived after the export started.
    fn newest_row(&self, chat: &str) -> Result<i64> {
        Ok(self.connection.query_row(
            "SELECT COALESCE(MAX(rowid), 0) FROM messages WHERE chat = ?1",
            [chat],
            |row| row.get(0),
        )?)
    }

    /// [`Archive::export_chat`] in either style.
    pub(crate) fn export_chat_with(
        &self,
        chat: &str,
        target: &Path,
        include_media: bool,
        cancelled: &AtomicBool,
        style: &Style,
        report: &mut dyn FnMut(Report),
    ) -> Result<Counts> {
        let _snapshot = self.connection.unchecked_transaction()?;
        let known = self
            .chat(chat)?
            .ok_or_else(|| refuse(ExportError::ChatGone, "This chat is no longer available"))?;
        if known.locked {
            return Err(refuse(
                ExportError::ChatLocked,
                "Locked chats cannot be exported",
            ));
        }
        let found = match style {
            Style::Desktop => None,
            Style::Android { .. } => {
                let found = self.count_export(chat, cancelled)?;
                report(Report::Started(found));
                Some(found)
            }
        };
        let folder = target.parent().context("Choose an export folder")?;
        let mut transcript = tempfile::NamedTempFile::new_in(folder)?;
        writeln!(transcript, "ZapFast chat export: {}", one_line(&known.name))?;
        match style {
            Style::Desktop => {
                writeln!(
                    transcript,
                    "Times are UTC. Only locally saved messages are included."
                )?;
                writeln!(
                    transcript,
                    "No history or attachments were downloaded for this export.\n"
                )?;
            }
            Style::Android { time_zone } => {
                writeln!(
                    transcript,
                    "Times are in the phone's time zone, {}.",
                    time_zone.iana_name().unwrap_or("UTC")
                )?;
                writeln!(transcript, "Only locally saved messages are included.")?;
                if include_media && found.is_some_and(|found| found.missing > 0) {
                    writeln!(
                        transcript,
                        "Some attachments were not downloaded to this device and are not included."
                    )?;
                }
                writeln!(transcript)?;
            }
        }
        let zone = match style {
            Style::Desktop => jiff::tz::TimeZone::UTC,
            Style::Android { time_zone } => time_zone.clone(),
        };
        let mut bundle = include_media
            .then(|| tempfile::NamedTempFile::new_in(folder))
            .transpose()?;
        let mut zip = bundle
            .as_mut()
            .map(|file| zip::ZipWriter::new(file.as_file_mut()));
        let upper = self.newest_row(chat)?;
        let mut told = Instant::now();
        let contacts: std::collections::HashMap<_, _> = self
            .contacts()?
            .into_iter()
            .map(|contact| (contact.id.clone(), contact))
            .collect();
        let mut cursor = (i64::MIN, i64::MIN, i64::MIN);
        let mut counts = Counts::default();
        loop {
            check_cancelled(cancelled)?;
            let reason = match self.chat(chat)? {
                None => Some(ExportError::ChatGone),
                Some(chat) => chat.locked.then_some(ExportError::ChatLocked),
            };
            if let Some(reason) = reason {
                return Err(refuse(
                    reason,
                    "This chat is no longer available for export",
                ));
            }
            // Match transcript ordering, including the phone's order for timestamp ties.
            // The rowid ceiling excludes messages arriving after the export starts.
            let mut query = self.connection.prepare(
                "SELECT rowid, timestamp, COALESCE(history_order, 9223372036854775807),
                        sender, sender_name, from_me, content, edited
                 FROM messages WHERE chat = ?1 AND rowid <= ?2
                   AND (timestamp, COALESCE(history_order, 9223372036854775807), rowid) > (?3, ?4, ?5)
                 ORDER BY timestamp, COALESCE(history_order, 9223372036854775807), rowid LIMIT ?6",
            )?;
            let rows = query
                .query_map(
                    params![chat, upper, cursor.0, cursor.1, cursor.2, PAGE],
                    |row| {
                        Ok((
                            row.get::<_, i64>(0)?,
                            row.get::<_, i64>(1)?,
                            row.get::<_, i64>(2)?,
                            row.get::<_, String>(3)?,
                            row.get::<_, Option<String>>(4)?,
                            row.get::<_, bool>(5)?,
                            row.get::<_, String>(6)?,
                            row.get::<_, bool>(7)?,
                        ))
                    },
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            if rows.is_empty() {
                break;
            }
            for (rowid, at, order, sender, name, own, json, edited) in rows {
                check_cancelled(cancelled)?;
                let content = read_content(&json)?;
                let sender = if own {
                    "You".to_owned()
                } else {
                    // As the reader saved them, else as they call themselves:
                    // one person has one name all through the file.
                    let contact = contacts.get(&sender);
                    contact
                        .and_then(|contact| contact.full_name.clone())
                        .or(name.filter(|name| !name.is_empty()))
                        .or_else(|| contact.and_then(|contact| contact.push_name.clone()))
                        .unwrap_or_else(|| sender.split('@').next().unwrap_or(&sender).to_owned())
                };
                let stamp = jiff::Timestamp::from_second(at)?.to_zoned_datetime(zone.clone());
                writeln!(
                    transcript,
                    "{} - {}: {}{}",
                    stamp.strftime("%d/%m/%Y, %H:%M:%S"),
                    one_line(&sender),
                    readable(&content),
                    if edited { " [edited]" } else { "" }
                )?;
                for (path, name) in attachments(&content) {
                    if let Some(zip) = zip.as_mut() {
                        let Some(path) = path else {
                            counts.missing += 1;
                            writeln!(transcript, "  {name} (attachment unavailable)")?;
                            continue;
                        };
                        let mut source = match std::fs::File::open(&path) {
                            Ok(file) => file,
                            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                                counts.missing += 1;
                                writeln!(transcript, "  {name} (attachment unavailable)")?;
                                continue;
                            }
                            Err(error) => return Err(error).context("An attachment could not be read; try exporting without attachments"),
                        };
                        ensure!(
                            source.metadata()?.is_file(),
                            "An attachment is not a regular file"
                        );
                        let entry = format!("media/{:06}-{}", counts.files + 1, safe_name(&name));
                        zip.start_file(
                            &entry,
                            SimpleFileOptions::default()
                                .large_file(true)
                                .compression_method(zip::CompressionMethod::Stored),
                        )?;
                        copy_cancelled(&mut source, zip, cancelled)?;
                        writeln!(transcript, "  {entry} (file attached)")?;
                        counts.files += 1;
                    } else {
                        writeln!(transcript, "  {name} (attachment omitted)")?;
                    }
                }
                counts.messages += 1;
                cursor = (at, order, rowid);
                // A page of large attachments takes long: by message, not by page.
                if found.is_some() && told.elapsed() >= REPORT_EVERY {
                    told = Instant::now();
                    report(Report::Progress(counts));
                }
            }
            if found.is_none() {
                report(Report::Progress(counts));
            }
        }
        if found.is_some() {
            report(Report::Progress(counts));
        }
        if let Some(mut zip) = zip.take() {
            transcript.as_file_mut().seek(SeekFrom::Start(0))?;
            zip.start_file(
                "_chat.txt",
                SimpleFileOptions::default()
                    .large_file(true)
                    .compression_method(zip::CompressionMethod::Deflated),
            )?;
            copy_cancelled(transcript.as_file_mut(), &mut zip, cancelled)?;
            check_cancelled(cancelled)?;
            zip.finish()?;
        }
        drop(zip);
        check_cancelled(cancelled)?;
        let file = bundle.unwrap_or(transcript);
        file.as_file().sync_all()?;
        check_cancelled(cancelled)?;
        file.persist(target).map_err(|error| error.error)?;
        Ok(counts)
    }
}

/// Stops export work when the account-owned cancellation flag has been set.
pub(crate) fn check_cancelled(cancelled: &AtomicBool) -> Result<()> {
    if cancelled.load(Ordering::Acquire) {
        return Err(refuse(ExportError::Cancelled, "Export cancelled"));
    }
    Ok(())
}

/// Copies in bounded chunks, checking cancellation before every read.
/// Read and write failures propagate so temporary output cannot be published as complete.
fn copy_cancelled(
    input: &mut impl Read,
    output: &mut impl Write,
    cancelled: &AtomicBool,
) -> Result<()> {
    let mut bytes = [0; 64 * 1024];
    loop {
        check_cancelled(cancelled)?;
        let read = input.read(&mut bytes)?;
        if read == 0 {
            return Ok(());
        }
        output.write_all(&bytes[..read])?;
    }
}

fn read_content(json: &str) -> Result<Content> {
    serde_json::from_str(json).map_err(|_| anyhow::anyhow!("An archived message could not be read"))
}

/// Keeps transcript headers on one line while leaving message bodies untouched.
fn one_line(text: &str) -> String {
    text.replace(['\r', '\n'], " ")
}

/// Builds a bounded filename component without separators, control characters or dot-only names.
/// The caller adds a numeric prefix to keep ZIP entries unique.
fn safe_name(name: &str) -> String {
    let name: String = name
        .chars()
        .take(100)
        .map(|c| {
            if c.is_control() || "<>:\"/\\|?*".contains(c) {
                '_'
            } else {
                c
            }
        })
        .collect();
    let name = name.trim_matches(['.', ' ']);
    if name.is_empty() {
        "attachment".into()
    } else {
        name.to_owned()
    }
}

/// Formats saved message content as readable text without exposing raw protocol fields.
fn readable(content: &Content) -> String {
    match content {
        Content::Document {
            file_name, caption, ..
        } => format!(
            "Document: {file_name}{}",
            caption
                .as_ref()
                .map(|caption| format!("\n{caption}"))
                .unwrap_or_default()
        ),
        Content::StickerPack { name, caption, .. } => format!(
            "Sticker pack: {name}{}",
            caption
                .as_ref()
                .map(|caption| format!("\n{caption}"))
                .unwrap_or_default()
        ),
        Content::Contact {
            display_name,
            vcard,
        } => format!("Contact: {display_name}\n{vcard}"),
        Content::Poll {
            question, options, ..
        } => format!(
            "Poll: {question}\n{}",
            options
                .iter()
                .map(|option| format!("  - {option}"))
                .collect::<Vec<_>>()
                .join("\n")
        ),
        Content::Location {
            latitude,
            longitude,
            name,
            address,
        } => format!(
            "Location: {}\n{}\nhttps://maps.google.com/?q={latitude},{longitude}",
            name.as_deref().unwrap_or(""),
            address.as_deref().unwrap_or("")
        ),
        Content::LiveLocation {
            latitude,
            longitude,
            ..
        } => format!(
            "Live location (last saved position): https://maps.google.com/?q={latitude},{longitude}"
        ),
        _ => content.full_summary(),
    }
}

/// A place for an attachment in a message.
struct Slot {
    /// None when it was not downloaded.
    path: Option<PathBuf>,
    name: String,
    /// As its sender gave it; 0 when they did not.
    size: u64,
}

/// Lists saved attachment slots and display names, including motion clips and carousel images.
/// Missing paths remain in the list so the transcript can report unavailable files.
fn attachments(content: &Content) -> Vec<(Option<PathBuf>, String)> {
    attachment_slots(content)
        .into_iter()
        .map(|slot| (slot.path, slot.name))
        .collect()
}

fn attachment_slots(content: &Content) -> Vec<Slot> {
    let mut files = Vec::new();
    if let Some(media) = content.media() {
        let name = match content {
            Content::Document { file_name, .. } => file_name.clone(),
            _ => media
                .path
                .as_ref()
                .and_then(|path| path.file_name())
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| "attachment".into()),
        };
        files.push(Slot {
            path: media.path.clone(),
            name,
            size: media.size,
        });
    }
    match content {
        Content::Image {
            motion: Some(motion),
            ..
        } => files.push(Slot {
            path: motion.path.clone(),
            name: "motion.mp4".into(),
            size: 0,
        }),
        Content::Interactive {
            card: Some(card), ..
        } => {
            for (index, card) in card.carousel.iter().enumerate() {
                if let Some(media) = &card.image {
                    files.push(Slot {
                        path: media.path.clone(),
                        name: format!("card-{}.jpg", index + 1),
                        size: media.size,
                    });
                }
            }
        }
        _ => {}
    }
    files
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive::tests::message;
    use crate::model::{Media, MediaState};

    const CHAT: &str = "fixture@s.whatsapp.net";

    /// Creates an isolated synthetic archive with one named chat for export tests.
    fn fixture() -> Archive {
        let archive = Archive::in_memory().unwrap();
        archive.ensure_chat(CHAT, "Synthetic chat").unwrap();
        archive
    }

    /// Builds a synthetic document row with an optional downloaded attachment.
    fn document(id: &str, path: Option<PathBuf>, name: &str) -> crate::model::Message {
        let mut row = message(CHAT, id, 100, false);
        row.content = Content::Document {
            media: Media {
                mime: "application/pdf".into(),
                size: 4,
                width: None,
                height: None,
                album: None,
                path,
                state: MediaState::Idle,
            },
            file_name: name.into(),
            caption: Some("Full document\ncaption".into()),
            pages: None,
        };
        row
    }

    /// Text export retains Unicode, multiline bodies and stable ordering across archive pages.
    #[test]
    fn text_export_crosses_page_boundaries_and_keeps_unicode_multiline_order() {
        let archive = fixture();
        for index in (0..270).rev() {
            let mut row = message(CHAT, &format!("row-{index}"), 100, false);
            row.sender_name = Some("Áda\nFixture".into());
            row.history_order = Some(index);
            row.content = Content::text(format!("line {index}\n第二行"));
            archive
                .insert_message(&row, Some(b"synthetic secret keys"))
                .unwrap();
        }
        archive.ensure_chat("other", "Other").unwrap();
        let mut other = message("other", "other", 100, true);
        other.content = Content::text("other account-shaped chat must stay out");
        archive.insert_message(&other, None).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("chat.txt");
        let counts = archive
            .export_chat(CHAT, &target, false, &AtomicBool::new(false), |_| {})
            .unwrap();
        assert_eq!(counts.messages, 270);
        let text = std::fs::read_to_string(target).unwrap();
        assert_eq!(text.matches("第二行").count(), 270);
        assert!(text.find("line 0\n").unwrap() < text.find("line 269\n").unwrap());
        assert!(text.contains("Áda Fixture"));
        assert!(!text.contains("synthetic secret keys"));
        assert!(!text.contains("must stay out"));
    }

    /// One person has one name all through the file, whatever each message
    /// brought along.
    #[test]
    fn senders_have_the_name_they_were_saved_under() {
        let archive = fixture();
        for (index, (sender, name)) in [
            ("1@s.whatsapp.net", None),
            ("1@s.whatsapp.net", Some("ada_94")),
            ("2@s.whatsapp.net", Some("grace")),
            ("2@s.whatsapp.net", None),
            ("3@s.whatsapp.net", None),
        ]
        .into_iter()
        .enumerate()
        {
            let mut row = message(CHAT, &format!("row-{index}"), 100 + index as i64, false);
            row.sender = sender.to_owned();
            row.sender_name = name.map(str::to_owned);
            archive.insert_message(&row, None).unwrap();
        }
        for (id, full_name, push_name) in [
            ("1@s.whatsapp.net", Some("Ada Lovelace"), Some("ada_94")),
            ("2@s.whatsapp.net", None, Some("grace")),
        ] {
            archive
                .upsert_contact(&crate::model::Contact {
                    id: id.to_owned(),
                    full_name: full_name.map(str::to_owned),
                    push_name: push_name.map(str::to_owned),
                    ..Default::default()
                })
                .unwrap();
        }
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("chat.txt");
        archive
            .export_chat(CHAT, &target, false, &AtomicBool::new(false), |_| {})
            .unwrap();
        let text = std::fs::read_to_string(target).unwrap();
        let count = |name: &str| text.matches(&format!(" - {name}: ")).count();
        assert_eq!(count("Ada Lovelace"), 2);
        assert_eq!(count("grace"), 2);
        assert_eq!(count("3"), 1);
    }

    /// ZIP export assigns distinct safe names and reports unavailable attachment slots.
    #[test]
    fn zip_keeps_duplicate_files_separate_and_reports_missing_files() {
        let archive = fixture();
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source.pdf");
        std::fs::write(&source, b"fixture bytes").unwrap();
        for id in ["first", "second"] {
            archive
                .insert_message(
                    &document(id, Some(source.clone()), "../../CON|fixture.pdf"),
                    None,
                )
                .unwrap();
        }
        archive
            .insert_message(&document("missing", None, "unavailable.pdf"), None)
            .unwrap();
        let mut once = message(CHAT, "once", 101, false);
        once.content = Content::PhoneOnly {
            view_once: true,
            live_location: false,
            once: None,
        };
        archive
            .insert_message(&once, Some(b"never export raw view-once keys"))
            .unwrap();
        let target = directory.path().join("chat.zip");
        let counts = archive
            .export_chat(CHAT, &target, true, &AtomicBool::new(false), |_| {})
            .unwrap();
        assert_eq!(
            counts,
            Counts {
                messages: 4,
                files: 2,
                missing: 1
            }
        );
        let mut zip = zip::ZipArchive::new(std::fs::File::open(target).unwrap()).unwrap();
        assert_eq!(zip.len(), 3);
        let mut names = Vec::new();
        for index in 0..zip.len() {
            let file = zip.by_index(index).unwrap();
            assert!(file.enclosed_name().is_some());
            names.push(file.name().unwrap().into_owned());
        }
        assert_ne!(names[0], names[1]);
        let mut text = String::new();
        zip.by_name("_chat.txt")
            .unwrap()
            .read_to_string(&mut text)
            .unwrap();
        assert!(text.contains("Full document\ncaption"));
        assert!(text.contains("attachment unavailable"));
        assert!(text.contains("View once"));
        assert!(!text.contains("never export raw"));
        let mut bytes = Vec::new();
        zip.by_name(&names[0])
            .unwrap()
            .read_to_end(&mut bytes)
            .unwrap();
        assert_eq!(bytes, b"fixture bytes");
    }

    /// Cancelled exports preserve the destination and remove their temporary files.
    #[test]
    fn cancellation_preserves_existing_output_and_removes_partial_files() {
        let archive = fixture();
        for index in 0..130 {
            archive
                .insert_message(&message(CHAT, &index.to_string(), 100 + index, true), None)
                .unwrap();
        }
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("existing.zip");
        std::fs::write(&target, b"original export").unwrap();
        let cancelled = AtomicBool::new(false);
        assert!(
            archive
                .export_chat(CHAT, &target, true, &cancelled, |_| cancelled
                    .store(true, Ordering::Release))
                .is_err()
        );
        assert_eq!(std::fs::read(&target).unwrap(), b"original export");
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    /// Privacy denial or invalid archived content prevents publishing partial output.
    #[test]
    fn locked_chats_and_unreadable_rows_cannot_publish_an_export() {
        let archive = fixture();
        archive
            .connection
            .execute("UPDATE chats SET locked = 1 WHERE id = ?1", [CHAT])
            .unwrap();
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("chat.txt");
        assert!(
            archive
                .export_chat(CHAT, &target, false, &AtomicBool::new(false), |_| {})
                .is_err()
        );
        assert!(!target.exists());
        archive
            .connection
            .execute("UPDATE chats SET locked = 0 WHERE id = ?1", [CHAT])
            .unwrap();
        archive
            .insert_message(&message(CHAT, "broken", 100, false), None)
            .unwrap();
        archive
            .connection
            .execute(
                r#"UPDATE messages SET content = '{"kind":"unrecognized"}' WHERE chat = ?1"#,
                [CHAT],
            )
            .unwrap();
        assert!(
            archive
                .export_chat(CHAT, &target, false, &AtomicBool::new(false), |_| {})
                .is_err()
        );
        assert!(!target.exists());
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
    }

    fn android(time_zone: &str) -> Style {
        Style::Android {
            time_zone: jiff::tz::TimeZone::get(time_zone).unwrap(),
        }
    }

    /// The export's file, and what it said on the way.
    fn android_export(archive: &Archive, media: bool) -> (Vec<u8>, Vec<Report>, Counts) {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("chat");
        let mut reports = Vec::new();
        let counts = archive
            .export_chat_with(
                CHAT,
                &target,
                media,
                &AtomicBool::new(false),
                &android("Asia/Kolkata"),
                &mut |report| reports.push(report),
            )
            .unwrap();
        (std::fs::read(&target).unwrap(), reports, counts)
    }

    fn transcript(zip: Vec<u8>) -> String {
        let mut text = String::new();
        zip::ZipArchive::new(std::io::Cursor::new(zip))
            .unwrap()
            .by_name("_chat.txt")
            .unwrap()
            .read_to_string(&mut text)
            .unwrap();
        text
    }

    #[test]
    fn android_export_writes_the_phone_zone_and_its_header_lines() {
        let archive = fixture();
        let mut row = message(CHAT, "one", 1_735_055_102, false);
        row.sender_name = Some("Ada".into());
        row.content = Content::text("hello");
        archive.insert_message(&row, None).unwrap();
        archive
            .insert_message(&document("gone", None, "unavailable.pdf"), None)
            .unwrap();
        let (text, _, _) = android_export(&archive, false);
        let text = String::from_utf8(text).unwrap();
        assert!(
            text.starts_with(
                "ZapFast chat export: Synthetic chat\n\
                 Times are in the phone's time zone, Asia/Kolkata.\n\
                 Only locally saved messages are included.\n\n"
            ),
            "a text export leaves every attachment out: {text}"
        );
        assert!(text.contains("24/12/2024, 21:15:02 - Ada: hello"), "{text}");
        let (zip, _, counts) = android_export(&archive, true);
        assert!(transcript(zip).contains(
            "included.\nSome attachments were not downloaded to this device and are not included.\n\n"
        ));
        assert_eq!(counts.missing, 1);
    }

    #[test]
    fn android_export_names_no_missing_line_without_gaps() {
        let archive = fixture();
        archive
            .insert_message(&message(CHAT, "one", 100, false), None)
            .unwrap();
        let (zip, _, _) = android_export(&archive, true);
        assert!(!transcript(zip).contains("Some attachments"));
    }

    /// Everything that holds a file, downloaded or not.
    fn with_attachments(archive: &Archive, directory: &Path) {
        let file = directory.join("saved");
        std::fs::write(&file, b"four").unwrap();
        let media = |path: Option<&Path>| Media {
            mime: "image/jpeg".into(),
            size: 4,
            width: None,
            height: None,
            album: None,
            path: path.map(Path::to_owned),
            state: MediaState::Idle,
        };
        archive
            .insert_message(&document("there", Some(file.clone()), "a.pdf"), None)
            .unwrap();
        archive
            .insert_message(&document("away", None, "b.pdf"), None)
            .unwrap();
        let mut photo = message(CHAT, "photo", 101, false);
        photo.content = Content::Image {
            media: media(Some(&file)),
            caption: None,
            motion: Some(crate::model::Motion {
                path: Some(file.clone()),
                state: MediaState::Idle,
            }),
        };
        archive.insert_message(&photo, None).unwrap();
        let card = |path| crate::model::InteractiveCard {
            image: Some(media(path)),
            ..Default::default()
        };
        let mut cards = message(CHAT, "cards", 102, false);
        cards.content = Content::Interactive {
            text: String::new(),
            card: Some(Box::new(crate::model::InteractiveCard {
                carousel: vec![card(Some(&file)), card(None)],
                ..card(Some(&file))
            })),
        };
        archive.insert_message(&cards, None).unwrap();
    }

    /// The count, the first report and what is written agree.
    #[test]
    fn counts_match_what_the_writer_finds() {
        let archive = fixture();
        let directory = tempfile::tempdir().unwrap();
        with_attachments(&archive, directory.path());
        let found = archive.count_export(CHAT, &AtomicBool::new(false)).unwrap();
        // A motion photo's clip has no size of its own.
        let expected = ExportCounts {
            messages: 4,
            files: 5,
            bytes: 16,
            missing: 2,
        };
        assert_eq!(found, expected);
        let (_, reports, counts) = android_export(&archive, true);
        assert_eq!(reports.first(), Some(&Report::Started(expected)));
        assert_eq!(reports.last(), Some(&Report::Progress(counts)));
        assert_eq!(
            counts,
            Counts {
                messages: 4,
                files: 5,
                missing: 2
            }
        );
    }

    /// Downloaded once, and gone from the cache since: only the writer finds out.
    #[test]
    fn a_downloaded_file_that_is_gone_is_missing_in_the_export_alone() {
        let archive = fixture();
        let gone = std::env::temp_dir().join("zapfast-export-gone.pdf");
        archive
            .insert_message(&document("gone", Some(gone), "gone.pdf"), None)
            .unwrap();
        let (zip, reports, counts) = android_export(&archive, true);
        assert!(matches!(
            reports.first(),
            Some(Report::Started(found)) if (found.files, found.missing) == (1, 0)
        ));
        assert_eq!((counts.files, counts.missing), (0, 1));
        let text = transcript(zip);
        assert_eq!(text.matches("(attachment unavailable)").count(), 1);
        assert!(!text.contains("Some attachments were"));
    }

    #[test]
    fn android_progress_is_reported_at_most_ten_times_a_second() {
        let archive = fixture();
        for index in 0..1000 {
            archive
                .insert_message(&message(CHAT, &index.to_string(), 100 + index, true), None)
                .unwrap();
        }
        let started = Instant::now();
        let (_, reports, _) = android_export(&archive, false);
        let tenths = started.elapsed().as_millis() / 100;
        // Besides those: what there is at the start, and the last word.
        assert!(reports.len() as u128 <= tenths + 2, "{}", reports.len());
    }

    #[test]
    fn classify_finds_out_of_space_in_io_zip_and_persist_errors() {
        let full = || std::io::Error::from_raw_os_error(28);
        let kind = || std::io::Error::from(std::io::ErrorKind::StorageFull);
        for error in [
            anyhow::Error::from(kind()),
            anyhow::Error::from(zip::result::ZipError::Io(kind())),
            anyhow::Error::from(kind()).context("An attachment could not be read"),
        ] {
            assert_eq!(classify(&error), ExportError::OutOfSpace, "{error:?}");
        }
        // The system's number is Unix's.
        #[cfg(unix)]
        assert_eq!(classify(&full().into()), ExportError::OutOfSpace);
        let _ = full;
        assert_eq!(
            classify(&std::io::Error::other("broken").into()),
            ExportError::Other("broken".into())
        );
    }

    #[test]
    fn classify_reads_the_writers_refusals() {
        let archive = fixture();
        let directory = tempfile::tempdir().unwrap();
        let why = |chat: &str, cancelled: bool| {
            let error = archive
                .export_chat_with(
                    chat,
                    &directory.path().join("chat.txt"),
                    false,
                    &AtomicBool::new(cancelled),
                    &android("UTC"),
                    &mut |_| {},
                )
                .unwrap_err();
            (classify(&error), error.to_string())
        };
        archive
            .insert_message(&message(CHAT, "one", 100, false), None)
            .unwrap();
        assert_eq!(
            why("absent", false),
            (
                ExportError::ChatGone,
                "This chat is no longer available".to_owned()
            )
        );
        assert_eq!(why(CHAT, true).0, ExportError::Cancelled);
        archive.set_locked(CHAT, true).unwrap();
        assert_eq!(
            why(CHAT, false),
            (
                ExportError::ChatLocked,
                "Locked chats cannot be exported".to_owned()
            )
        );
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
    }

    /// The desktop does not read the mark (spec 043, question 1).
    #[test]
    fn a_limited_chat_still_exports_on_desktop() {
        let archive = fixture();
        archive.set_limited_live(CHAT, true, 1).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("chat.txt");
        archive
            .export_chat(CHAT, &target, false, &AtomicBool::new(false), |_| {})
            .unwrap();
        assert!(target.exists());
    }

    /// The export reader fails closed without a valid key and cannot create or modify an archive.
    #[test]
    fn export_reader_requires_the_key_and_never_creates_or_writes_an_archive() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("archive.db");
        let key = [42; 32];
        let archive = Archive::open_with_key(&path, &key).unwrap();
        archive.ensure_chat(CHAT, "Synthetic").unwrap();
        let reader = super::super::encryption::read_only(&path, &key).unwrap();
        assert!(reader.execute("DELETE FROM chats", []).is_err());
        assert!(super::super::encryption::read_only(&path, &[1; 32]).is_err());
        let absent = directory.path().join("absent.db");
        assert!(super::super::encryption::read_only(&absent, &key).is_err());
        assert!(!absent.exists());
        assert!(archive.chat(CHAT).unwrap().is_some());
    }
}
