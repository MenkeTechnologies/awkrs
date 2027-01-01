//! Regular expressions with POSIX leftmost-**longest** matching.
//!
//! gawk, mawk and one-true-awk all return, among the matches that start
//! leftmost, the longest one: `match("foobar", /foo|foobar/)` sets `RLENGTH` to
//! 6. Rust's engine is leftmost-*first* — it takes the alternative written first
//! and answers 3 — so it agrees only when a pattern can match at a given start
//! in one way, or when greed alone finds the longest way.
//!
//! [`AwkRegex`] asks the leftmost-first engine where the match starts (both
//! rules agree on that) and, for the patterns where the end can differ, runs a
//! second engine anchored at that start which considers every match and keeps
//! the last. Patterns that [`greedy_is_longest`] clears never build it.

use crate::runtime::utf8_char_len;
use regex_automata::meta::{Config, Regex};
use regex_automata::util::syntax;
use regex_automata::util::{captures::Captures as Slots, prefilter::Prefilter};
use regex_automata::{Anchored, Input, MatchKind};
use regex_syntax::hir::{Hir, HirKind};

/// A compiled awk regular expression over byte strings.
#[derive(Clone, Debug)]
pub struct AwkRegex {
    first: Regex,
    /// Reports the longest match from an anchored start; `None` when `first`
    /// already does.
    longest: Option<Regex>,
    /// `.` and the classes work on UTF-8 characters rather than bytes.
    unicode: bool,
    /// Pattern length when matches from one start can differ in length, else 0;
    /// see [`Self::may_grow`].
    lookahead: usize,
}

/// One match: a byte range of the subject.
#[derive(Clone, Copy, Debug)]
pub struct Match<'h> {
    hay: &'h [u8],
    start: usize,
    end: usize,
}

impl<'h> Match<'h> {
    /// Byte offset of the match in the subject.
    pub fn start(&self) -> usize {
        self.start
    }
    /// Byte offset just past the match.
    pub fn end(&self) -> usize {
        self.end
    }
    /// The matched text.
    pub fn as_bytes(&self) -> &'h [u8] {
        &self.hay[self.start..self.end]
    }
    /// True for a match of the empty string.
    pub fn is_empty(&self) -> bool {
        self.start == self.end
    }
}

/// One match with its parenthesized subexpressions; group 0 is the whole match.
pub struct Captures<'h> {
    hay: &'h [u8],
    slots: Slots,
}

impl<'h> Captures<'h> {
    /// Subexpression `i`, or `None` when it took no part in the match.
    pub fn get(&self, i: usize) -> Option<Match<'h>> {
        self.slots.get_group(i).map(|g| Match {
            hay: self.hay,
            start: g.start,
            end: g.end,
        })
    }
    /// Number of groups in the pattern, counting group 0.
    #[allow(clippy::len_without_is_empty)]
    pub fn len(&self) -> usize {
        self.slots.group_len()
    }
}

impl AwkRegex {
    /// Compile `pattern`, already in Rust's syntax. `.` matches a newline, as in
    /// every awk.
    pub fn new(pattern: &str, ignore_case: bool, unicode: bool) -> Result<Self, String> {
        let hir = syntax::parse_with(
            pattern,
            &syntax::Config::new()
                .unicode(unicode)
                .utf8(false)
                .case_insensitive(ignore_case)
                .dot_matches_new_line(true),
        )
        .map_err(|e| e.to_string())?;
        let build = |config: Config| {
            Regex::builder()
                .configure(config.utf8_empty(false))
                .build_from_hir(&hir)
                .map_err(|e| e.to_string())
        };
        // gawk 5.4 has minimal quantifiers (`a+?`); a pattern using one asks for
        // the shortest match there, not the longest.
        let longest = if greedy_is_longest(&hir) || has_minimal(&hir) {
            None
        } else {
            Some(build(
                Config::new()
                    .match_kind(MatchKind::All)
                    .auto_prefilter(false),
            )?)
        };
        // The engine's own literal strategies include one that looks for the
        // text every match ends with and searches backwards from there. When
        // matches vary in length it can miss the leftmost start (`c|acc` style:
        // `([a-m].)?c` on `zacc` came out as the last `c`), so those patterns
        // are only given the prefilter on what a match starts with.
        let first = if one_length(&hir) {
            Config::new()
        } else {
            Config::new()
                .auto_prefilter(false)
                .prefilter(Prefilter::from_hir_prefix(MatchKind::LeftmostFirst, &hir))
        };
        Ok(Self {
            first: build(first)?,
            longest,
            unicode,
            lookahead: if one_length(&hir) { 0 } else { pattern.len() },
        })
    }

    /// Whether a match that ends `remaining` bytes before the end of a partially
    /// read buffer could turn out longer once more input arrives. gawk's
    /// `rsrescan` uses the same estimate: a pattern that can vary in length,
    /// closer to the end than the pattern is long.
    pub fn may_grow(&self, remaining: usize) -> bool {
        remaining < self.lookahead
    }

    /// Whether the pattern matches anywhere in `hay`.
    pub fn is_match(&self, hay: &[u8]) -> bool {
        self.first.is_match(hay)
    }

    /// The leftmost-longest match in `hay`.
    pub fn find<'h>(&self, hay: &'h [u8]) -> Option<Match<'h>> {
        self.find_at(hay, 0)
    }

    /// The leftmost-longest match starting at or after `at`. Anchors and word
    /// boundaries still see the text before `at`.
    pub fn find_at<'h>(&self, hay: &'h [u8], at: usize) -> Option<Match<'h>> {
        let first = self.first.search(&Input::new(hay).range(at..))?;
        let longest = self
            .longest
            .as_ref()
            .and_then(|re| re.search(&anchored_at(hay, first.start())));
        Some(Match {
            hay,
            start: first.start(),
            end: longest.unwrap_or(first).end(),
        })
    }

    /// [`Self::find_at`], with the subexpressions.
    pub fn captures_at<'h>(&self, hay: &'h [u8], at: usize) -> Option<Captures<'h>> {
        let mut slots = self.first.create_captures();
        match &self.longest {
            None => self
                .first
                .search_captures(&Input::new(hay).range(at..), &mut slots),
            Some(re) => {
                let start = self.first.search(&Input::new(hay).range(at..))?.start();
                re.search_captures(&anchored_at(hay, start), &mut slots);
            }
        }
        slots.is_match().then_some(Captures { hay, slots })
    }

    /// Every successive match, left to right.
    pub fn find_iter<'r, 'h: 'r>(&'r self, hay: &'h [u8]) -> impl Iterator<Item = Match<'h>> + 'r {
        self.successive(hay, move |at| self.find_at(hay, at), |m| *m)
    }

    /// Every successive match with its subexpressions, left to right.
    pub fn captures_iter<'r, 'h: 'r>(
        &'r self,
        hay: &'h [u8],
    ) -> impl Iterator<Item = Captures<'h>> + 'r {
        self.successive(
            hay,
            move |at| self.captures_at(hay, at),
            |c| c.get(0).expect("group 0 always present"),
        )
    }

    /// Repeat `search` from the end of each match. An empty match right where
    /// the previous match ended is not one — the scan moves on by a character
    /// and searches again, so `gsub(/x*/, "-", "abc")` gives `-a-b-c-`.
    fn successive<'r, 'h: 'r, T: 'r>(
        &'r self,
        hay: &'h [u8],
        search: impl Fn(usize) -> Option<T> + 'r,
        whole: impl Fn(&T) -> Match<'h> + 'r,
    ) -> impl Iterator<Item = T> + 'r {
        let mut prev_end = None;
        std::iter::from_fn(move || {
            let mut found = search(prev_end.unwrap_or(0))?;
            let m = whole(&found);
            if m.is_empty() && prev_end == Some(m.end) {
                if m.end >= hay.len() {
                    return None;
                }
                let step = if self.unicode {
                    utf8_char_len(&hay[m.end..])
                } else {
                    1
                };
                found = search(m.end + step)?;
            }
            prev_end = Some(whole(&found).end);
            Some(found)
        })
    }
}

/// A search of `hay` that can only match at `start`.
fn anchored_at(hay: &[u8], start: usize) -> Input<'_> {
    Input::new(hay).range(start..).anchored(Anchored::Yes)
}

/// Whether all matches of `h` from one start have the same length.
fn one_length(h: &Hir) -> bool {
    match h.kind() {
        HirKind::Empty | HirKind::Literal(_) | HirKind::Class(_) | HirKind::Look(_) => true,
        HirKind::Capture(c) => one_length(&c.sub),
        HirKind::Concat(parts) => parts.iter().all(one_length),
        HirKind::Repetition(r) => r.max == Some(r.min) && one_length(&r.sub),
        HirKind::Alternation(_) => {
            let p = h.properties();
            p.minimum_len().is_some() && p.minimum_len() == p.maximum_len()
        }
    }
}

/// Whether the leftmost-first match of `h` is certainly the longest one: at most
/// one part of it varies in length, and that part is a greedy repetition, whose
/// first successful count is its largest. Two varying parts are enough to
/// differ: on `ab`, `a?(ab)?` greedily takes `a` and stops.
fn greedy_is_longest(h: &Hir) -> bool {
    one_length(h)
        || match h.kind() {
            HirKind::Capture(c) => greedy_is_longest(&c.sub),
            HirKind::Repetition(r) => r.greedy && one_length(&r.sub),
            HirKind::Concat(parts) => {
                let mut varying = parts.iter().filter(|p| !one_length(p));
                varying.next().is_some_and(greedy_is_longest) && varying.next().is_none()
            }
            _ => false,
        }
}

/// Whether `h` uses a minimal (`*?`, `+?`, `??`) quantifier.
fn has_minimal(h: &Hir) -> bool {
    match h.kind() {
        HirKind::Repetition(r) => !r.greedy || has_minimal(&r.sub),
        HirKind::Capture(c) => has_minimal(&c.sub),
        HirKind::Concat(parts) | HirKind::Alternation(parts) => parts.iter().any(has_minimal),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::AwkRegex;

    fn re(pattern: &str) -> AwkRegex {
        AwkRegex::new(pattern, false, true).unwrap()
    }

    fn span(pattern: &str, hay: &str) -> Option<(usize, usize)> {
        re(pattern)
            .find(hay.as_bytes())
            .map(|m| (m.start(), m.end()))
    }

    /// Spans printed by gawk 5.4.1 as `RSTART - 1` and `RSTART - 1 + RLENGTH`.
    #[test]
    fn find_is_leftmost_longest() {
        for (pattern, hay, want) in [
            ("foo|foobar", "xfoobar", (1, 7)),
            ("a?(ab)?", "ab", (0, 2)),
            ("(a|ab)(c|bcd)", "abcd", (0, 4)),
            ("x*|b", "b", (0, 1)),
            ("(a|ab|abc)*d?", "abcabd", (0, 6)),
            ("^(a|ab)|abc$", "abc", (0, 3)),
            ("a+b?", "aab", (0, 3)),
            // Every match ends in `c`, and the leftmost one is not the one that
            // ends at the first `c` with nothing before it.
            ("([a-m].)?c", "zacc", (1, 4)),
            ("[a-b]bb|b", "zabb", (1, 4)),
            ("(ca)?[ab]", "ccaacb", (1, 4)),
        ] {
            assert_eq!(span(pattern, hay), Some(want), "{pattern} on {hay}");
        }
    }

    /// A minimal quantifier keeps the shortest match (gawk 5.4.1:
    /// `match("aab", "a+?")` sets `RLENGTH` to 1).
    #[test]
    fn minimal_quantifiers_stay_minimal() {
        assert_eq!(span("a+?", "aab"), Some((0, 1)));
    }

    #[test]
    fn longest_engine_is_built_only_when_the_end_can_differ() {
        for p in ["[0-9]+", "ab|cd", "^a*$", "(x)y+z", "[[:space:]]"] {
            assert!(re(p).longest.is_none(), "{p}");
        }
        for p in ["a|ab", "a?(ab)?", "(a|ab)*"] {
            assert!(re(p).longest.is_some(), "{p}");
        }
    }

    /// Empty matches fall between characters, not inside them.
    #[test]
    fn empty_matches_step_by_character() {
        let starts = |re: &AwkRegex, hay: &str| -> Vec<usize> {
            re.find_iter(hay.as_bytes()).map(|m| m.start()).collect()
        };
        assert_eq!(starts(&re("x*"), "é€"), [0, 2, 5]);
        let bytes = AwkRegex::new("x*", false, false).unwrap();
        assert_eq!(starts(&bytes, "é"), [0, 1, 2]);
    }
}
