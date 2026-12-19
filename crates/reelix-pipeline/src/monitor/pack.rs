//! Packs and raw grabs of audiobooks and radio: a finished download that holds
//! many items is imported on its own, so a show's or author's wanted count drops without a hand
//! import.
//!
//! 1. A tracked download with an audio kind and no single item ([`TrackedDownload::is_pack`]),
//!    for example a raw grab with `content_kind` or a download attached with
//!    `POST /queue/{id}/attach`, is imported here when it completes.
//! 2. Radio: each audio file is mapped to an episode of the show
//!    ([`reelix_radio::RadioService::plan_pack`]); audiobooks: each book folder (disc folders
//!    folded into their book) is matched to a book by title and author.
//! 3. High and medium matches of wanted items are filed one at a time (hard linked or copied,
//!    never moved) through the existing filing (radio naming, tags, never overwriting) or the
//!    books importer. The rest is held with its reason (low confidence, two files for one
//!    episode, an unknown number, no followed show) and stays in the download folder; matches
//!    of items that are already in the library or not wanted are left as extras.
//! 4. Every file is recorded in `pack_import_files` ([`crate::store::pack`]), so a second run
//!    files nothing twice; filed files get an `imported` history row each.
//! 5. Radio asks the podcast library to scan once at the end. Filed episodes stop counting as
//!    wanted at once (the show's wanted count leaves out filed episodes).
//! 6. Anything held keeps the queue item at Import pending; `GET` and `POST
//!    /manualimport/content` finish it by hand.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use reelix_api_types::pipeline::{
    ContentImportFileDto, ContentImportQuery, ContentImportRequest, ContentImportResult, QueueAttachRequest,
};
use reelix_core::{BookFormat, ContentKind};
use reelix_downloaders::DownloadItem;
use reelix_import::content::ContentDownload;
use reelix_import::files::TransferMode;
use reelix_radio::{Confidence, PackFileMatch};

use super::{ActivityError, ActivityService, Busy, ClientHandle, DownloadRef, Result, fill_release, lock};
use crate::store::ContentRef;
use crate::store::history::{self, HistoryEvent, NewHistory};
use crate::store::pack::{self as ledger, EXTRA, FILED, HELD, PackFileRow};
use crate::store::tracked::{self, TrackedDownload, TrackedState};

/// At most this many held files are listed in the queue item's messages.
const MAX_MESSAGES: usize = 10;

/// A filed file, for history.
struct Filed {
    destination: PathBuf,
    size: u64,
    quality: reelix_parser::QualityModel,
}

/// The plan of a pack: what each file or book folder maps to.
struct Plan {
    kind: ContentKind,
    files: Vec<PackFileMatch>,
}

fn kind_str(kind: ContentKind) -> &'static str {
    kind.as_str()
}

/// Folders named like a disc or part of one book (`CD 1`, `Disc 02`, `Part 3`).
fn disc_folder(name: &str) -> bool {
    let w: Vec<String> = name
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect();
    let disc = |s: &str| ["cd", "disc", "disk", "part", "pt"].contains(&s);
    match w.as_slice() {
        [a, n] => disc(a) && n.chars().all(|c| c.is_ascii_digit()),
        [a] => ["cd", "disc", "disk"].iter().any(|p| {
            a.strip_prefix(p)
                .is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
        }),
        _ => false,
    }
}

fn is_audio(p: &Path) -> bool {
    p.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| reelix_radio::filing::AUDIO_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()))
}

/// Book units of an audiobook pack: each folder that holds audio files, disc folders folded
/// into their parent, with the audio bytes under it. A single file is its own unit.
pub(crate) fn audiobook_units(source: &Path) -> Vec<(PathBuf, u64)> {
    fn walk(dir: &Path, depth: u32, out: &mut HashMap<PathBuf, u64>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for e in entries.flatten() {
            let path = e.path();
            if e.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() && depth < 5 {
                walk(&path, depth + 1, out);
            } else if ft.is_file() && is_audio(&path) {
                let size = e.metadata().map(|m| m.len()).unwrap_or(0);
                *out.entry(dir.to_path_buf()).or_default() += size;
            }
        }
    }
    if source.is_file() {
        let size = std::fs::metadata(source).map(|m| m.len()).unwrap_or(0);
        return if is_audio(source) {
            vec![(source.to_path_buf(), size)]
        } else {
            Vec::new()
        };
    }
    let mut dirs = HashMap::new();
    walk(source, 0, &mut dirs);
    let mut units: HashMap<PathBuf, u64> = HashMap::new();
    for (dir, size) in dirs {
        let mut unit = dir;
        while unit != source
            && unit
                .file_name()
                .is_some_and(|n| disc_folder(&n.to_string_lossy()))
            && let Some(parent) = unit.parent()
        {
            unit = parent.to_path_buf();
        }
        *units.entry(unit).or_default() += size;
    }
    let mut out: Vec<_> = units.into_iter().collect();
    out.sort();
    out
}

fn file_dto(kind: ContentKind, m: &PackFileMatch, row: Option<&PackFileRow>) -> ContentImportFileDto {
    ContentImportFileDto {
        path: m.path.to_string_lossy().into_owned(),
        size: m.size,
        kind,
        item_id: row.and_then(|r| r.item_id).or(m.episode_id),
        confidence: row.map_or_else(|| m.confidence.as_str().to_owned(), |r| r.confidence.clone()),
        reason: row.map_or_else(|| m.reason.clone(), |r| r.reason.clone()),
        state: row.map_or_else(|| "new".to_owned(), |r| r.state.clone()),
        destination: row.and_then(|r| r.destination.clone()),
        wanted: m.wanted,
        already_have: m.already_have,
    }
}

impl ActivityService {
    /// Matches the files of a finished pack (nothing is changed).
    async fn plan_pack(&self, t: &TrackedDownload, source: &Path) -> Result<Plan> {
        let kind = t
            .content_kind
            .filter(|k| matches!(k, ContentKind::Radio | ContentKind::Audiobook))
            .ok_or_else(|| ActivityError::validation("the download is not a radio or audiobook pack"))?;
        if kind == ContentKind::Radio {
            let radio = self
                .radio
                .get()
                .ok_or_else(|| ActivityError::Other("radio is not available".into()))?;
            let plan = radio
                .plan_pack(source, &t.content_ids, &t.title)
                .await
                .map_err(|e| ActivityError::Other(e.to_string()))?;
            return Ok(Plan {
                kind,
                files: plan.files,
            });
        }
        let books = self
            .books
            .get()
            .ok_or_else(|| ActivityError::Other("books are not available".into()))?;
        let api = books.search_api();
        let all = api
            .books_for_matching()
            .await
            .map_err(|e| ActivityError::Other(e.to_string()))?;
        let by_id: HashMap<i64, &reelix_api_types::books::BookDto> = all.iter().map(|b| (b.id, b)).collect();
        let named: HashSet<i64> = t.content_ids.iter().copied().collect();
        let src = source.to_path_buf();
        let units = tokio::task::spawn_blocking(move || audiobook_units(&src))
            .await
            .map_err(|e| ActivityError::Other(e.to_string()))?;
        let single = units.len() == 1;
        let mut files = Vec::new();
        for (path, size) in units {
            let mut names = Vec::new();
            if let Some(n) = path.file_name() {
                let n = n.to_string_lossy();
                names.push(
                    Path::new(n.as_ref())
                        .file_stem()
                        .map_or_else(|| n.to_string(), |s| s.to_string_lossy().into_owned()),
                );
            }
            if path == source {
                names.push(t.title.clone());
            }
            let mut found = None;
            for n in &names {
                let parsed = reelix_parser::parse_book(n, Some(BookFormat::Audiobook));
                if let Ok(Some((id, _))) = api.match_release_in(&all, &parsed).await {
                    let (conf, why) = if parsed.author.is_some() {
                        (Confidence::High, "title and author match the book")
                    } else {
                        (Confidence::Medium, "the title matches the book")
                    };
                    found = Some((id, conf, why.to_owned()));
                    break;
                }
            }
            if found.is_none()
                && single
                && let [only] = t.content_ids.as_slice()
            {
                found = Some((
                    *only,
                    Confidence::Medium,
                    "the only book folder of a download attached to this book".to_owned(),
                ));
            }
            let m = match found {
                Some((id, confidence, reason)) if named.is_empty() || named.contains(&id) => {
                    let b = by_id.get(&id);
                    PackFileMatch {
                        path,
                        size,
                        episode_id: Some(id),
                        confidence,
                        reason,
                        wanted: named.contains(&id) || b.is_some_and(|b| b.monitored_audiobook),
                        already_have: b.is_some_and(|b| b.audiobook_file.is_some()),
                    }
                }
                Some((id, _, _)) => PackFileMatch {
                    path,
                    size,
                    episode_id: Some(id),
                    confidence: Confidence::Low,
                    reason: "matches a book the download was not attached to".into(),
                    wanted: false,
                    already_have: false,
                },
                None => PackFileMatch {
                    path,
                    size,
                    episode_id: None,
                    confidence: Confidence::Low,
                    reason: "no book in the library matches the folder name".into(),
                    wanted: false,
                    already_have: false,
                },
            };
            files.push(m);
        }
        Ok(Plan { kind, files })
    }

    /// Files one planned file or book folder as `item_id`.
    async fn file_unit(
        &self,
        kind: ContentKind,
        d: &ContentDownload,
        item_id: i64,
        path: &Path,
    ) -> std::result::Result<Filed, String> {
        if kind == ContentKind::Radio {
            let radio = self.radio.get().ok_or("radio is not available")?;
            return match radio
                .file_pack_file(d, item_id, path)
                .await
                .map_err(|e| e.to_string())?
            {
                reelix_radio::FilingOutcome::Filed(f) => Ok(Filed {
                    destination: f.destination,
                    size: f.size,
                    quality: f.quality,
                }),
                reelix_radio::FilingOutcome::Rejected(msgs) => Err(msgs.join("; ")),
            };
        }
        let books = self.books.get().ok_or("books are not available")?;
        let unit = ContentDownload {
            source: path.to_path_buf(),
            ..d.clone()
        };
        let out = books
            .import_api()
            .import_download(&unit, item_id, BookFormat::Audiobook)
            .await
            .map_err(|e| e.to_string())?;
        let Some(first) = out.imported.first() else {
            return Err(if out.rejections.is_empty() {
                "no audiobook files could be imported".to_owned()
            } else {
                out.rejections.join("; ")
            });
        };
        Ok(Filed {
            destination: first
                .destination
                .parent()
                .map_or_else(|| first.destination.clone(), Path::to_path_buf),
            size: out.imported.iter().map(|f| f.size).sum(),
            quality: first.quality,
        })
    }

    /// History row for one filed file of a pack.
    async fn record_pack_file(
        &self,
        t: &TrackedDownload,
        r: &DownloadRef,
        content: ContentRef,
        f: &Filed,
        source: &Path,
    ) {
        let mut h = NewHistory::new(HistoryEvent::Imported, &r.title);
        self.fill_content(&mut h, &content).await;
        fill_release(&mut h, r);
        h.quality = Some(f.quality);
        h.data = serde_json::json!({
            "source_path": source,
            "destination_path": f.destination,
            "size": f.size,
            "pack": true,
            "download_title": t.title,
        });
        if let Err(e) = history::insert(&self.db, &h).await {
            tracing::warn!(error = %e, "could not write pack import history");
        }
    }

    fn content_ref(kind: ContentKind, id: i64) -> ContentRef {
        match kind {
            ContentKind::Radio => ContentRef::radio_episode(id),
            _ => ContentRef::book(id, BookFormat::Audiobook),
        }
    }

    /// Files one item and records it; returns the error message when it could not be filed.
    #[allow(clippy::too_many_arguments)]
    async fn file_and_record(
        &self,
        t: &TrackedDownload,
        r: &DownloadRef,
        d: &ContentDownload,
        kind: ContentKind,
        item_id: i64,
        path: &Path,
        confidence: &str,
        reason: &str,
        how: &str,
    ) -> Result<std::result::Result<(), String>> {
        let mut row = PackFileRow {
            tracked_id: t.id,
            download_id: t.download_id.clone(),
            kind: kind_str(kind).to_owned(),
            source: path.to_string_lossy().into_owned(),
            item_id: Some(item_id),
            confidence: confidence.to_owned(),
            reason: reason.to_owned(),
            state: FILED.to_owned(),
            destination: None,
            how: how.to_owned(),
        };
        let out = match self.file_unit(kind, d, item_id, path).await {
            Ok(f) => {
                row.destination = Some(f.destination.to_string_lossy().into_owned());
                self.record_pack_file(t, r, Self::content_ref(kind, item_id), &f, path)
                    .await;
                Ok(())
            }
            Err(msg) => {
                row.state = HELD.to_owned();
                row.reason = format!("could not be filed: {msg}");
                Err(msg)
            }
        };
        ledger::upsert(&self.db, &row).await?;
        Ok(out)
    }

    /// Imports a finished pack (see the module docs). Returns whether nothing is left held.
    pub(crate) async fn import_pack(
        &self,
        t: &TrackedDownload,
        source: &Path,
        mode: TransferMode,
        client: Option<(&ClientHandle, &DownloadItem)>,
    ) -> Result<bool> {
        if !lock(&self.busy).insert(t.id) {
            return Ok(false);
        }
        let _busy = Busy(&self.busy, t.id);
        tracked::set_state(&self.db, t.id, TrackedState::Importing, &[]).await?;
        let mut current = t.clone();
        current.state = TrackedState::Importing;
        current.status_messages.clear();
        self.emit("queue", "updated", t.id);
        let plan = match self.plan_pack(t, source).await {
            Ok(p) => p,
            Err(e) => {
                self.needs_manual(&current, vec![format!("Import failed: {e}")])
                    .await?;
                return Ok(false);
            }
        };
        let r = self.download_ref(t);
        let d = ContentDownload {
            source: source.to_path_buf(),
            mode: pack_mode(mode),
            release_title: Some(t.title.clone()),
            download_client: r.client.clone(),
            download_id: Some(t.download_id.clone()),
        };
        let done: HashMap<String, PackFileRow> = ledger::for_tracked(&self.db, t.id)
            .await?
            .into_iter()
            .map(|row| (row.source.clone(), row))
            .collect();
        let (mut filed, mut filed_now, mut held) = (0u32, 0u32, Vec::new());
        for m in &plan.files {
            let key = m.path.to_string_lossy().into_owned();
            if done.get(&key).is_some_and(|row| row.state == FILED) {
                filed += 1;
                continue;
            }
            let base = PackFileRow {
                tracked_id: t.id,
                download_id: t.download_id.clone(),
                kind: kind_str(plan.kind).to_owned(),
                source: key.clone(),
                item_id: m.episode_id,
                confidence: m.confidence.as_str().to_owned(),
                reason: m.reason.clone(),
                state: HELD.to_owned(),
                destination: None,
                how: "auto".to_owned(),
            };
            if let (true, Some(id)) = (m.files_automatically(), m.episode_id) {
                match self
                    .file_and_record(
                        t,
                        &r,
                        &d,
                        plan.kind,
                        id,
                        &m.path,
                        m.confidence.as_str(),
                        &m.reason,
                        "auto",
                    )
                    .await?
                {
                    Ok(()) => {
                        filed += 1;
                        filed_now += 1;
                    }
                    Err(msg) => held.push(format!("{}: {msg}", display_name(&m.path))),
                }
                continue;
            }
            let row = if m.episode_id.is_some() && m.already_have && m.confidence.files_automatically() {
                PackFileRow {
                    state: EXTRA.to_owned(),
                    reason: format!("{}; already in the library", m.reason),
                    ..base
                }
            } else if m.episode_id.is_some() && !m.wanted && m.confidence.files_automatically() {
                PackFileRow {
                    state: EXTRA.to_owned(),
                    reason: format!("{}; not wanted, left in the download folder", m.reason),
                    ..base
                }
            } else {
                held.push(format!("{}: {}", display_name(&m.path), m.reason));
                base
            };
            ledger::upsert(&self.db, &row).await?;
        }
        if plan.kind == ContentKind::Radio
            && filed_now > 0
            && let Some(radio) = self.radio.get()
            && let Err(e) = radio.request_library_scan().await
        {
            tracing::warn!(error = %e, "pack import: library scan request failed");
        }
        if filed_now > 0 {
            self.emit("history", "created", 0);
        }
        tracing::info!(id = t.id, title = %t.title, filed, held = held.len(), "pack import");
        let total = plan.files.len();
        let ok = if total == 0 {
            let msg = match plan.kind {
                ContentKind::Radio => "No audio files in the download",
                _ => "No audiobook folders in the download",
            };
            let mut h = NewHistory::new(HistoryEvent::ImportFailed, &t.title);
            fill_release(&mut h, &r);
            h.data = serde_json::json!({ "messages": [msg], "source_path": source });
            history::insert(&self.db, &h).await?;
            self.emit("history", "created", 0);
            self.needs_manual(&current, vec![msg.to_owned()]).await?;
            false
        } else if held.is_empty() {
            self.set_state(&current, TrackedState::Imported, Vec::new())
                .await?;
            if let Some((h, item)) = client
                && h.client.info().remove_completed
                && item.can_be_removed
            {
                self.remove_from_client(h, &item.download_id, true).await;
            }
            true
        } else {
            let mut msgs = vec![format!(
                "Filed {filed} of {total}; {} held for review (manual import finishes them)",
                held.len()
            )];
            let more = held.len().saturating_sub(MAX_MESSAGES);
            msgs.extend(held.into_iter().take(MAX_MESSAGES));
            if more > 0 {
                msgs.push(format!("and {more} more"));
            }
            self.needs_manual(&current, msgs).await?;
            false
        };
        self.dirty.store(true, Ordering::Relaxed);
        Ok(ok)
    }

    /// The finished download of a queue item and its local folder.
    async fn pack_source(
        &self,
        queue_id: Option<i64>,
        download_id: Option<&str>,
    ) -> Result<(TrackedDownload, PathBuf)> {
        let t = match (queue_id, download_id) {
            (Some(id), _) => self.tracked(id).await?,
            (None, Some(d)) => tracked::by_download_id(&self.db, d)
                .await?
                .ok_or_else(|| ActivityError::not_found("download", d))?,
            (None, None) => return Err(ActivityError::validation("give queue_id or download_id")),
        };
        let path = t
            .output_path
            .clone()
            .map(PathBuf::from)
            .filter(|p| p.exists())
            .ok_or_else(|| {
                ActivityError::validation("the download has not finished, or its folder is not reachable")
            })?;
        Ok((t, path))
    }

    /// `GET /manualimport/content`: the files of a finished radio or audiobook download, what
    /// each maps to, and what the import did with it.
    pub async fn content_import_preview(&self, q: &ContentImportQuery) -> Result<Vec<ContentImportFileDto>> {
        let (t, source) = self.pack_source(q.queue_id, q.download_id.as_deref()).await?;
        let t = self.as_pack(t)?;
        let plan = self.plan_pack(&t, &source).await?;
        let rows: HashMap<String, PackFileRow> = ledger::for_tracked(&self.db, t.id)
            .await?
            .into_iter()
            .map(|r| (r.source.clone(), r))
            .collect();
        Ok(plan
            .files
            .iter()
            .map(|m| file_dto(plan.kind, m, rows.get(m.path.to_string_lossy().as_ref())))
            .collect())
    }

    /// A single-item radio or audiobook download read as a pack of its kind (so manual import
    /// works for it too).
    fn as_pack(&self, mut t: TrackedDownload) -> Result<TrackedDownload> {
        if t.content_kind.is_none() {
            if let Some(id) = t.content.radio_episode_id {
                t.content_kind = Some(ContentKind::Radio);
                t.content_ids = vec![id];
            } else if let Some((id, BookFormat::Audiobook)) = t.content.book_ref() {
                t.content_kind = Some(ContentKind::Audiobook);
                t.content_ids = vec![id];
            }
        }
        Ok(t)
    }

    /// `POST /manualimport/content`: files the chosen files of a finished download as the given
    /// episodes or books, then re-checks whether anything is still held.
    pub async fn content_import(&self, req: &ContentImportRequest) -> Result<ContentImportResult> {
        if req.files.is_empty() {
            return Err(ActivityError::validation("choose at least one file"));
        }
        let (t, source) = self.pack_source(Some(req.queue_id), None).await?;
        let t = self.as_pack(t)?;
        let kind = t
            .content_kind
            .filter(|k| matches!(k, ContentKind::Radio | ContentKind::Audiobook))
            .ok_or_else(|| {
                ActivityError::validation(
                    "attach the download to radio or audiobooks first (POST /queue/{id}/attach)",
                )
            })?;
        if !lock(&self.busy).insert(t.id) {
            return Err(ActivityError::Conflict("the download is being imported".into()));
        }
        let _busy = Busy(&self.busy, t.id);
        let root = source
            .canonicalize()
            .map_err(|e| ActivityError::validation(format!("{}: {e}", source.display())))?;
        let mm = self.library.media_management().await?;
        let mode =
            crate::import::transfer_mode(mm.import_mode, t.protocol == reelix_core::Protocol::Usenet, false);
        let r = self.download_ref(&t);
        let d = ContentDownload {
            source: source.clone(),
            release_title: Some(t.title.clone()),
            mode: pack_mode(mode),
            download_client: r.client.clone(),
            download_id: Some(t.download_id.clone()),
        };
        let (mut filed, mut errors) = (0u32, Vec::new());
        let mut radio_filed = false;
        for f in &req.files {
            let item = match (kind, f.radio_episode_id, f.book_id) {
                (ContentKind::Radio, Some(id), _) | (ContentKind::Audiobook, _, Some(id)) => id,
                _ => {
                    errors.push(format!(
                        "{}: give the {} id",
                        f.path,
                        if kind == ContentKind::Radio {
                            "radio_episode_id"
                        } else {
                            "book_id"
                        }
                    ));
                    continue;
                }
            };
            // Only files inside the download may be imported.
            let path = match Path::new(&f.path).canonicalize() {
                Ok(p) if p.starts_with(&root) => p,
                _ => {
                    errors.push(format!("{}: not a file of this download", f.path));
                    continue;
                }
            };
            match self
                .file_and_record(
                    &t,
                    &r,
                    &d,
                    kind,
                    item,
                    Path::new(&f.path),
                    "manual",
                    "chosen by hand",
                    "manual",
                )
                .await?
            {
                Ok(()) => {
                    filed += 1;
                    radio_filed |= kind == ContentKind::Radio;
                }
                Err(msg) => errors.push(format!("{}: {msg}", path.display())),
            }
        }
        if radio_filed
            && let Some(radio) = self.radio.get()
            && let Err(e) = radio.request_library_scan().await
        {
            tracing::warn!(error = %e, "manual content import: library scan request failed");
        }
        if filed > 0 {
            self.emit("history", "created", 0);
        }
        let rows = ledger::for_tracked(&self.db, t.id).await?;
        let plan = self.plan_pack(&t, &source).await?;
        let by_source: HashMap<&str, &PackFileRow> = rows.iter().map(|r| (r.source.as_str(), r)).collect();
        let files: Vec<ContentImportFileDto> = plan
            .files
            .iter()
            .map(|m| file_dto(kind, m, by_source.get(m.path.to_string_lossy().as_ref()).copied()))
            .collect();
        let still_held = files.iter().any(|f| f.state == HELD || f.state == "new");
        if !still_held && t.state.is_active() && t.state != TrackedState::Imported {
            tracked::set_state(&self.db, t.id, TrackedState::Imported, &[]).await?;
            self.emit("queue", "deleted", t.id);
        } else {
            self.emit("queue", "updated", t.id);
        }
        self.dirty.store(true, Ordering::Relaxed);
        Ok(ContentImportResult { filed, errors, files })
    }

    /// `POST /queue/{id}/attach`: what a raw grab or pack is. Imports now when it has finished.
    pub async fn attach(&self, id: i64, req: &QueueAttachRequest) -> Result<Option<i64>> {
        let t = self.tracked(id).await?;
        if !t.state.is_active() {
            return Err(ActivityError::validation(
                "the download is no longer in the queue",
            ));
        }
        if t.state == TrackedState::Importing {
            return Err(ActivityError::Conflict("the download is being imported".into()));
        }
        if t.movie_id.is_some() || t.series_id.is_some() || !t.content.is_empty() {
            return Err(ActivityError::validation(
                "the download is already matched to a single item; use manual import",
            ));
        }
        let ids = match req.kind {
            ContentKind::Radio => {
                let radio = self
                    .radio
                    .get()
                    .ok_or_else(|| ActivityError::validation("radio is not available"))?;
                let mut ids = req.radio_episode_ids.clone();
                if let Some(show) = req.radio_show_id {
                    ids.extend(
                        radio
                            .episode_ids_of_show(show)
                            .await
                            .map_err(|e| ActivityError::validation(e.to_string()))?,
                    );
                }
                for e in &req.radio_episode_ids {
                    radio
                        .get_episode(*e)
                        .await
                        .map_err(|_| ActivityError::not_found("radio episode", e))?;
                }
                ids
            }
            ContentKind::Audiobook => {
                let books = self
                    .books
                    .get()
                    .ok_or_else(|| ActivityError::validation("books are not available"))?;
                for b in &req.book_ids {
                    books
                        .get_book(*b)
                        .await
                        .map_err(|_| ActivityError::not_found("book", b))?;
                }
                req.book_ids.clone()
            }
            _ => return Err(ActivityError::validation("kind must be radio or audiobook")),
        };
        let mut ids = ids;
        ids.sort_unstable();
        ids.dedup();
        tracked::set_pack(&self.db, id, Some(req.kind), &ids).await?;
        self.emit("queue", "updated", id);
        if t.state == TrackedState::ImportPending
            || t.output_path.as_deref().is_some_and(|p| Path::new(p).exists())
        {
            return self.retry_import(id).await;
        }
        Ok(None)
    }
}

/// A pack is never moved: what is held stays beside what was filed, in the download folder, and
/// a torrent keeps seeding. Files are hard linked or copied.
fn pack_mode(mode: TransferMode) -> TransferMode {
    match mode {
        TransferMode::Move => TransferMode::HardlinkOrCopy,
        m => m,
    }
}

fn display_name(p: &Path) -> String {
    p.file_name()
        .map_or_else(|| p.display().to_string(), |n| n.to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disc_folders() {
        assert!(disc_folder("CD 1"));
        assert!(disc_folder("Disc 02"));
        assert!(disc_folder("cd3"));
        assert!(disc_folder("Part 2"));
        assert!(!disc_folder("Mort"));
        assert!(!disc_folder("Book 2 - The Light Fantastic"));
    }

    #[test]
    fn audiobook_units_fold_discs_into_their_book() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for (p, n) in [
            ("Terry Pratchett - Mort/CD 1/01.mp3", 10),
            ("Terry Pratchett - Mort/CD 2/01.mp3", 20),
            ("Terry Pratchett - Sourcery/01.m4b", 5),
            ("Terry Pratchett - Sourcery/cover.jpg", 1),
            ("extras/readme.txt", 1),
        ] {
            let f = root.join(p);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(&f, vec![0u8; n]).unwrap();
        }
        let units = audiobook_units(root);
        assert_eq!(
            units,
            vec![
                (root.join("Terry Pratchett - Mort"), 30),
                (root.join("Terry Pratchett - Sourcery"), 5),
            ]
        );
    }
}
