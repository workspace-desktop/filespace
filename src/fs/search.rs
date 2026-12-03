//! Fuzzy name matching used by the filter box, GoTo, the command palette, and options search.

use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};

/// Reusable fuzzy matcher (wraps nucleo-matcher). Case-insensitive, smart about path separators.
///
/// The parsed pattern is cached, so scoring many haystacks against the same pattern only
/// parses it once. Pattern syntax follows fzf: whitespace separates terms that must all match,
/// `'foo` = substring, `^foo` = prefix, `foo$` = suffix, `!foo` = exclude.
pub struct Fuzzy {
    matcher: Matcher,
    pattern_src: String,
    pattern: Pattern,
    buf: Vec<char>,
    idx: Vec<u32>,
}

impl Default for Fuzzy {
    fn default() -> Self {
        Fuzzy {
            matcher: Matcher::new(Config::DEFAULT),
            pattern_src: String::new(),
            pattern: Pattern::default(),
            buf: Vec::new(),
            idx: Vec::new(),
        }
    }
}

impl Fuzzy {
    fn prepare(&mut self, pattern: &str, haystack: &str) {
        if self.pattern_src != pattern {
            self.pattern = Pattern::parse(pattern, CaseMatching::Ignore, Normalization::Smart);
            self.pattern_src.clear();
            self.pattern_src.push_str(pattern);
        }
        // Path-aware bonuses ('/' boundaries) when the haystack looks like a path.
        let want = if haystack.contains('/') {
            Config::DEFAULT.match_paths()
        } else {
            Config::DEFAULT
        };
        if self.matcher.config != want {
            self.matcher.config = want;
        }
    }

    /// Score `haystack` against `pattern`; `None` = no match. Empty pattern matches everything with score 0.
    pub fn score(&mut self, pattern: &str, haystack: &str) -> Option<u32> {
        if pattern.trim().is_empty() {
            return Some(0);
        }
        self.prepare(pattern, haystack);
        let hay = Utf32Str::new(haystack, &mut self.buf);
        self.pattern.score(hay, &mut self.matcher)
    }

    /// Like `score` but also returns matched char indices (for highlighting).
    /// Indices are char (not byte) offsets into `haystack`, sorted and deduplicated.
    pub fn indices(&mut self, pattern: &str, haystack: &str) -> Option<(u32, Vec<usize>)> {
        if pattern.trim().is_empty() {
            return Some((0, Vec::new()));
        }
        self.prepare(pattern, haystack);
        self.idx.clear();
        let hay = Utf32Str::new(haystack, &mut self.buf);
        let score = self
            .pattern
            .indices(hay, &mut self.matcher, &mut self.idx)?;
        self.idx.sort_unstable();
        self.idx.dedup();
        Some((score, self.idx.iter().map(|&i| i as usize).collect()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_pattern_matches_everything() {
        let mut f = Fuzzy::default();
        assert_eq!(f.score("", "anything"), Some(0));
        assert_eq!(f.score("   ", "anything"), Some(0));
        assert_eq!(f.indices("", "x"), Some((0, vec![])));
    }

    #[test]
    fn matches_case_insensitively() {
        let mut f = Fuzzy::default();
        assert!(f.score("readme", "README.md").is_some());
        assert!(f.score("ReadMe", "readme.md").is_some());
        assert!(f.score("rdm", "README.md").is_some());
        assert!(f.score("xyz", "README.md").is_none());
    }

    #[test]
    fn better_matches_score_higher() {
        let mut f = Fuzzy::default();
        let exact = f.score("main", "main.rs").unwrap();
        let scattered = f.score("main", "my_animation.rs").unwrap();
        assert!(exact > scattered, "{exact} vs {scattered}");
    }

    #[test]
    fn multiple_terms_must_all_match() {
        let mut f = Fuzzy::default();
        assert!(f.score("foo bar", "bar_foo.txt").is_some());
        assert!(f.score("foo baz", "bar_foo.txt").is_none());
    }

    #[test]
    fn indices_are_sorted_char_offsets() {
        let mut f = Fuzzy::default();
        let (_, idx) = f.indices("ac", "abc").unwrap();
        assert_eq!(idx, vec![0, 2]);
        // non-ASCII: char offsets, not byte offsets
        let (_, idx) = f.indices("ü", "aüb").unwrap();
        assert_eq!(idx, vec![1]);
        // repeated terms do not produce duplicate indices
        let (_, idx) = f.indices("ab ab", "ab").unwrap();
        assert_eq!(idx, vec![0, 1]);
        assert!(f.indices("zz", "abc").is_none());
    }

    #[test]
    fn pattern_cache_follows_pattern_changes() {
        let mut f = Fuzzy::default();
        assert!(f.score("abc", "abc").is_some());
        assert!(f.score("xyz", "abc").is_none());
        assert!(f.score("abc", "abc").is_some());
    }

    #[test]
    fn path_haystacks() {
        let mut f = Fuzzy::default();
        assert!(f.score("src/main", "src/main.rs").is_some());
        assert!(f.score("smr", "src/main.rs").is_some());
    }
}
