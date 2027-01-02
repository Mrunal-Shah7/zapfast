//! Account-owned export lifetime; file work uses its own read-only archive connection.
use super::*;
use crate::archive::chat_export::{Counts, Report, Style, classify};
use crate::backend::{ExportDone, ExportUpdate};
use anyhow::Context;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Default)]
pub(super) struct State {
    pub allowed: bool,
    job: Option<Job>,
    /// An export that the Android app started. Never beside [`State::job`].
    android: Option<AndroidJob>,
}

struct AndroidJob {
    request: u64,
    chat: ChatId,
    stop: Arc<Stop>,
    task: tokio::task::JoinHandle<()>,
}

/// Ends an export, and says why: the first reason counts.
#[derive(Default)]
struct Stop {
    cancelled: AtomicBool,
    reason: OnceLock<ExportError>,
}

impl Stop {
    fn now(&self, reason: ExportError) {
        let _ = self.reason.set(reason);
        self.cancelled.store(true, Ordering::Release);
    }

    /// `None` while it may go on.
    fn reason(&self) -> Option<ExportError> {
        self.cancelled
            .load(Ordering::Acquire)
            .then(|| self.reason.get().cloned().unwrap_or(ExportError::Cancelled))
    }
}

struct Job {
    request: u64,
    chat: ChatId,
    cancelled: Arc<AtomicBool>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for State {
    fn drop(&mut self) {
        if let Some(job) = &self.job {
            job.cancelled.store(true, Ordering::Release);
        }
        if let Some(job) = &self.android {
            job.stop.now(ExportError::Cancelled);
        }
    }
}

/// Exports that the Android app starts. It names the file, and the export goes
/// into its folder for them; the desktop asks for a place instead.
impl Worker {
    /// Why `chat` cannot be exported now.
    fn export_obstacle(&self, chat: &str) -> Option<ExportError> {
        if !self.chat_export.allowed {
            return Some(ExportError::AppLocked);
        }
        if !self.privacy_ready {
            return Some(ExportError::NotReady);
        }
        match self.archive.chat(chat) {
            Err(error) => Some(ExportError::Other(error.to_string())),
            Ok(None) => Some(ExportError::ChatGone),
            Ok(Some(chat)) if chat.is_channel() || chat.id == "status@broadcast" => {
                Some(ExportError::Other("Not a chat".into()))
            }
            Ok(Some(chat)) if chat.locked => Some(ExportError::ChatLocked),
            Ok(Some(chat)) if chat.limited => Some(ExportError::ChatLimited),
            Ok(Some(_)) => None,
        }
    }

    pub(super) fn count_chat_export(&self, request: u64, chat: &str) {
        let chat = self.canonical_str(chat);
        if let Some(reason) = self.export_obstacle(&chat) {
            self.emit(Event::ChatExportCounts {
                request,
                result: Err(reason),
            });
            return;
        }
        let archive = self.dirs.archive_db();
        let commands = self.commands.clone();
        tokio::task::spawn_blocking(move || {
            let result = Archive::export_reader(&archive)
                .and_then(|reader| reader.count_export(&chat, &AtomicBool::new(false)))
                .map_err(|error| classify(&error));
            let _ = commands.send(Command::ChatExportCounted { request, result });
        });
    }

    /// The last start wins, also when it is refused.
    pub(super) async fn start_android_export(
        &mut self,
        request: u64,
        chat: &str,
        include_media: bool,
        file_name: String,
        time_zone: &str,
    ) {
        self.stop_chat_export().await;
        self.stop_android_export(ExportError::Replaced).await;
        let chat = self.canonical_str(chat);
        let refused = |reason| Event::ChatExportUpdate {
            request,
            update: ExportUpdate::Finished(Err(reason)),
        };
        if let Some(reason) = self.export_obstacle(&chat) {
            self.emit(refused(reason));
            return;
        }
        let Some(folder) = self
            .dirs
            .export
            .clone()
            .filter(|_| is_plain_name(&file_name))
        else {
            self.emit(refused(ExportError::Other(
                "No place for the export".into(),
            )));
            return;
        };
        let Ok(time_zone) = jiff::tz::TimeZone::get(time_zone) else {
            self.emit(refused(ExportError::Other("Unknown time zone".into())));
            return;
        };
        let folder = folder.join(request.to_string());
        let archive = self.dirs.archive_db();
        let commands = self.commands.clone();
        let stop = Arc::new(Stop::default());
        let task = tokio::task::spawn_blocking({
            let (chat, stop) = (chat.clone(), stop.clone());
            move || {
                let tell = |update| {
                    let _ = commands.send(Command::AndroidExportUpdate { request, update });
                };
                let target = folder.join(file_name);
                let result = (|| -> anyhow::Result<ExportDone> {
                    crate::archive::chat_export::check_cancelled(&stop.cancelled)?;
                    std::fs::create_dir_all(&folder)?;
                    let counts = Archive::export_reader(&archive)?.export_chat_with(
                        &chat,
                        &target,
                        include_media,
                        &stop.cancelled,
                        &Style::Android { time_zone },
                        &mut |report| {
                            tell(match report {
                                Report::Started(counts) => ExportUpdate::Started(counts),
                                Report::Progress(counts) => ExportUpdate::Progress(counts),
                            });
                        },
                    )?;
                    Ok(ExportDone {
                        bytes: std::fs::metadata(&target)?.len(),
                        path: target.clone(),
                        counts,
                    })
                })();
                let result = match stop.reason() {
                    Some(reason) => Err(reason),
                    None => result.map_err(|error| classify(&error)),
                };
                if result.is_err() {
                    // Nothing else is in it: each export has a folder of its own.
                    let _ = std::fs::remove_dir_all(&folder);
                }
                tell(ExportUpdate::Finished(result));
            }
        });
        self.chat_export.android = Some(AndroidJob {
            request,
            chat,
            stop,
            task,
        });
    }

    /// As [`Worker::stop_chat_export`], for the app's export.
    pub(super) async fn stop_android_export(&mut self, reason: ExportError) {
        let Some(mut job) = self.chat_export.android.take() else {
            return;
        };
        job.stop.now(reason.clone());
        let reason = match tokio::time::timeout(Duration::from_secs(1), &mut job.task).await {
            Ok(Ok(())) => job.stop.reason().unwrap_or(reason),
            Ok(Err(_)) => ExportError::Other("The export stopped unexpectedly".into()),
            Err(_) => {
                job.task.abort();
                reason
            }
        };
        self.emit(Event::ChatExportUpdate {
            request: job.request,
            update: ExportUpdate::Finished(Err(reason)),
        });
    }

    /// Ends the app's export of that chat, which says so itself.
    pub(super) fn cancel_android_export_for(&self, chat: &str, reason: ExportError) {
        if let Some(job) = &self.chat_export.android
            && job.chat == chat
        {
            job.stop.now(reason);
        }
    }

    /// Passes on what the current export says; an older one has had its end.
    pub(super) fn android_export_update(&mut self, request: u64, update: ExportUpdate) {
        if self
            .chat_export
            .android
            .as_ref()
            .is_none_or(|job| job.request != request)
        {
            return;
        }
        if matches!(update, ExportUpdate::Finished(_)) {
            self.chat_export.android = None;
        }
        self.emit(Event::ChatExportUpdate { request, update });
    }
}

/// A file's name, and nothing that leads to another folder.
fn is_plain_name(name: &str) -> bool {
    !matches!(name, "" | "." | "..") && name.len() <= 255 && !name.contains(['/', '\\', '\0'])
}

impl Worker {
    /// Cancels the current job and bounds the wait for blocked storage to one second.
    /// A running blocking task retains its cancellation flag and temporary-file cleanup.
    pub(super) async fn stop_chat_export(&mut self) {
        if let Some(job) = self.chat_export.job.take() {
            job.cancelled.store(true, Ordering::Release);
            let result = if let Some(mut task) = job.task {
                match tokio::time::timeout(Duration::from_secs(1), &mut task).await {
                    Ok(Ok(())) => Ok(None),
                    Ok(Err(_)) => Err("The export stopped unexpectedly".into()),
                    Err(_) => {
                        // Queued blocking tasks can be aborted; running ones retain their
                        // cancellation flag and temporary-file cleanup until I/O returns.
                        task.abort();
                        Err(
                            "Export cancellation is pending while storage finishes responding"
                                .into(),
                        )
                    }
                }
            } else {
                Ok(None)
            };
            self.emit(Event::ChatExportFinished {
                request: job.request,
                result,
            });
        }
    }

    /// Marks only the named chat's active export for cancellation without blocking the worker.
    pub(super) fn cancel_chat_export_for(&self, chat: &str) {
        if let Some(job) = &self.chat_export.job
            && job.chat == chat
        {
            job.cancelled.store(true, Ordering::Release);
        }
    }

    /// Checks account and chat permissions before starting an account-owned native save picker.
    #[cfg(feature = "desktop")]
    pub(super) async fn begin_chat_export(
        &mut self,
        request: u64,
        chat: ChatId,
        include_media: bool,
    ) {
        self.stop_chat_export().await;
        self.stop_android_export(ExportError::Replaced).await;
        let chat = self.canonical_str(&chat);
        if !self.chat_export.allowed
            || !self.privacy_ready
            || !self
                .archive
                .chat(&chat)
                .ok()
                .flatten()
                .is_some_and(|chat| !chat.locked)
        {
            self.emit(Event::ChatExportFinished {
                request,
                result: Err("This chat is not available for export".into()),
            });
            return;
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        self.chat_export.job = Some(Job {
            request,
            chat,
            cancelled,
            task: None,
        });
        let commands = self.commands.clone();
        tokio::task::spawn_blocking(move || {
            let extension = if include_media { "zip" } else { "txt" };
            let target = rfd::FileDialog::new()
                .set_title("Export chat")
                .set_file_name(format!("Chat export.{extension}"))
                .add_filter(
                    if include_media {
                        "Chat with attachments"
                    } else {
                        "Text file"
                    },
                    &[extension],
                )
                .save_file();
            let _ = commands.send(Command::ChatExportTarget {
                request,
                include_media,
                target,
            });
        });
    }

    /// Accepts only the current picker result, rechecks permissions and starts a read-only export.
    /// Cancellation clears the job before inspecting the destination or opening the archive.
    pub(super) fn chat_export_target(
        &mut self,
        request: u64,
        include_media: bool,
        target: Option<PathBuf>,
    ) {
        let Some(job) = self
            .chat_export
            .job
            .as_mut()
            .filter(|job| job.request == request)
        else {
            return;
        };
        if job.task.is_some() {
            return;
        }
        if job.cancelled.load(Ordering::Acquire) {
            self.chat_export.job = None;
            self.emit(Event::ChatExportFinished {
                request,
                result: Ok(None),
            });
            return;
        }
        let Some(target) = target else {
            self.chat_export.job = None;
            self.emit(Event::ChatExportFinished {
                request,
                result: Ok(None),
            });
            return;
        };
        if !self.chat_export.allowed || !self.privacy_ready {
            self.chat_export.job = None;
            self.emit(Event::ChatExportFinished {
                request,
                result: Err("Export cancelled".into()),
            });
            return;
        }
        let archive = self.dirs.archive_db();
        let roots = [self.dirs.state.clone(), self.dirs.cache.clone()];
        let commands = self.commands.clone();
        let chat = job.chat.clone();
        let cancelled = job.cancelled.clone();
        job.task = Some(tokio::task::spawn_blocking(move || {
            let result = (|| -> anyhow::Result<_> {
                crate::archive::chat_export::check_cancelled(&cancelled)?;
                let parent = target
                    .parent()
                    .context("Choose an export folder")?
                    .canonicalize()?;
                for root in &roots {
                    let root = root.parent().and_then(Path::parent).unwrap_or(root);
                    if let Ok(root) = root.canonicalize() {
                        anyhow::ensure!(
                            !parent.starts_with(root),
                            "Choose a folder outside ZapFast's application data"
                        );
                    }
                }
                crate::archive::chat_export::check_cancelled(&cancelled)?;
                let reader = Archive::export_reader(&archive)?;
                crate::archive::chat_export::check_cancelled(&cancelled)?;
                reader.export_chat(&chat, &target, include_media, &cancelled, |counts| {
                    let _ = commands.send(Command::ChatExportProgress { request, counts });
                })
            })();
            let result = if cancelled.load(Ordering::Acquire) {
                Ok(None)
            } else {
                result
                    .map(|counts| Some((target, counts)))
                    .map_err(|error| error.to_string())
            };
            let _ = commands.send(Command::ChatExportFinished { request, result });
        }));
    }

    /// Forwards progress only while the originating request is still current.
    pub(super) fn chat_export_progress(&self, request: u64, counts: Counts) {
        if self
            .chat_export
            .job
            .as_ref()
            .is_some_and(|job| job.request == request)
        {
            self.emit(Event::ChatExportProgress { request, counts });
        }
    }

    /// Clears and reports only the current job, ignoring results from superseded requests.
    pub(super) fn chat_export_finished(
        &mut self,
        request: u64,
        result: Result<Option<(PathBuf, Counts)>, String>,
    ) {
        if self
            .chat_export
            .job
            .as_ref()
            .is_some_and(|job| job.request == request)
        {
            self.chat_export.job = None;
            self.emit(Event::ChatExportFinished { request, result });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::receipt_tests;
    use super::*;

    /// A cancelled picker result clears busy state without opening the archive or destination.
    #[test]
    fn a_cancelled_picker_result_finishes_without_opening_the_archive_or_target() {
        let (mut worker, events, _, _) = receipt_tests::worker();
        worker.chat_export.job = Some(Job {
            request: 7,
            chat: "fixture".into(),
            cancelled: Arc::new(AtomicBool::new(false)),
            task: None,
        });
        worker.cancel_chat_export_for("fixture");
        worker.chat_export_target(7, true, Some(PathBuf::from("not-opened.zip")));
        assert!(worker.chat_export.job.is_none());
        assert!(matches!(
            events.try_recv().unwrap(),
            Event::ChatExportFinished {
                request: 7,
                result: Ok(None)
            }
        ));
        worker.chat_export_target(7, true, None);
        assert!(events.try_recv().is_err(), "a late duplicate stays stale");
    }

    /// Archive setup errors return through the blocking task instead of the account worker.
    #[tokio::test]
    async fn unavailable_export_archive_reports_through_the_background_task() {
        let (mut worker, events, mut commands, _) = receipt_tests::worker();
        let directory = tempfile::tempdir().unwrap();
        worker.dirs =
            crate::paths::AppDirs::under(&directory.path().join("app")).account(&worker.dirs.id);
        worker.chat_export.allowed = true;
        worker.chat_export.job = Some(Job {
            request: 9,
            chat: "fixture".into(),
            cancelled: Arc::new(AtomicBool::new(false)),
            task: None,
        });
        let target = directory.path().join("export.txt");
        worker.chat_export_target(9, false, Some(target.clone()));
        assert!(worker.chat_export.job.as_ref().unwrap().task.is_some());
        assert!(events.try_recv().is_err());
        let command = tokio::time::timeout(Duration::from_secs(3), commands.recv())
            .await
            .unwrap()
            .unwrap();
        let Command::ChatExportFinished { request, result } = command else {
            panic!("expected the background export result");
        };
        assert_eq!(request, 9);
        assert_eq!(result.as_ref().unwrap_err(), "The archive is unavailable");
        worker.chat_export_finished(request, result);
        assert!(worker.chat_export.job.is_none());
        assert!(matches!(
            events.try_recv().unwrap(),
            Event::ChatExportFinished {
                request: 9,
                result: Err(_)
            }
        ));
        assert!(!worker.dirs.archive_db().exists());
        assert!(!target.exists());
    }

    /// A stalled blocking writer cannot make cancellation wait indefinitely.
    #[tokio::test]
    async fn cancellation_does_not_wait_forever_for_blocking_storage() {
        let (mut worker, events, _, _) = receipt_tests::worker();
        let cancelled = Arc::new(AtomicBool::new(false));
        let flag = cancelled.clone();
        let (release, blocked) = std::sync::mpsc::channel();
        struct Release(std::sync::mpsc::Sender<()>);
        impl Drop for Release {
            fn drop(&mut self) {
                let _ = self.0.send(());
            }
        }
        let release = Release(release);
        let (started, ready) = tokio::sync::oneshot::channel();
        let (finished, done) = tokio::sync::oneshot::channel();
        let task = tokio::task::spawn_blocking(move || {
            let _ = started.send(());
            let _ = blocked.recv();
            let _ = finished.send(flag.load(Ordering::Acquire));
        });
        ready.await.unwrap();
        worker.chat_export.job = Some(Job {
            request: 8,
            chat: "fixture".into(),
            cancelled: cancelled.clone(),
            task: Some(task),
        });
        tokio::time::timeout(Duration::from_secs(3), worker.stop_chat_export())
            .await
            .unwrap();
        assert!(cancelled.load(Ordering::Acquire));
        assert!(worker.chat_export.job.is_none());
        assert!(matches!(
            events.try_recv().unwrap(),
            Event::ChatExportFinished {
                request: 8,
                result: Err(_)
            }
        ));
        drop(release);
        assert!(
            tokio::time::timeout(Duration::from_secs(3), done)
                .await
                .unwrap()
                .unwrap()
        );
    }

    const CHAT: &str = "15550001@s.whatsapp.net";

    type Fixture = (
        Worker,
        std::sync::mpsc::Receiver<Event>,
        mpsc::UnboundedReceiver<Command>,
        tempfile::TempDir,
    );

    /// A worker that may export, with one chat in an archive on the disk.
    fn exporter() -> Fixture {
        let (mut worker, events, commands, _) = receipt_tests::worker();
        let directory = tempfile::tempdir().unwrap();
        worker.dirs =
            crate::paths::AppDirs::under(&directory.path().join("app")).account(&worker.dirs.id);
        worker.dirs.ensure().unwrap();
        worker.dirs.export = Some(directory.path().join("export"));
        let archive = worker.dirs.archive_db();
        crate::archive::TEST_KEYS
            .lock()
            .unwrap()
            .insert(archive.clone(), [9; 32]);
        worker.archive = Archive::open(&archive).unwrap();
        worker.chat_export.allowed = true;
        worker.archive.ensure_chat(CHAT, "Synthetic").unwrap();
        for index in 0..3 {
            worker
                .archive
                .insert_message(
                    &crate::archive::tests::message(CHAT, &index.to_string(), 100 + index, true),
                    None,
                )
                .unwrap();
        }
        (worker, events, commands, directory)
    }

    async fn start(worker: &mut Worker, request: u64, chat: &str, name: &str) {
        worker
            .start_android_export(request, chat, false, name.into(), "UTC")
            .await;
    }

    /// The ends told so far.
    fn ends(events: &std::sync::mpsc::Receiver<Event>) -> Vec<(u64, Result<PathBuf, ExportError>)> {
        events
            .try_iter()
            .filter_map(|event| match event {
                Event::ChatExportUpdate {
                    request,
                    update: ExportUpdate::Finished(result),
                } => Some((request, result.map(|done| done.path))),
                _ => None,
            })
            .collect()
    }

    /// Hands the worker what its exports send back, until `request` has ended.
    async fn run(
        worker: &mut Worker,
        commands: &mut mpsc::UnboundedReceiver<Command>,
        request: u64,
    ) {
        loop {
            let command = tokio::time::timeout(Duration::from_secs(10), commands.recv())
                .await
                .expect("the export ends")
                .unwrap();
            if let Command::AndroidExportUpdate {
                request: of,
                update,
            } = command
            {
                let over = of == request && matches!(update, ExportUpdate::Finished(_));
                worker.android_export_update(of, update);
                if over {
                    return;
                }
            }
        }
    }

    /// An export that goes on until it is stopped.
    fn endless(worker: &mut Worker, request: u64) -> Arc<Stop> {
        let stop = Arc::new(Stop::default());
        let task = tokio::task::spawn_blocking({
            let stop = stop.clone();
            move || {
                while stop.reason().is_none() {
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
        });
        worker.chat_export.android = Some(AndroidJob {
            request,
            chat: CHAT.into(),
            stop: stop.clone(),
            task,
        });
        stop
    }

    #[tokio::test]
    async fn android_export_writes_into_its_own_numbered_folder_and_reports_its_size() {
        let (mut worker, events, mut commands, directory) = exporter();
        start(&mut worker, 7, CHAT, "ZapFast chat with Wait... what.txt").await;
        run(&mut worker, &mut commands, 7).await;
        let path = directory
            .path()
            .join("export/7")
            .join("ZapFast chat with Wait... what.txt");
        let updates = events
            .try_iter()
            .filter_map(|event| match event {
                Event::ChatExportUpdate { request: 7, update } => Some(update),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert!(
            matches!(updates.first(), Some(ExportUpdate::Started(counts)) if counts.messages == 3)
        );
        let Some(ExportUpdate::Finished(Ok(done))) = updates.last() else {
            panic!("no file: {updates:?}");
        };
        assert_eq!(done.path, path);
        assert_eq!(done.bytes, std::fs::metadata(&path).unwrap().len());
        assert_eq!(done.counts.messages, 3);
        assert!(worker.chat_export.android.is_none());
    }

    #[tokio::test]
    async fn names_with_a_path_in_them_are_refused() {
        let (mut worker, events, _commands, directory) = exporter();
        let long = "x".repeat(256);
        for name in [
            "", ".", "..", "a/b.txt", "../b.txt", "a\\b.txt", "a\0b", &long,
        ] {
            start(&mut worker, 1, CHAT, name).await;
            assert!(
                matches!(ends(&events)[..], [(1, Err(ExportError::Other(_)))]),
                "{name}"
            );
        }
        worker
            .start_android_export(2, CHAT, false, "a.txt".into(), "Nowhere/Else")
            .await;
        assert!(matches!(
            ends(&events)[..],
            [(2, Err(ExportError::Other(_)))]
        ));
        assert!(!directory.path().join("export").exists());
    }

    #[tokio::test]
    async fn count_and_start_refuse_what_is_not_to_be_exported() {
        let (mut worker, events, _commands, _directory) = exporter();
        let channel = "1@newsletter";
        worker.archive.ensure_chat(channel, "Channel").unwrap();
        type Set = fn(&mut Worker);
        let cases: [(&str, ExportError, Set); 6] = [
            (channel, ExportError::Other("Not a chat".into()), |_| {}),
            ("15550009@s.whatsapp.net", ExportError::ChatGone, |_| {}),
            (CHAT, ExportError::ChatLimited, |worker| {
                worker.archive.set_limited_live(CHAT, true, 1).unwrap();
            }),
            (CHAT, ExportError::ChatLocked, |worker| {
                worker.archive.set_locked(CHAT, true).unwrap();
            }),
            (CHAT, ExportError::NotReady, |worker| {
                worker.privacy_ready = false;
            }),
            (CHAT, ExportError::AppLocked, |worker| {
                worker.chat_export.allowed = false;
            }),
        ];
        for (chat, reason, set) in cases {
            set(&mut worker);
            worker.count_chat_export(4, chat);
            let counted = events.try_iter().find_map(|event| match event {
                Event::ChatExportCounts { request: 4, result } => Some(result),
                _ => None,
            });
            assert_eq!(counted, Some(Err(reason.clone())));
            start(&mut worker, 5, chat, "a.txt").await;
            assert_eq!(ends(&events), [(5, Err(reason))]);
        }
    }

    #[tokio::test]
    async fn a_count_answers_with_what_there_is() {
        let (worker, _events, mut commands, _directory) = exporter();
        worker.count_chat_export(4, CHAT);
        let Some(Command::ChatExportCounted { request, result }) = commands.recv().await else {
            panic!("no count");
        };
        assert_eq!((request, result.unwrap().messages), (4, 3));
    }

    #[tokio::test]
    async fn a_new_start_replaces_the_running_export() {
        let (mut worker, events, mut commands, _directory) = exporter();
        endless(&mut worker, 1);
        start(&mut worker, 2, CHAT, "a.txt").await;
        assert_eq!(ends(&events), [(1, Err(ExportError::Replaced))]);
        run(&mut worker, &mut commands, 2).await;
        assert!(matches!(ends(&events)[..], [(2, Ok(_))]));

        // The desktop's goes the same way.
        worker.chat_export.job = Some(Job {
            request: 3,
            chat: CHAT.into(),
            cancelled: Arc::default(),
            task: None,
        });
        start(&mut worker, 4, CHAT, "a.txt").await;
        assert!(worker.chat_export.job.is_none());
        #[cfg(feature = "desktop")]
        {
            worker.chat_export.allowed = false;
            worker.begin_chat_export(5, CHAT.into(), false).await;
            assert!(worker.chat_export.android.is_none());
        }
    }

    #[tokio::test]
    async fn a_refused_start_still_stops_the_running_export() {
        let (mut worker, events, _commands, _directory) = exporter();
        endless(&mut worker, 1);
        start(&mut worker, 2, "15550009@s.whatsapp.net", "a.txt").await;
        assert_eq!(
            ends(&events),
            [
                (1, Err(ExportError::Replaced)),
                (2, Err(ExportError::ChatGone))
            ]
        );
    }

    #[tokio::test]
    async fn each_cancel_site_finishes_with_its_reason() {
        for (command, reason) in [
            (Command::CancelChatExport, ExportError::Cancelled),
            (Command::SetChatExportAllowed(false), ExportError::AppLocked),
        ] {
            let (mut worker, events, _commands, _directory) = exporter();
            endless(&mut worker, 1);
            worker.handle_command(command).await;
            assert_eq!(ends(&events), [(1, Err(reason))]);
        }
        // These only tell the export, which then ends by itself.
        type Site = fn(&mut Worker);
        let sites: [(Site, ExportError); 5] = [
            (
                |worker| {
                    worker.archive.set_locked(CHAT, true).unwrap();
                    worker.emit_chat(CHAT);
                },
                ExportError::ChatLocked,
            ),
            (
                |worker| worker.apply_limited(CHAT, true, limit_sharing::Source::Live),
                ExportError::ChatLimited,
            ),
            (
                |worker| worker.remove_chat(CHAT, i64::MAX, false),
                ExportError::ChatGone,
            ),
            // Its newest message stays, and so does the chat.
            (
                |worker| worker.remove_chat(CHAT, 101, false),
                ExportError::Cancelled,
            ),
            (
                |worker| {
                    worker.empty_chat(CHAT, i64::MAX, false);
                },
                ExportError::Cancelled,
            ),
        ];
        for (site, reason) in sites {
            let (mut worker, _events, _commands, _directory) = exporter();
            let stop = endless(&mut worker, 1);
            site(&mut worker);
            assert_eq!(stop.reason(), Some(reason));
        }
        let (mut worker, _events, _commands, _directory) = exporter();
        let stop = endless(&mut worker, 1);
        drop(worker);
        assert_eq!(stop.reason(), Some(ExportError::Cancelled));
    }

    #[tokio::test]
    async fn an_export_that_panics_or_does_not_answer_still_ends() {
        let (mut worker, events, _commands, _directory) = exporter();
        worker.chat_export.android = Some(AndroidJob {
            request: 1,
            chat: CHAT.into(),
            stop: Arc::default(),
            task: tokio::task::spawn_blocking(|| panic!("an export's own")),
        });
        worker.stop_android_export(ExportError::Cancelled).await;
        assert!(matches!(
            ends(&events)[..],
            [(1, Err(ExportError::Other(_)))]
        ));
        worker.chat_export.android = Some(AndroidJob {
            request: 2,
            chat: CHAT.into(),
            stop: Arc::default(),
            task: tokio::task::spawn_blocking(|| std::thread::sleep(Duration::from_secs(2))),
        });
        worker.stop_android_export(ExportError::AppLocked).await;
        assert_eq!(ends(&events), [(2, Err(ExportError::AppLocked))]);
    }

    /// A stopped export leaves nothing, and its late words change nothing.
    #[tokio::test]
    async fn a_cancelled_export_leaves_no_file() {
        let (mut worker, events, mut commands, directory) = exporter();
        // Long enough to be still under way when it is stopped.
        let words = "words ".repeat(50_000);
        for index in 0..200 {
            let mut row =
                crate::archive::tests::message(CHAT, &format!("long-{index}"), 200 + index, true);
            row.content = crate::model::Content::text(words.clone());
            worker.archive.insert_message(&row, None).unwrap();
        }
        start(&mut worker, 1, CHAT, "a.txt").await;
        loop {
            let begun = commands.recv().await.unwrap();
            if let Command::AndroidExportUpdate {
                update: ExportUpdate::Started(_),
                ..
            } = begun
            {
                break;
            }
        }
        worker.cancel_android_export_for("another", ExportError::ChatGone);
        worker.stop_android_export(ExportError::Cancelled).await;
        assert_eq!(ends(&events), [(1, Err(ExportError::Cancelled))]);
        while let Ok(command) = commands.try_recv() {
            if let Command::AndroidExportUpdate { request, update } = command {
                worker.android_export_update(request, update);
            }
        }
        assert!(events.try_recv().is_err());
        let left = std::fs::read_dir(directory.path().join("export")).unwrap();
        assert_eq!(left.count(), 0);
    }

    /// Denied exports never open a picker; stale results cannot replace a newer job.
    #[tokio::test]
    #[cfg(feature = "desktop")]
    async fn withheld_exports_never_open_a_picker_and_stale_callbacks_leave_new_work_alone() {
        let (mut worker, events, _, _) = receipt_tests::worker();
        worker.begin_chat_export(1, "fixture".into(), true).await;
        assert!(worker.chat_export.job.is_none());
        assert!(matches!(
            events.try_recv().unwrap(),
            Event::ChatExportFinished {
                request: 1,
                result: Err(_)
            }
        ));
        let cancelled = Arc::new(AtomicBool::new(false));
        worker.chat_export.job = Some(Job {
            request: 3,
            chat: "fixture".into(),
            cancelled: cancelled.clone(),
            task: None,
        });
        worker.chat_export_finished(2, Ok(None));
        worker.chat_export_progress(2, Counts::default());
        assert_eq!(worker.chat_export.job.as_ref().unwrap().request, 3);
        assert!(events.try_recv().is_err());
        worker.cancel_chat_export_for("other");
        assert!(!cancelled.load(Ordering::Acquire));
        worker.stop_chat_export().await;
        assert!(cancelled.load(Ordering::Acquire));
        assert!(worker.chat_export.job.is_none());
    }
}
