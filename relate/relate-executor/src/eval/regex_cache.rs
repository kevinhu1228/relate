//! The compiled-pattern cache behind `=~` (LABS-1478) and
//! `string.regexReplace` (REL8-618).
//!
//! A regex compile costs microseconds to tens of microseconds; the match it
//! feeds costs tens of nanoseconds. `WHERE n.name =~ $p` used to compile on
//! every row. Compilation is a pure function of the pattern text — no row,
//! no snapshot, no clock — so the memo needs no stage scope: a small
//! per-thread table of recently used patterns, found by comparing the
//! pattern text itself (a short memcmp, no hash of the input, which would
//! cost as much as it saves). The "key" is the one constant a statement
//! binds.
//!
//! An invalid pattern is never cached: every evaluation that reaches it
//! fails exactly as before. A pattern whose program is past the cached
//! budget is remembered as such (no program retained), so it skips the
//! failed budgeted compile and pays only the one default-limit compile.

use std::borrow::Cow;
use std::cell::RefCell;
use std::num::NonZeroUsize;

use crate::eval::regex_dialect::java_defaults;
use crate::recency::RecencySlots;

use regex::{Regex, RegexBuilder};
use relate_core::{Error, Result};

/// Longest pattern text that is cached.
const MAX_CACHED_PATTERN_BYTES: usize = 1024;
/// Compiled-program budget for a cached pattern: it bounds both the compiled
/// NFA and the lazy-DFA match cache (which defaults to 2 MiB per pattern),
/// so the eight cached patterns a connection thread can pin after the
/// statement stay within a few MiB.
const MAX_CACHED_PROGRAM_BYTES: usize = 256 * 1024;

/// Patterns kept per thread. A statement binds a handful of `=~` patterns;
/// past this the oldest is dropped, so a stream of distinct dynamic
/// patterns costs one compile each, as before, and never grows the table.
const CACHED_PATTERNS: usize = 8;

/// The compiled-pattern table: one bounded-recency [`RecencySlots`]
/// over the repo's shared policy — the back holds the recently used
/// pattern, the front is the eviction victim — carrying this cache's
/// own slot type; recency and eviction live in the shared table, never
/// here.
struct PatternCache(RecencySlots<Slot>);

/// One cached pattern: the key (pattern text and mode) and what the table
/// knows about it.
struct Slot {
    pattern: Box<str>,
    mode: Mode,
    entry: Entry,
}

impl Slot {
    /// Whether this slot is the one for `pattern` compiled under `mode`.
    fn matches(&self, pattern: &str, mode: Mode) -> bool {
        self.mode == mode && &*self.pattern == pattern
    }
}

/// How a cached pattern is spelled to the regex crate: the same pattern
/// text compiles to two different programs, so the mode is part of the key.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::eval) enum Mode {
    /// `=~`: a whole-string match, the pattern wrapped in anchors.
    Anchored,
    /// `string.regexReplace`: the pattern as written, searched anywhere.
    Search,
}

impl Mode {
    /// Every mode, beside the declaration so a new variant grows the
    /// table here rather than leaving a test quietly sampling a subset.
    #[cfg(test)]
    const ALL: [Mode; 2] = [Mode::Anchored, Mode::Search];
}

/// What the table knows about a pattern.
enum Entry {
    /// The compiled program, within the cached budget.
    Compiled(Regex),
    /// Valid, but past the cached budget: answered by an uncached
    /// default-limit compile, remembered so the budgeted attempt is not
    /// repeated on every evaluation.
    OverBudget,
}

impl PatternCache {
    /// The refreshed entry for `pattern` — recency moves it to the back —
    /// or `None` when the table holds no such pattern. The caller owns the
    /// match, so this API never takes the subject text.
    fn hit(&mut self, pattern: &str, mode: Mode) -> Option<&Entry> {
        self.0
            .hit(|slot| slot.matches(pattern, mode))
            .map(|slot| &slot.entry)
    }

    /// A newly classified pattern takes the back; a full table first drops
    /// its least recently used front entry.
    fn insert(&mut self, pattern: &str, mode: Mode, entry: Entry) {
        // A pattern slot carries nothing to refund on eviction — the
        // evicted program's teardown is its drop.
        let _ = self.0.insert(Slot {
            pattern: pattern.into(),
            mode,
            entry,
        });
    }
}

thread_local! {
    static COMPILED: RefCell<PatternCache> =
        const {
            RefCell::new(PatternCache(RecencySlots::new(
                NonZeroUsize::new(CACHED_PATTERNS).expect("a non-zero cache cap"),
            )))
        };
}

/// The one authored rejection an invalid `=~` pattern reports — 22N11, an
/// invalid-argument data exception — spelled once so the crate's own error
/// type never crosses this module's seam.
fn invalid_regex() -> Error {
    Error::argument_error("invalid regular expression")
}

/// The one anchored spelling of a pattern: `=~` is a whole-string match
/// (Neo4j's `Pattern.matches`), not a substring search — `'21_val' =~
/// '1_.*'` is false. The non-capturing group keeps an alternation (`a|b`)
/// inside the anchors.
fn anchored(pattern: &str) -> String {
    format!("^(?:{pattern})$")
}

/// The regex source a pattern compiles from under `mode`: the Java
/// dialect's reading of the pattern, in the spelling `mode` needs.
fn source(pattern: &str, mode: Mode) -> Cow<'_, str> {
    let pattern = java_defaults(pattern);
    match mode {
        Mode::Anchored => Cow::Owned(anchored(&pattern)),
        Mode::Search => pattern,
    }
}

/// The one default-limit compile for a pattern the table cannot keep —
/// too long to store, or past the cached program budget — used, never
/// stored.
fn uncached<R>(
    pattern: &str,
    mode: Mode,
    use_regex: impl FnOnce(&Regex) -> R,
) -> std::result::Result<R, regex::Error> {
    Regex::new(&source(pattern, mode)).map(|re| use_regex(&re))
}

/// Runs `use_regex` on the compiled program for `pattern` under `mode`,
/// compiling it once into the per-thread table when it fits the budget.
/// An invalid pattern's compile error is returned, never cached.
pub(in crate::eval) fn with_regex<R>(
    pattern: &str,
    mode: Mode,
    use_regex: impl FnOnce(&Regex) -> R,
) -> std::result::Result<R, regex::Error> {
    // The admission rule first: a pattern too long to keep never consults
    // the table (it can never be in it).
    if pattern.len() > MAX_CACHED_PATTERN_BYTES {
        return uncached(pattern, mode, use_regex);
    }
    COMPILED.with(|cache| {
        match cache.borrow_mut().hit(pattern, mode) {
            Some(Entry::Compiled(re)) => return Ok(use_regex(re)),
            Some(Entry::OverBudget) => return uncached(pattern, mode, use_regex),
            None => {}
        }
        let re = match RegexBuilder::new(&source(pattern, mode))
            .size_limit(MAX_CACHED_PROGRAM_BYTES)
            // The matcher's lazy-DFA cache would otherwise default to
            // 2 MiB per cached pattern; bounded here so a cached program's
            // total retention matches the budget above. A cache that
            // outgrows it falls back to the slower NFA engine — never a
            // wrong answer, never a build failure.
            .dfa_size_limit(MAX_CACHED_PROGRAM_BYTES)
            .build()
        {
            Ok(re) => re,
            Err(regex::Error::CompiledTooBig(_)) => {
                cache.borrow_mut().insert(pattern, mode, Entry::OverBudget);
                return uncached(pattern, mode, use_regex);
            }
            // An invalid pattern fails exactly as before, never cached.
            Err(error) => return Err(error),
        };
        let used = use_regex(&re);
        cache
            .borrow_mut()
            .insert(pattern, mode, Entry::Compiled(re));
        Ok(used)
    })
}

/// Whether `text` matches `pattern` as a whole string.
pub(super) fn regex_is_match(text: &str, pattern: &str) -> Result<bool> {
    with_regex(pattern, Mode::Anchored, |re| re.is_match(text)).map_err(|_| invalid_regex())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_the_whole_string_and_keeps_alternation_anchored() {
        assert!(regex_is_match("abc", "a.c").unwrap());
        assert!(!regex_is_match("21_val", "1_.*").unwrap());
        assert!(regex_is_match("b", "a|b").unwrap());
        assert!(!regex_is_match("bx", "a|b").unwrap());
    }

    #[test]
    fn the_search_mode_is_keyed_apart_from_the_anchored_one() {
        // The same text is two programs: whole-string for `=~`, anywhere
        // for `string.regexReplace`; each is cached under its own mode.
        assert!(!regex_is_match("xabcx", "abc").unwrap());
        for _ in 0..2 {
            assert!(with_regex("abc", Mode::Search, |re| re.is_match("xabcx")).unwrap());
        }
        assert!(!regex_is_match("xabcx", "abc").unwrap());
        COMPILED.with(|c| {
            let table = &c.borrow().0;
            assert_eq!(
                table.iter().filter(|slot| &*slot.pattern == "abc").count(),
                2
            );
        });
    }

    #[test]
    fn a_cached_pattern_answers_like_a_fresh_one() {
        for _ in 0..3 {
            assert!(regex_is_match("hello", "h.*o").unwrap());
            assert!(!regex_is_match("help", "h.*o").unwrap());
        }
    }

    #[test]
    fn an_invalid_pattern_is_never_cached() {
        for _ in 0..3 {
            assert!(regex_is_match("x", "(").is_err());
        }
        // A trailing lone backslash is one the dialect rewrite leaves to
        // the compile, which rejects it as before.
        assert!(regex_is_match("a", r"a\").is_err());
        COMPILED.with(|c| assert!(c.borrow().0.iter().all(|slot| &*slot.pattern != "(")));
    }

    #[test]
    fn an_over_budget_program_answers_uncached_from_the_default_limits() {
        // `a{100000}`'s compiled program is past the cached budget but
        // under the crate default, so it answers exactly as before; the
        // table remembers it as over budget, never as a program.
        let pattern = "a{100000}";
        let text = "a".repeat(100_000);
        for _ in 0..2 {
            assert!(regex_is_match(&text, pattern).unwrap());
        }
        COMPILED.with(|c| {
            let table = &c.borrow().0;
            assert!(table
                .iter()
                .filter(|slot| &*slot.pattern == pattern)
                .all(|slot| matches!(slot.entry, Entry::OverBudget)));
            assert_eq!(
                table
                    .iter()
                    .filter(|slot| &*slot.pattern == pattern)
                    .count(),
                1
            );
        });
    }

    #[test]
    fn a_long_pattern_matches_but_is_never_cached() {
        let long = format!("{}x", "a".repeat(MAX_CACHED_PATTERN_BYTES));
        let text = format!("{}x", "a".repeat(MAX_CACHED_PATTERN_BYTES));
        for _ in 0..3 {
            assert!(regex_is_match(&text, &long).unwrap());
        }
        COMPILED.with(|c| {
            assert!(c
                .borrow()
                .0
                .iter()
                .all(|slot| slot.pattern.len() <= MAX_CACHED_PATTERN_BYTES))
        });
    }

    #[test]
    fn a_hit_pattern_is_not_the_next_eviction_victim() {
        // Prime a full table with "a|b" sunk to the front: the next
        // eviction victim. The hit that follows refreshes it to the back,
        // so the one distinct insert evicts the oldest primed pattern
        // instead — without the refresh, "a|b" itself would be gone.
        assert!(regex_is_match("b", "a|b").unwrap());
        for i in 0..(CACHED_PATTERNS - 1) {
            assert!(regex_is_match("a", &format!("a|p{i}")).unwrap());
        }
        assert!(regex_is_match("b", "a|b").unwrap());
        assert!(regex_is_match("a", "a|q").unwrap());
        COMPILED.with(|c| {
            let table = &c.borrow().0;
            assert!(table.iter().any(|slot| &*slot.pattern == "a|b"));
            assert!(table.iter().all(|slot| &*slot.pattern != "a|p0"));
            assert_eq!(table.len(), CACHED_PATTERNS);
        });
    }

    /// Every assertion below is the answer `java.util.regex.Pattern`
    /// gives, which is the dialect `=~` documents.
    #[test]
    fn the_class_escapes_are_ascii_as_in_java() {
        // The Unicode letters a Unicode-aware `\w` would take.
        assert!(!regex_is_match("é", r"\w+").unwrap());
        assert!(!regex_is_match("日本語", r"\w+").unwrap());
        assert!(!regex_is_match("١", r"\w").unwrap());
        // ASCII word characters still match: `[a-zA-Z_0-9]`.
        assert!(regex_is_match("a", r"\w+").unwrap());
        assert!(regex_is_match("_", r"\w").unwrap());
        assert!(regex_is_match("5", r"\w").unwrap());
        // `\s` is the six ASCII whitespace characters, so U+00A0 is out
        // and U+000B is in.
        assert!(!regex_is_match("\u{a0}", r"\s").unwrap());
        assert!(regex_is_match(" ", r"\s").unwrap());
        assert!(regex_is_match("\u{b}", r"\s").unwrap());
        assert!(!regex_is_match("\u{1c}", r"\s").unwrap());
        // `\d` is `[0-9]`, not every Unicode decimal digit.
        assert!(regex_is_match("1", r"\d").unwrap());
        assert!(!regex_is_match("١", r"\d").unwrap());
        // The negations are the exact complements, so a Unicode letter is
        // `\W`, `\S` and `\D` at once.
        assert!(regex_is_match("é", r"\W").unwrap());
        assert!(!regex_is_match("a", r"\W").unwrap());
        assert!(regex_is_match("é", r"\S").unwrap());
        assert!(!regex_is_match(" ", r"\S").unwrap());
        assert!(regex_is_match("é", r"\D").unwrap());
        assert!(!regex_is_match("0", r"\D").unwrap());
    }

    #[test]
    fn a_class_escape_reads_the_same_inside_a_character_class() {
        // The ASCII set is spliced, so it carries into a class, a negated
        // class and an intersection exactly as Java's does.
        assert!(!regex_is_match("é", r"[\w]").unwrap());
        assert!(regex_is_match("a", r"[\w]").unwrap());
        assert!(regex_is_match("é", r"[^\w]").unwrap());
        assert!(!regex_is_match("a", r"[^\w]").unwrap());
        assert!(regex_is_match("é", r"[\W]").unwrap());
        assert!(!regex_is_match("é", r"[^\W]").unwrap());
        assert!(!regex_is_match("é", r"[\w\s]").unwrap());
        assert!(regex_is_match("é", r"[\S]").unwrap());
        assert!(regex_is_match("é", r"[\D]").unwrap());
        assert!(regex_is_match("é", r"[^\wx]").unwrap());
        assert!(!regex_is_match("x", r"[^\wx]").unwrap());
        assert!(regex_is_match("b", r"[\w&&[^ac]]").unwrap());
        assert!(!regex_is_match("a", r"[\w&&[^ac]]").unwrap());
        // A quantified or alternated escape keeps its shape: the splice is
        // one class, never a bare sequence an operator could split.
        assert!(regex_is_match("a_9", r"\w{3}").unwrap());
        assert!(regex_is_match("é", r"\w|\W").unwrap());
    }

    #[test]
    fn a_posix_bracket_class_is_the_literal_set_java_reads() {
        // Java has no POSIX bracket classes: `[[:alpha:]]` is a nested set
        // of `:`, `a`, `l`, `p`, `h`.
        assert!(!regex_is_match("A", "[[:alpha:]]").unwrap());
        assert!(!regex_is_match("x", "[[:alpha:]]").unwrap());
        assert!(regex_is_match("a", "[[:alpha:]]").unwrap());
        assert!(regex_is_match("h", "[[:alpha:]]").unwrap());
        assert!(regex_is_match(":", "[[:alpha:]]").unwrap());
        // Same for a name the regex crate would otherwise take, and for
        // one it would reject outright.
        assert!(!regex_is_match("0", "[[:digit:]]").unwrap());
        assert!(regex_is_match("d", "[[:digit:]]").unwrap());
        assert!(regex_is_match("b", "[[:bogus:]]").unwrap());
        assert!(!regex_is_match("a", "[[:bogus:]]").unwrap());
        // Negated, nested deeper, or beside another member — still the
        // literal reading.
        assert!(regex_is_match("^", "[[:^alpha:]]").unwrap());
        assert!(!regex_is_match("x", "[[:^alpha:]]").unwrap());
        assert!(regex_is_match("a", "[[[:alpha:]]]").unwrap());
        assert!(!regex_is_match("x", "[[[:alpha:]]]").unwrap());
        assert!(regex_is_match("x", "[[:alpha:]x]").unwrap());
        // A single bracket pair is the same set without the nesting.
        assert!(regex_is_match("a", "[:alpha:]").unwrap());
        assert!(!regex_is_match("A", "[:alpha:]").unwrap());
    }

    #[test]
    fn everything_outside_the_rewrite_keeps_its_unicode_behavior() {
        // Java's `.`, negated classes and `\p{…}` are Unicode-aware, and
        // non-ASCII literals match themselves — none of it is rewritten.
        assert!(regex_is_match("é", ".").unwrap());
        assert!(regex_is_match("é", "[^a]").unwrap());
        assert!(regex_is_match("é", r"\p{L}").unwrap());
        assert!(regex_is_match("é", "é").unwrap());
        assert!(regex_is_match("日本語", "日本語").unwrap());
        assert!(!regex_is_match("é", "[^é]").unwrap());
        // Java's `\b` is Unicode-aware even beside the ASCII class
        // escapes, so it is left exactly as the regex crate spells it.
        assert!(regex_is_match("é", r"\bé\b").unwrap());
        assert!(regex_is_match("aé", r"a\Bé").unwrap());
        assert!(!regex_is_match("aé", r"a\bé").unwrap());
        // Inline flags and groups keep working.
        assert!(regex_is_match("a", "(?i)A").unwrap());
        assert!(regex_is_match("a", "(?<n>a)").unwrap());
        assert!(!regex_is_match("ab", "a|b").unwrap());
        // An escaped backslash is a literal `\`, so the `w` after it is an
        // ordinary character, never a class escape.
        assert!(regex_is_match(r"\w", r"\\w").unwrap());
        assert!(!regex_is_match("a", r"\\w").unwrap());
        // The ASCII sets survive an inline `(?x)`, which strips literal
        // whitespace from a pattern.
        assert!(regex_is_match(" ", r"(?x)\s").unwrap());
    }

    #[test]
    fn every_mode_carries_the_same_defaults() {
        // The dialect is applied at the seam both modes compile through,
        // so `string.regexReplace`'s `\w` is as ASCII as `=~`'s, and its
        // POSIX-looking brackets as literal. Stated over the enum's own
        // table, so a new mode is covered here the moment it is declared.
        for mode in Mode::ALL {
            assert!(with_regex("é", mode, |re| re.is_match("é")).unwrap());
            assert!(with_regex(r"\w+", mode, |re| re.is_match("abc")).unwrap());
            assert!(!with_regex(r"\w+", mode, |re| re.is_match("é")).unwrap());
            assert!(!with_regex("[[:alpha:]]", mode, |re| re.is_match("A")).unwrap());
            assert!(with_regex("[[:alpha:]]", mode, |re| re.is_match("a")).unwrap());
        }
    }

    #[test]
    fn the_table_stays_bounded_under_distinct_patterns() {
        for i in 0..(CACHED_PATTERNS * 4) {
            assert!(regex_is_match("a", &format!("a|b{i}")).unwrap());
        }
        COMPILED.with(|c| assert_eq!(c.borrow().0.len(), CACHED_PATTERNS));
        // The first pattern was evicted and still answers correctly.
        assert!(regex_is_match("a", "a|b0").unwrap());
    }
}
