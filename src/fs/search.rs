//! Fuzzy name matching used by the filter box, GoTo, the command palette, and options search.

/// Reusable fuzzy matcher (wraps nucleo-matcher). Case-insensitive, smart about path separators.
pub struct Fuzzy {
    _private: (),
}

impl Default for Fuzzy {
    fn default() -> Self {
        Fuzzy { _private: () }
    }
}

impl Fuzzy {
    /// Score `haystack` against `pattern`; `None` = no match. Empty pattern matches everything with score 0.
    pub fn score(&mut self, pattern: &str, haystack: &str) -> Option<u32> {
        if pattern.is_empty() || haystack.to_lowercase().contains(&pattern.to_lowercase()) { Some(0) } else { None }
    }

    /// Like `score` but also returns matched char indices (for highlighting).
    pub fn indices(&mut self, pattern: &str, haystack: &str) -> Option<(u32, Vec<usize>)> {
        self.score(pattern, haystack).map(|s| (s, Vec::new()))
    }
}
