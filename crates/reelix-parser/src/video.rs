//! Video releases, which are never radio or audiobooks.

/// Video rips: codec, resolution, source or container words in the title (not `mp4`, which
/// audio releases use too).
pub fn is_video_release(title: &str) -> bool {
    re!(
        VIDEO,
        r"(?i)(?:^|[^a-z0-9])(x264|x265|h\.?264|h\.?265|hevc|avc|xvid|divx|1080[pi]|720p|2160p|480p|576p|4k|uhd|blu-?ray|bdrip|brrip|web-?dl|web-?rip|hdtv|dvd(?:rip|9|5)?|mkv|avi|m2ts)(?:$|[^a-z0-9])"
    );
    VIDEO.is_match(title)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_rips_are_spotted() {
        for t in [
            "Old Harry's Game S01E01 720p WEB-DL",
            "The Navy Lark 1080p",
            "Cabin.Pressure.x264-GRP",
            "Show HDTV XviD",
            "Show.S01.BluRay",
            "Show DVDRip",
            "Show (mkv)",
            "Show HEVC",
        ] {
            assert!(is_video_release(t), "{t}");
        }
        for t in [
            "Old Harry's Game S01E01 MP3",
            "Mort M4B 64kbps",
            "The Archers 2026-11-04 AAC",
            "Avengers Assemble audio drama",
        ] {
            assert!(!is_video_release(t), "{t}");
        }
    }
}
