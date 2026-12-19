//! Packs: a finished download that holds many episodes (a series, a whole show or a raw grab).
//!
//! Each audio file is mapped to one episode of the show with a confidence and a reason:
//!
//! - **High**: a BBC programme id in the name, explicit series and episode numbers (`S02E05`),
//!   or a series from the nearest folder (`Series 2`, `Season 02`) plus an episode number with
//!   the title agreeing.
//! - **Medium**: an episode number with the series from the folder (or the show's only
//!   series), a broadcast date, or a unique episode title.
//! - **Low**: anything else, a number that fits several episodes, or two files for one
//!   episode.
//!
//! The pipeline files high and medium matches of wanted episodes one file at a time through
//! [`RadioService::file_pack_file`]; the rest is held for review with its reason, and files
//! that match nothing stay in the download folder. The rules of [`episode_matches`] are reused
//! for numbers and dates.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use reelix_api_types::radio::RadioEpisodeStatus;
use reelix_import::matching::{normalize_title, similarity};
use reelix_parser::{ParsedRadio, parse_radio};

use crate::error::{RadioError, Result};
use crate::filing::audio_files;
use crate::search::{episode_matches, show_matches};
use crate::wanted::WantedEpisode;
use crate::{RadioService, repo};

/// How sure a file to episode match is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Confidence {
    Low,
    Medium,
    High,
}

impl Confidence {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "low" => Some(Self::Low),
            "medium" => Some(Self::Medium),
            "high" => Some(Self::High),
            _ => None,
        }
    }

    /// Filed without asking (high and medium, the owner's choice of 15 December 2026).
    pub fn files_automatically(self) -> bool {
        self >= Self::Medium
    }
}

/// One audio file of a pack and the episode it was mapped to.
#[derive(Debug, Clone, PartialEq)]
pub struct PackFileMatch {
    pub path: PathBuf,
    pub size: u64,
    pub episode_id: Option<i64>,
    pub confidence: Confidence,
    pub reason: String,
    /// The episode is wanted (or was named when the download was attached).
    pub wanted: bool,
    /// The episode already has a file (in the library, or filed by Reelix and still on disk).
    pub already_have: bool,
}

impl PackFileMatch {
    /// Whether the pack import files this one on its own.
    pub fn files_automatically(&self) -> bool {
        self.episode_id.is_some()
            && self.wanted
            && !self.already_have
            && self.confidence.files_automatically()
    }
}

/// What a pack holds, matched against the shows it belongs to.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PackPlan {
    /// The shows the pack was matched against; empty when no followed show fits.
    pub show_ids: Vec<i64>,
    pub files: Vec<PackFileMatch>,
}

/// A series number in a folder name: `Series 2`, `Season 02`, `S02` (not `S02E03`).
pub fn series_in_name(name: &str) -> Option<u32> {
    let words = words(name);
    for (i, w) in words.iter().enumerate() {
        if (w == "series" || w == "season")
            && let Some(n) = words.get(i + 1).and_then(|n| small_number(n))
        {
            return Some(n);
        }
        if let Some(rest) = w.strip_prefix('s')
            && let Some(n) = small_number(rest)
        {
            return Some(n);
        }
    }
    None
}

/// An episode number written without a series: `Episode 5`, `Ep 5`, `Part 5`, or a leading
/// `05 - Title` (one to three digits, so a year is not taken for a number).
pub fn episode_number_in_name(name: &str) -> Option<u32> {
    let words = words(name);
    for (i, w) in words.iter().enumerate() {
        if ["episode", "ep", "part", "e"].contains(&w.as_str())
            && let Some(n) = words.get(i + 1).and_then(|n| small_number(n))
        {
            return Some(n);
        }
        if let Some(rest) = w.strip_prefix("ep").or_else(|| w.strip_prefix('e'))
            && let Some(n) = small_number(rest)
        {
            return Some(n);
        }
    }
    words.first().and_then(|w| small_number(w))
}

fn words(name: &str) -> Vec<String> {
    name.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect()
}

fn small_number(s: &str) -> Option<u32> {
    (!s.is_empty() && s.len() <= 3 && s.chars().all(|c| c.is_ascii_digit()))
        .then(|| s.parse().ok())
        .flatten()
}

fn stem(p: &Path) -> String {
    p.file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// The series named by the nearest folder between `file` and `root` (both included).
fn folder_series(root: &Path, file: &Path) -> Option<u32> {
    let mut dir = file.parent();
    while let Some(d) = dir {
        if let Some(n) = d.file_name().and_then(|n| series_in_name(&n.to_string_lossy())) {
            return Some(n);
        }
        if d == root {
            break;
        }
        dir = d.parent();
    }
    None
}

fn title_agrees(p: &ParsedRadio, stem: &str, e: &WantedEpisode) -> bool {
    let want = normalize_title(&e.title);
    if want.is_empty() {
        return false;
    }
    let got = normalize_title(p.episode_title.as_deref().unwrap_or(stem));
    got == want || similarity(&got, &want) >= 0.85 || (want.len() >= 6 && got.contains(&want))
}

/// Maps one file to an episode: `(episode, confidence, reason)`.
fn match_one(root: &Path, file: &Path, episodes: &[WantedEpisode]) -> (Option<i64>, Confidence, String) {
    let name = stem(file);
    let p = parse_radio(&name);
    let only = |found: Vec<&WantedEpisode>| match found.as_slice() {
        [one] => Some(one.episode_id),
        _ => None,
    };
    if let Some(pid) = p.pid.as_deref() {
        let found: Vec<_> = episodes
            .iter()
            .filter(|e| e.external_id.eq_ignore_ascii_case(pid))
            .collect();
        if let Some(id) = only(found) {
            return (
                Some(id),
                Confidence::High,
                format!("BBC programme id {pid} in the name"),
            );
        }
    }
    if let (Some(s), Some(n)) = (p.series, p.episode) {
        let found: Vec<_> = episodes
            .iter()
            .filter(|e| episode_matches(e, &p).is_ok())
            .collect();
        return match found.len() {
            1 => (
                only(found),
                Confidence::High,
                format!("series and episode numbers in the name (S{s:02}E{n:02})"),
            ),
            0 => (
                None,
                Confidence::Low,
                format!("the name says S{s:02}E{n:02}, which the show does not list (numbering may differ)"),
            ),
            k => (None, Confidence::Low, format!("S{s:02}E{n:02} fits {k} episodes")),
        };
    }
    let number = p.episode.or_else(|| episode_number_in_name(&name));
    if let Some(n) = number {
        let series: HashSet<u32> = episodes.iter().map(|e| e.series_number).collect();
        let (s, from) = match folder_series(root, file) {
            Some(s) => (Some(s), "the series from the folder"),
            None if series.len() == 1 => (series.iter().next().copied(), "the show's only series"),
            None => (None, ""),
        };
        match s {
            Some(s) => {
                let found: Vec<_> = episodes
                    .iter()
                    .filter(|e| e.series_number == s && e.number == Some(n))
                    .collect();
                if let [e] = found.as_slice() {
                    return if from.contains("folder") && title_agrees(&p, &name, e) {
                        (
                            Some(e.episode_id),
                            Confidence::High,
                            format!("episode {n} with {from} (series {s}) and the title agrees"),
                        )
                    } else {
                        (
                            Some(e.episode_id),
                            Confidence::Medium,
                            format!("episode {n} with {from} (series {s})"),
                        )
                    };
                }
            }
            None => {
                let found: Vec<_> = episodes.iter().filter(|e| e.number == Some(n)).collect();
                match found.as_slice() {
                    [e] => {
                        return (
                            Some(e.episode_id),
                            Confidence::Medium,
                            format!("episode {n}, which only one series has"),
                        );
                    }
                    [] => {}
                    many => {
                        return (
                            None,
                            Confidence::Low,
                            format!("episode {n} is in {} series and nothing says which", many.len()),
                        );
                    }
                }
            }
        }
    }
    if let Some(d) = p.air_date {
        let found: Vec<_> = episodes
            .iter()
            .filter(|e| {
                e.first_broadcast
                    .is_some_and(|b| (b.date_naive() - d).num_days().abs() <= 1)
            })
            .collect();
        match found.as_slice() {
            [e] => {
                return (
                    Some(e.episode_id),
                    Confidence::Medium,
                    format!("broadcast date {d}"),
                );
            }
            [] => {}
            many => {
                return (
                    None,
                    Confidence::Low,
                    format!("{} episodes were broadcast around {d}", many.len()),
                );
            }
        }
    }
    let found: Vec<_> = episodes
        .iter()
        .filter(|e| !crate::search::generic_title(&e.title) && title_agrees(&p, &name, e))
        .collect();
    if let [e] = found.as_slice() {
        return (Some(e.episode_id), Confidence::Medium, "episode title".to_owned());
    }
    (
        None,
        Confidence::Low,
        "nothing in the name identifies an episode (no number, date or title)".to_owned(),
    )
}

/// Maps each audio file under `root` to one of `episodes` (see the module docs). Two files
/// that map to one episode are both held (low).
pub fn match_pack_files(
    root: &Path,
    files: &[(PathBuf, u64)],
    episodes: &[WantedEpisode],
) -> Vec<PackFileMatch> {
    let mut out: Vec<PackFileMatch> = files
        .iter()
        .map(|(path, size)| {
            let (episode_id, confidence, reason) = match_one(root, path, episodes);
            PackFileMatch {
                path: path.clone(),
                size: *size,
                episode_id,
                confidence,
                reason,
                wanted: false,
                already_have: false,
            }
        })
        .collect();
    let mut per_episode: HashMap<i64, usize> = HashMap::new();
    for m in &out {
        if let Some(id) = m.episode_id {
            *per_episode.entry(id).or_default() += 1;
        }
    }
    for m in &mut out {
        if let Some(id) = m.episode_id
            && per_episode.get(&id).copied().unwrap_or(0) > 1
        {
            m.confidence = Confidence::Low;
            m.reason = format!("{}; another file in the download is the same episode", m.reason);
        }
    }
    out
}

impl RadioService {
    /// The followed show a release or folder name is for, when exactly one show fits.
    pub async fn show_for_release(&self, title: &str) -> Result<Option<i64>> {
        let p = parse_radio(title);
        let shows = repo::shows::load(&self.db, None).await?;
        let found: Vec<i64> = shows
            .iter()
            .filter(|s| !p.show.trim().is_empty() && show_matches(&s.title, &p))
            .map(|s| s.id)
            .collect();
        if let [one] = found.as_slice() {
            return Ok(Some(*one));
        }
        // A pack name says more after the show (`The.News.Quiz.Series.20.MP3`): the longest
        // show name the release name starts with, when only one is that long.
        let key = normalize_title(title);
        let mut prefix: Vec<(usize, i64)> = shows
            .iter()
            .map(|s| (normalize_title(&s.title), s.id))
            .filter(|(t, _)| t.len() >= 4 && key.starts_with(t.as_str()))
            .map(|(t, id)| (t.len(), id))
            .collect();
        prefix.sort_unstable_by(|a, b| b.cmp(a));
        Ok(match prefix.as_slice() {
            [(n, id), rest @ ..] if rest.first().is_none_or(|(m, _)| m < n) => Some(*id),
            _ => None,
        })
    }

    /// The show ids of `episode_ids`.
    pub async fn shows_of_episodes(&self, episode_ids: &[i64]) -> Result<Vec<i64>> {
        if episode_ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut out: Vec<i64> = repo::episodes::load(&self.db, episode_ids)
            .await?
            .into_iter()
            .map(|e| e.show_id)
            .collect();
        out.sort_unstable();
        out.dedup();
        Ok(out)
    }

    /// Every episode id of a show (for attaching a pack to a whole show).
    pub async fn episode_ids_of_show(&self, show_id: i64) -> Result<Vec<i64>> {
        repo::shows::require(&self.db, show_id).await?;
        Ok(repo::episodes::for_show(&self.db, show_id)
            .await?
            .into_iter()
            .map(|e| e.id)
            .collect())
    }

    /// Plans a pack import: the audio files under `source` matched against the shows of
    /// `episode_ids` (or, without ids, the one followed show the release title or folder name
    /// is for). Wanted means status Wanted or one of `episode_ids`. Nothing is changed.
    pub async fn plan_pack(
        &self,
        source: &Path,
        episode_ids: &[i64],
        release_title: &str,
    ) -> Result<PackPlan> {
        let mut show_ids = self.shows_of_episodes(episode_ids).await?;
        if show_ids.is_empty() {
            let folder = source
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            if let Some(id) = self.show_for_release(release_title).await? {
                show_ids.push(id);
            } else if let Some(id) = self.show_for_release(&folder).await? {
                show_ids.push(id);
            }
        }
        let src = source.to_path_buf();
        let files = tokio::task::spawn_blocking(move || audio_files(&src))
            .await
            .map_err(|e| RadioError::Internal(e.to_string()))?
            .map_err(|e| RadioError::Internal(format!("{}: {e}", source.display())))?;
        if show_ids.is_empty() {
            return Ok(PackPlan {
                show_ids,
                files: files
                    .into_iter()
                    .map(|(path, size)| PackFileMatch {
                        path,
                        size,
                        episode_id: None,
                        confidence: Confidence::Low,
                        reason: "no followed show matches the download; attach it to a show".into(),
                        wanted: false,
                        already_have: false,
                    })
                    .collect(),
            });
        }
        let named: HashSet<i64> = episode_ids.iter().copied().collect();
        let mut episodes = Vec::new();
        let mut facts = HashMap::new();
        for show in repo::shows::load(&self.db, Some(&show_ids)).await? {
            for e in repo::episodes::for_show(&self.db, show.id).await? {
                let have =
                    e.file_id.is_some() || e.filed_path.as_deref().is_some_and(|p| Path::new(p).exists());
                let wanted = e.status == RadioEpisodeStatus::Wanted || named.contains(&e.id);
                facts.insert(e.id, (wanted, have));
                episodes.push(WantedEpisode::of(&show, e));
            }
        }
        let mut matches = match_pack_files(source, &files, &episodes);
        for m in &mut matches {
            if let Some((wanted, have)) = m.episode_id.and_then(|id| facts.get(&id)) {
                m.wanted = *wanted;
                m.already_have = *have;
            }
        }
        Ok(PackPlan {
            show_ids,
            files: matches,
        })
    }
}

#[cfg(test)]
mod tests {
    use chrono::{TimeZone, Utc};

    use super::*;

    fn ep(id: i64, series: u32, number: Option<u32>, title: &str) -> WantedEpisode {
        WantedEpisode {
            episode_id: id,
            show_id: 1,
            show_title: "Old Harry's Game".into(),
            provider: "rss".into(),
            station_name: None,
            series_number: series,
            number,
            title: title.into(),
            first_broadcast: None,
            external_id: format!("x{id}"),
            quality_profile_id: None,
            root_folder_id: None,
        }
    }

    fn files(names: &[&str]) -> Vec<(PathBuf, u64)> {
        names
            .iter()
            .map(|n| (PathBuf::from("/d/pack").join(n), 20))
            .collect()
    }

    fn show() -> Vec<WantedEpisode> {
        vec![
            ep(11, 1, Some(1), "The Arrival"),
            ep(12, 1, Some(2), "The Lost Soul"),
            ep(21, 2, Some(1), "Thomas Returns"),
            ep(22, 2, Some(2), "Satan's Birthday"),
        ]
    }

    #[test]
    fn names_and_folders() {
        assert_eq!(series_in_name("Series 2"), Some(2));
        assert_eq!(series_in_name("Old Harry's Game - Season 03"), Some(3));
        assert_eq!(series_in_name("S04"), Some(4));
        assert_eq!(series_in_name("S04E02"), None);
        assert_eq!(series_in_name("Complete"), None);
        assert_eq!(episode_number_in_name("05 - Satan's Birthday"), Some(5));
        assert_eq!(episode_number_in_name("Episode 7"), Some(7));
        assert_eq!(episode_number_in_name("Ep03"), Some(3));
        assert_eq!(episode_number_in_name("1998 - Something"), None);
    }

    #[test]
    fn explicit_numbers_are_high() {
        let m = match_pack_files(
            Path::new("/d/pack"),
            &files(&[
                "Old Harry's Game S02E01.mp3",
                "Old Harry's Game S01E02 The Lost Soul.mp3",
            ]),
            &show(),
        );
        assert_eq!((m[0].episode_id, m[0].confidence), (Some(21), Confidence::High));
        assert_eq!((m[1].episode_id, m[1].confidence), (Some(12), Confidence::High));
    }

    #[test]
    fn folder_series_with_number_and_title() {
        let m = match_pack_files(
            Path::new("/d/pack"),
            &files(&["Series 2/02 - Satan's Birthday.mp3", "Series 2/01.mp3"]),
            &show(),
        );
        assert_eq!(
            (m[0].episode_id, m[0].confidence),
            (Some(22), Confidence::High),
            "{m:?}"
        );
        assert_eq!(
            (m[1].episode_id, m[1].confidence),
            (Some(21), Confidence::Medium),
            "{m:?}"
        );
    }

    #[test]
    fn number_in_several_series_is_low() {
        let m = match_pack_files(Path::new("/d/pack"), &files(&["01.mp3"]), &show());
        assert_eq!((m[0].episode_id, m[0].confidence), (None, Confidence::Low));
        assert!(m[0].reason.contains("2 series"), "{}", m[0].reason);
    }

    #[test]
    fn unknown_numbers_titles_and_duplicates() {
        let m = match_pack_files(
            Path::new("/d/pack"),
            &files(&[
                "Old Harry's Game S09E09.mp3",
                "Thomas Returns.mp3",
                "cover.mp3",
                "a/Old Harry's Game S01E01.mp3",
                "b/Old Harry's Game S01E01.mp3",
            ]),
            &show(),
        );
        assert_eq!((m[0].episode_id, m[0].confidence), (None, Confidence::Low));
        assert!(m[0].reason.contains("does not list"));
        assert_eq!((m[1].episode_id, m[1].confidence), (Some(21), Confidence::Medium));
        assert_eq!((m[2].episode_id, m[2].confidence), (None, Confidence::Low));
        assert_eq!(m[3].confidence, Confidence::Low);
        assert!(m[4].reason.contains("same episode"));
    }

    #[test]
    fn broadcast_dates() {
        let mut eps = show();
        eps[0].first_broadcast = Some(Utc.with_ymd_and_hms(1999, 1, 4, 18, 30, 0).unwrap());
        eps[1].first_broadcast = Some(Utc.with_ymd_and_hms(1999, 1, 11, 18, 30, 0).unwrap());
        let m = match_pack_files(
            Path::new("/d"),
            &files(&["Old Harry's Game 1999-01-11.mp3"]),
            &eps,
        );
        assert_eq!(
            (m[0].episode_id, m[0].confidence),
            (Some(12), Confidence::Medium),
            "{m:?}"
        );
    }

    #[test]
    fn automatic_filing_needs_a_wanted_episode() {
        let mut m = PackFileMatch {
            path: PathBuf::from("a.mp3"),
            size: 1,
            episode_id: Some(1),
            confidence: Confidence::Medium,
            reason: String::new(),
            wanted: true,
            already_have: false,
        };
        assert!(m.files_automatically());
        m.already_have = true;
        assert!(!m.files_automatically());
        m.already_have = false;
        m.confidence = Confidence::Low;
        assert!(!m.files_automatically());
    }
}
