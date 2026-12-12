//! Fuzzy ranking shared by `Ctrl-R`, `xsh history search`, and the palette.

use nucleo_matcher::pattern::{Atom, AtomKind, CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};

/// A fuzzy match with its input index, score, and matched character positions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RankedMatch {
    /// Index of the matched item in the input slice.
    pub index: usize,
    /// Match score (higher is better; `0` when the query is empty).
    pub score: u32,
    /// Sorted, deduplicated 0-based Unicode scalar positions matched in the item.
    pub positions: Vec<u32>,
}

/// Ranks `items` against `query`, best match first; ties keep input order.
///
/// Returns indices into `items`. An empty query matches everything in order.
///
/// ```
/// let items = ["git status", "cargo test", "git stash"];
/// assert_eq!(rushy_history::fuzzy::rank("gst", &items).first(), Some(&0));
/// ```
#[must_use]
pub fn rank<T: AsRef<str>>(query: &str, items: &[T]) -> Vec<usize> {
    if query.trim().is_empty() {
        return (0..items.len()).collect();
    }
    let mut matcher = Matcher::new(Config::DEFAULT);
    let pattern = Pattern::parse(query, CaseMatching::Ignore, Normalization::Smart);
    let mut buf = Vec::new();
    let mut scored: Vec<(usize, u32)> = items
        .iter()
        .enumerate()
        .filter_map(|(i, s)| {
            pattern
                .score(Utf32Str::new(s.as_ref(), &mut buf), &mut matcher)
                .map(|score| (i, score))
        })
        .collect();
    scored.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    scored.into_iter().map(|(i, _)| i).collect()
}

/// Like [`rank`], returning scores and matched character indices for UI
/// highlighting.
///
/// ```
/// let items = ["git status", "cargo test"];
/// let hits = rushy_history::fuzzy::rank_with_indices("gst", &items);
/// assert_eq!(hits[0].index, 0);
/// assert!(!hits[0].positions.is_empty());
/// ```
#[must_use]
pub fn rank_with_indices<T: AsRef<str>>(query: &str, items: &[T]) -> Vec<RankedMatch> {
    if query.trim().is_empty() {
        return (0..items.len())
            .map(|index| RankedMatch {
                index,
                score: 0,
                positions: Vec::new(),
            })
            .collect();
    }
    let mut matcher = Matcher::new(Config::DEFAULT);
    let pattern = Pattern::parse(query, CaseMatching::Ignore, Normalization::Smart);
    let mut buf = Vec::new();
    let mut scratch = Vec::new();
    let mut scored: Vec<RankedMatch> = items
        .iter()
        .enumerate()
        .filter_map(|(index, s)| {
            scratch.clear();
            let score = pattern.indices(
                Utf32Str::new(s.as_ref(), &mut buf),
                &mut matcher,
                &mut scratch,
            )?;
            scratch.sort_unstable();
            scratch.dedup();
            Some(RankedMatch {
                index,
                score,
                positions: scratch.clone(),
            })
        })
        .collect();
    scored.sort_by(|a, b| b.score.cmp(&a.score).then(a.index.cmp(&b.index)));
    scored
}

/// Like [`rank`], but `query` is taken as typed: it has no search syntax
/// (`^`, `$`, `!`, `'`), and a space is part of it. For completing a word,
/// where such characters belong to names (`--force`, `$HOME`, `my file`).
///
/// ```
/// let items = ["Desktop", "Downloads", "Documents"];
/// assert_eq!(rushy_history::fuzzy::rank_literal("dwn", &items), vec![1]);
/// ```
#[must_use]
pub fn rank_literal<T: AsRef<str>>(query: &str, items: &[T]) -> Vec<usize> {
    if query.is_empty() {
        return (0..items.len()).collect();
    }
    let mut matcher = Matcher::new(Config::DEFAULT);
    let atom = Atom::new(
        query,
        CaseMatching::Ignore,
        Normalization::Smart,
        AtomKind::Fuzzy,
        false,
    );
    let mut buf = Vec::new();
    let mut scored: Vec<(usize, u16)> = items
        .iter()
        .enumerate()
        .filter_map(|(i, s)| {
            atom.score(Utf32Str::new(s.as_ref(), &mut buf), &mut matcher)
                .map(|score| (i, score))
        })
        .collect();
    scored.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    scored.into_iter().map(|(i, _)| i).collect()
}
