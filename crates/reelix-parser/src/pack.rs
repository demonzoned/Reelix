//! Packs and collections of audiobooks and radio: whether a release title is
//! one item or many, what range it names, and how a pack ranks against what is wanted.
//!
//! [`classify_pack`] reads the title (`Complete Series`, `Series 1-10`, `S01-S05`,
//! `Books 1-5`, `#1-12`, `1-12 of 12`, `Box Set`, `Omnibus`, year ranges, `N episodes`,
//! `Vol 1-6`) and, when the words say nothing, the size against a typical single item of the
//! kind (three times the typical size or more reads as a pack, with low confidence; the sizes
//! are rough starting points, not measured). [`PackCoverage`] and [`pack_rank`] rank packs by
//! how many wanted items they cover; video rips ([`crate::is_video_release`]) rank last.

use serde::{Deserialize, Serialize};

/// What a release holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PackScope {
    /// One book or one episode.
    Single,
    /// One series of a radio show, or one book series.
    Series,
    /// A run of series, seasons, books or volumes (`Series 1-10`, `Books 1-5`).
    Range,
    /// A whole radio show (`Complete Series`, `Complete Archive`, year ranges).
    Show,
    /// A collection of books or episodes (`Box Set`, `Omnibus`, `Collection`).
    Collection,
}

impl PackScope {
    pub fn is_pack(self) -> bool {
        self != Self::Single
    }
}

/// How sure the classification is: words in the title are high, sizes alone are low.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PackConfidence {
    Low,
    Medium,
    High,
}

/// What kind of item a pack holds (for the typical single size).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PackKind {
    Audiobook,
    Radio,
}

impl PackKind {
    /// A typical single item in bytes: an audiobook of 150 to 800 MB, a half-hour radio
    /// episode of 15 to 60 MB. Unverified starting points (plan section 2.2).
    pub fn typical_size(self) -> u64 {
        const MB: u64 = 1024 * 1024;
        match self {
            Self::Audiobook => 450 * MB,
            Self::Radio => 40 * MB,
        }
    }
}

/// The classification of one release title.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackInfo {
    pub scope: PackScope,
    /// First and last number of a range (series, book, volume or year).
    pub from: Option<u32>,
    pub to: Option<u32>,
    /// How many items it holds, when the title or size says.
    pub count: Option<u32>,
    pub confidence: PackConfidence,
    /// Which words or size decided.
    pub reason: String,
}

impl PackInfo {
    fn new(scope: PackScope, confidence: PackConfidence, reason: impl Into<String>) -> Self {
        Self {
            scope,
            from: None,
            to: None,
            count: None,
            confidence,
            reason: reason.into(),
        }
    }

    fn range(mut self, from: u32, to: u32) -> Self {
        self.from = Some(from);
        self.to = Some(to);
        self.count = Some(to.saturating_sub(from) + 1);
        self
    }

    pub fn is_pack(&self) -> bool {
        self.scope.is_pack()
    }

    /// Whether `n` (a series, book or volume number) is inside the named range.
    pub fn includes(&self, n: u32) -> bool {
        match (self.from, self.to) {
            (Some(a), Some(b)) => (a..=b).contains(&n),
            _ => self.is_pack(),
        }
    }
}

fn num(s: &str) -> Option<u32> {
    s.parse().ok()
}

/// A sane range: ascending, not a year range unless asked, at most 200 items.
fn sane(a: u32, b: u32) -> bool {
    a <= b && b - a < 200
}

/// Classifies a release title (and size) as one item or a pack. Never panics.
pub fn classify_pack(title: &str, size: Option<u64>, kind: PackKind) -> PackInfo {
    use PackConfidence::{High, Low, Medium};
    let t = title.replace(['.', '_'], " ");
    re!(
        SERIES_RANGE,
        r"(?i)\b(?:series|seasons?|saisons?|staffeln?|temporadas?|books?|vol(?:ume)?s?|parts?|episodes?|eps?|folgen?)\s*\.?\s*(\d{1,3})\s*(?:-|to|–|&|and)\s*(\d{1,3})\b"
    );
    if let Some(c) = SERIES_RANGE.captures(&t)
        && let (Some(a), Some(b)) = (num(&c[1]), num(&c[2]))
        && sane(a, b)
    {
        let word = c[0]
            .split(|ch: char| !ch.is_alphabetic())
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        let scope = if word.starts_with("book") || word.starts_with("vol") || word.starts_with("part") {
            PackScope::Range
        } else if a == b {
            PackScope::Series
        } else {
            PackScope::Range
        };
        return PackInfo::new(scope, High, format!("\"{}\"", c[0].trim())).range(a, b);
    }
    re!(
        COMPLETE,
        r"(?i)\bcomplete\s+(?:radio\s+)?(series|collection|archive|saga|works|novels|run|show|recordings|episodes)\b(?:\s+(\d{1,3})\b)?"
    );
    if let Some(c) = COMPLETE.captures(&t) {
        let word = c[1].to_ascii_lowercase();
        if let Some(n) = c.get(2).and_then(|m| num(m.as_str()))
            && word == "series"
        {
            let mut p = PackInfo::new(PackScope::Series, High, format!("\"complete series {n}\""));
            p.from = Some(n);
            p.to = Some(n);
            return p;
        }
        let scope = match (kind, word.as_str()) {
            (PackKind::Radio, _) => PackScope::Show,
            (PackKind::Audiobook, "series" | "saga") => PackScope::Series,
            _ => PackScope::Collection,
        };
        return PackInfo::new(scope, High, format!("\"complete {word}\""));
    }
    re!(S_RANGE, r"(?i)\bS(\d{1,2})\s*-\s*S?(\d{1,2})\b(?:[^E\d]|$)");
    if let Some(c) = S_RANGE.captures(&t)
        && let (Some(a), Some(b)) = (num(&c[1]), num(&c[2]))
        && sane(a, b)
        && a < b
    {
        return PackInfo::new(PackScope::Range, High, format!("S{a:02}-S{b:02}")).range(a, b);
    }
    re!(OF, r"(?i)\b(\d{1,3})\s*-\s*(\d{1,3})\s+of\s+(\d{1,3})\b");
    if let Some(c) = OF.captures(&t)
        && let (Some(a), Some(b), Some(n)) = (num(&c[1]), num(&c[2]), num(&c[3]))
        && sane(a, b)
    {
        let mut p = PackInfo::new(PackScope::Range, High, format!("\"{a}-{b} of {n}\"")).range(a, b);
        if a == 1 && b == n {
            p.scope = match kind {
                PackKind::Radio => PackScope::Series,
                PackKind::Audiobook => PackScope::Collection,
            };
        }
        return p;
    }
    re!(HASH, r"#\s*(\d{1,3})\s*-\s*#?\s*(\d{1,3})\b");
    if let Some(c) = HASH.captures(&t)
        && let (Some(a), Some(b)) = (num(&c[1]), num(&c[2]))
        && sane(a, b)
        && a < b
    {
        return PackInfo::new(PackScope::Range, High, format!("#{a}-{b}")).range(a, b);
    }
    re!(
        EPISODES,
        r"(?i)\b(\d{1,3})\s+(?:episodes|eps|programmes|shows|books|novels|audiobooks)\b"
    );
    if let Some(c) = EPISODES.captures(&t)
        && let Some(n) = num(&c[1])
        && n > 1
    {
        let mut p = PackInfo::new(
            match kind {
                PackKind::Radio => PackScope::Series,
                PackKind::Audiobook => PackScope::Collection,
            },
            High,
            format!("\"{}\"", c[0].trim()),
        );
        p.count = Some(n);
        return p;
    }
    re!(
        BOXSET,
        r"(?i)\b(box(?:ed)?\s*set|omnibus|anthology|collection|compendium|trilogy|quartet|quintet|archive)\b"
    );
    if let Some(c) = BOXSET.captures(&t) {
        let word = c[1].to_ascii_lowercase();
        let mut p = PackInfo::new(PackScope::Collection, High, format!("\"{word}\""));
        p.count = match word.as_str() {
            "trilogy" => Some(3),
            "quartet" => Some(4),
            "quintet" => Some(5),
            _ => None,
        };
        return p;
    }
    re!(YEARS, r"\b((?:19|20)\d{2})\s*(?:-|to|–)\s*((?:19|20)\d{2})\b");
    if let Some(c) = YEARS.captures(&t)
        && let (Some(a), Some(b)) = (num(&c[1]), num(&c[2]))
        && a < b
        && b - a <= 80
    {
        let mut p = PackInfo::new(PackScope::Show, Medium, format!("years {a}-{b}"));
        p.from = Some(a);
        p.to = Some(b);
        return p;
    }
    re!(SINGLE_EP, r"(?i)\bS\d{1,2}\s*E\d{1,3}\b|\b\d{1,2}x\d{2}\b");
    re!(DATE, r"\b(?:19|20)\d{2}[ -]\d{2}[ -]\d{2}\b");
    let names_one = SINGLE_EP.is_match(&t) || DATE.is_match(&t);
    if kind == PackKind::Radio && !names_one {
        re!(
            SERIES_ONE,
            r"(?i)\b(?:series|season|saison|staffel|temporada)\s*(\d{1,3})\b|\bS(\d{1,2})\b"
        );
        if let Some(c) = SERIES_ONE.captures(&t)
            && let Some(n) = c.get(1).or_else(|| c.get(2)).and_then(|m| num(m.as_str()))
        {
            let mut p = PackInfo::new(
                PackScope::Series,
                Medium,
                format!("\"{}\" without an episode", c[0].trim()),
            );
            p.from = Some(n);
            p.to = Some(n);
            return p;
        }
    }
    if let Some(size) = size
        && !names_one
    {
        let typical = kind.typical_size();
        if size >= typical.saturating_mul(3) {
            let mut p = PackInfo::new(
                match kind {
                    PackKind::Radio => PackScope::Series,
                    PackKind::Audiobook => PackScope::Collection,
                },
                Low,
                "size is three times a typical single item or more",
            );
            p.count = u32::try_from(size / typical.max(1)).ok();
            return p;
        }
    }
    PackInfo::new(
        PackScope::Single,
        if names_one { High } else { Medium },
        "one item",
    )
}

/// How a pack fits what is wanted in the scope searched.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PackCoverage {
    /// Wanted items in the scope (book series, radio series, show).
    pub wanted: u32,
    /// Wanted items the release names.
    pub covers: u32,
    /// Items it names that are already in the library or queued.
    pub already_have: u32,
}

impl PackCoverage {
    /// Share of the wanted items the release covers, 0 to 1 (0 when nothing is wanted).
    pub fn ratio(&self) -> f32 {
        if self.wanted == 0 {
            0.0
        } else {
            self.covers.min(self.wanted) as f32 / self.wanted as f32
        }
    }

    /// Every wanted item in the scope.
    pub fn is_full(&self) -> bool {
        self.wanted > 0 && self.covers >= self.wanted
    }

    /// A partial pack covering fewer than three wanted items is shown but never preferred.
    pub fn may_be_preferred(&self) -> bool {
        self.is_full() || self.covers >= 3
    }
}

/// Sort key for releases of one scope search, higher first: preferable packs first, then
/// coverage, then an exact scope match, then the quality profile's score, then no video words,
/// then seeders. A single complete pack therefore beats several partial ones.
pub fn pack_rank(
    info: &PackInfo,
    coverage: &PackCoverage,
    wanted_scope: PackScope,
    quality_score: i64,
    video: bool,
    seeders: u32,
) -> (bool, u32, bool, i64, bool, u32) {
    let exact = info.scope == wanted_scope;
    (
        coverage.may_be_preferred() && !video,
        (coverage.ratio() * 1000.0) as u32,
        exact,
        quality_score,
        !video,
        seeders,
    )
}

#[cfg(test)]
mod tests {
    use super::PackKind::{Audiobook, Radio};
    use super::PackScope::{Collection, Range, Series, Show, Single};
    use super::*;

    const MB: u64 = 1024 * 1024;

    fn c(title: &str, kind: PackKind) -> (PackScope, Option<u32>, Option<u32>, Option<u32>) {
        let p = classify_pack(title, None, kind);
        (p.scope, p.from, p.to, p.count)
    }

    /// Title, kind, then the expected scope, from, to and count.
    type Case = (
        &'static str,
        PackKind,
        PackScope,
        Option<u32>,
        Option<u32>,
        Option<u32>,
    );

    /// Real-world shaped titles (radio and audiobooks, packs and single items, English and
    /// not): scope, from, to, count.
    #[test]
    fn classifies_titles() {
        let table: &[Case] = &[
            (
                "Old Harry's Game - Complete Series 1-7 (BBC Radio 4)",
                Radio,
                Range,
                Some(1),
                Some(7),
                Some(7),
            ),
            (
                "Old.Harrys.Game.Complete.Series.MP3",
                Radio,
                Show,
                None,
                None,
                None,
            ),
            (
                "Hancock's Half Hour - The Complete Archive",
                Radio,
                Show,
                None,
                None,
                None,
            ),
            (
                "The Navy Lark Complete Series 3",
                Radio,
                Series,
                Some(3),
                Some(3),
                None,
            ),
            (
                "Cabin Pressure Series 1-4 [MP3]",
                Radio,
                Range,
                Some(1),
                Some(4),
                Some(4),
            ),
            (
                "Cabin Pressure Series 1 to 4",
                Radio,
                Range,
                Some(1),
                Some(4),
                Some(4),
            ),
            (
                "The News Quiz S01-S05 MP3",
                Radio,
                Range,
                Some(1),
                Some(5),
                Some(5),
            ),
            ("Just a Minute S10-S12", Radio, Range, Some(10), Some(12), Some(3)),
            (
                "Seasons 1-4 of The Unbelievable Truth",
                Radio,
                Range,
                Some(1),
                Some(4),
                Some(4),
            ),
            (
                "Round the Horne 1965-1968",
                Radio,
                Show,
                Some(1965),
                Some(1968),
                None,
            ),
            (
                "I'm Sorry I Haven't a Clue 1972 to 2019",
                Radio,
                Show,
                Some(1972),
                Some(2019),
                None,
            ),
            ("The Goon Show 20 episodes", Radio, Series, None, None, Some(20)),
            ("Dead Ringers 12 Programmes", Radio, Series, None, None, Some(12)),
            (
                "The Archers Omnibus 2026-11-08",
                Radio,
                Collection,
                None,
                None,
                None,
            ),
            (
                "Mornington Crescent 1-12 of 12",
                Radio,
                Series,
                Some(1),
                Some(12),
                Some(12),
            ),
            (
                "Mornington Crescent 1-6 of 12",
                Radio,
                Range,
                Some(1),
                Some(6),
                Some(6),
            ),
            ("Cabin Pressure Series 2", Radio, Series, Some(2), Some(2), None),
            ("Cabin Pressure S02 MP3", Radio, Series, Some(2), Some(2), None),
            ("The News Quiz S20E03 MP3-GRP", Radio, Single, None, None, None),
            ("The.News.Quiz.S20E03.AAC-GRP", Radio, Single, None, None, None),
            ("The Archers 2026-11-04", Radio, Single, None, None, None),
            ("The Archers 2026 11 04", Radio, Single, None, None, None),
            (
                "Desert Island Discs - Episode title",
                Radio,
                Single,
                None,
                None,
                None,
            ),
            ("In Our Time 3x05", Radio, Single, None, None, None),
            (
                "Le Masque et la Plume Saison 3 MP3",
                Radio,
                Series,
                Some(3),
                Some(3),
                None,
            ),
            (
                "Die Drei Fragezeichen Folgen 1-50",
                Radio,
                Range,
                Some(1),
                Some(50),
                Some(50),
            ),
            ("Hörspiel Staffel 2", Radio, Series, Some(2), Some(2), None),
            (
                "The Goon Show Episodes 1-12",
                Radio,
                Range,
                Some(1),
                Some(12),
                Some(12),
            ),
            (
                "The Hitchhiker's Guide Radio Series Box Set",
                Radio,
                Collection,
                None,
                None,
                None,
            ),
            (
                "The Hitchhiker's Guide to the Galaxy Trilogy",
                Radio,
                Collection,
                None,
                None,
                Some(3),
            ),
            (
                "Terry Pratchett - Discworld Books 1-5",
                Audiobook,
                Range,
                Some(1),
                Some(5),
                Some(5),
            ),
            (
                "Terry Pratchett - Discworld Book 1 to 5 (Unabridged)",
                Audiobook,
                Range,
                Some(1),
                Some(5),
                Some(5),
            ),
            (
                "Discworld #1-12 M4B",
                Audiobook,
                Range,
                Some(1),
                Some(12),
                Some(12),
            ),
            (
                "Discworld #1 - #12",
                Audiobook,
                Range,
                Some(1),
                Some(12),
                Some(12),
            ),
            ("Discworld Vol 1-6", Audiobook, Range, Some(1), Some(6), Some(6)),
            (
                "Discworld Volumes 7-9",
                Audiobook,
                Range,
                Some(7),
                Some(9),
                Some(3),
            ),
            (
                "The Expanse Books 1 & 2",
                Audiobook,
                Range,
                Some(1),
                Some(2),
                Some(2),
            ),
            (
                "Harry Potter Complete Collection (Stephen Fry)",
                Audiobook,
                Collection,
                None,
                None,
                None,
            ),
            (
                "Harry Potter - Complete Series",
                Audiobook,
                Series,
                None,
                None,
                None,
            ),
            (
                "The Wheel of Time Complete Saga",
                Audiobook,
                Series,
                None,
                None,
                None,
            ),
            (
                "Jane Austen - Complete Novels",
                Audiobook,
                Collection,
                None,
                None,
                None,
            ),
            ("Sherlock Holmes Box Set", Audiobook, Collection, None, None, None),
            (
                "Sherlock Holmes Boxed Set",
                Audiobook,
                Collection,
                None,
                None,
                None,
            ),
            ("Sherlock Holmes Boxset", Audiobook, Collection, None, None, None),
            (
                "The Lord of the Rings Omnibus",
                Audiobook,
                Collection,
                None,
                None,
                None,
            ),
            (
                "The Millennium Trilogy",
                Audiobook,
                Collection,
                None,
                None,
                Some(3),
            ),
            ("The Raj Quartet", Audiobook, Collection, None, None, Some(4)),
            (
                "Science Fiction Anthology 2020",
                Audiobook,
                Collection,
                None,
                None,
                None,
            ),
            (
                "P G Wodehouse 25 Audiobooks",
                Audiobook,
                Collection,
                None,
                None,
                Some(25),
            ),
            (
                "Agatha Christie 1-10 of 66",
                Audiobook,
                Range,
                Some(1),
                Some(10),
                Some(10),
            ),
            (
                "Brandon Sanderson - Mistborn Parts 1-3",
                Audiobook,
                Range,
                Some(1),
                Some(3),
                Some(3),
            ),
            (
                "Terry Pratchett - Mort (Unabridged) M4B",
                Audiobook,
                Single,
                None,
                None,
                None,
            ),
            ("Terry Pratchett - Mort 1987", Audiobook, Single, None, None, None),
            (
                "Andy Weir - Project Hail Mary [2021] MP3 64kbps",
                Audiobook,
                Single,
                None,
                None,
                None,
            ),
            ("Stephen King - 11 22 63", Audiobook, Single, None, None, None),
            ("George Orwell - 1984", Audiobook, Single, None, None, None),
            (
                "Ken Follett - Fall of Giants Book 1",
                Audiobook,
                Single,
                None,
                None,
                None,
            ),
            (
                "Patrick O'Brian - Master and Commander (Aubrey-Maturin 1)",
                Audiobook,
                Single,
                None,
                None,
                None,
            ),
            (
                "Michel Bussi - Nymphéas noirs",
                Audiobook,
                Single,
                None,
                None,
                None,
            ),
            (
                "Stieg Larsson - Män som hatar kvinnor",
                Audiobook,
                Single,
                None,
                None,
                None,
            ),
            (
                "Cixin Liu - The Three-Body Problem",
                Audiobook,
                Single,
                None,
                None,
                None,
            ),
            (
                "The Goon Show 1951 to 1960",
                Radio,
                Show,
                Some(1951),
                Some(1960),
                None,
            ),
        ];
        assert!(table.len() >= 60, "{}", table.len());
        for (title, kind, scope, from, to, count) in table {
            assert_eq!(
                c(title, *kind),
                (*scope, *from, *to, *count),
                "{title}: {:?}",
                classify_pack(title, None, *kind)
            );
        }
    }

    #[test]
    fn size_decides_when_the_words_do_not() {
        let p = classify_pack("Some Show MP3", Some(400 * MB), Radio);
        assert_eq!(
            (p.scope, p.confidence, p.count),
            (Series, PackConfidence::Low, Some(10))
        );
        let p = classify_pack("Some Show MP3", Some(30 * MB), Radio);
        assert_eq!(p.scope, Single);
        // A named episode is one item, whatever its size.
        assert_eq!(
            classify_pack("Some Show S01E01 FLAC", Some(900 * MB), Radio).scope,
            Single
        );
        let p = classify_pack("Author - Book", Some(3000 * MB), Audiobook);
        assert_eq!((p.scope, p.count), (Collection, Some(6)));
    }

    #[test]
    fn coverage_and_rank() {
        let full = PackCoverage {
            wanted: 12,
            covers: 12,
            already_have: 0,
        };
        let part = PackCoverage {
            wanted: 12,
            covers: 2,
            already_have: 1,
        };
        assert!(full.is_full() && full.may_be_preferred());
        assert!(!part.may_be_preferred());
        assert!((part.ratio() - 2.0 / 12.0).abs() < 1e-6);
        assert_eq!(PackCoverage::default().ratio(), 0.0);
        let show = classify_pack("X Complete Series", None, Radio);
        let range = classify_pack("X Series 1-2", None, Radio);
        let a = pack_rank(&show, &full, Show, 0, false, 1);
        let b = pack_rank(&range, &part, Show, 100, false, 500);
        assert!(a > b, "a single complete pack beats a partial one");
        let v = pack_rank(&show, &full, Show, 0, true, 1);
        assert!(a > v, "video words lose");
        assert!(show.includes(4) && range.includes(2) && !range.includes(3));
    }
}
