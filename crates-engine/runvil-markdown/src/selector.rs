//! Block selectors and 1-based match indexing for parsed Markdown blocks.
//!
//! Reach for [`Selector`] when choosing blocks by category (`*`, a [`Kind`],
//! or a fence language), [`position`] or [`nth`] when resolving a 1-based
//! positive or negative index, and [`pick`] when narrowing a selector's
//! matches in one section down to a single block.
//!
//! For locating a section by `/`-separated heading path instead of matching
//! blocks by kind or fence language, use [`Path`](crate::Path) (enforcing
//! leading `/` and no `..`) or [`split`](crate::split) (for custom path
//! rules).
//!
//! This module only parses selector syntax, tests individual blocks, maps
//! indices, and formats lookup messages; it never walks a block tree or runs
//! a selector across a slice. Every error and miss message is a plain
//! `String` with no caller function name in front, so the caller wraps it
//! into its own error type.

use std::fmt;

use crate::{Block, Kind};

/// Maps a 1-based match index into a 0-based position within `len` items.
///
/// Positive `n` counts forward from 1 at the front (`1` becomes `0`, `2`
/// becomes `1`), and negative `n` counts backward from -1 at the back (`-1`
/// becomes `len - 1`). Returns `None` for `0`, any `n` past either end
/// (including `i64::MIN`, or `i64::MAX` when `len` is less than [`i64::MAX`]),
/// an empty range (`len == 0`), or a `len` larger than [`i64::MAX`].
///
/// Reach for `position` when you only have a length or need the numeric
/// index (for example, to look up into parallel slices). When you already
/// hold a `&[T]` and want the element itself, call [`nth`] instead.
#[must_use]
pub fn position(len: usize, n: i64) -> Option<usize> {
    let count = i64::try_from(len).ok()?;
    let at = if n > 0 { n - 1 } else { count.checked_add(n)? };
    usize::try_from(at).ok().filter(|at| *at < len)
}

/// Returns a reference to the `n`th element of `list`, using the same
/// 1-based positive and negative indexing as [`position`].
///
/// Positive `n` counts from `1` at the front and negative `n` counts from
/// `-1` at the back. Returns `None` for `0`, indices past either end
/// (including `i64::MIN`, or `i64::MAX` when `list.len()` is less than
/// [`i64::MAX`]), empty slices, or slice lengths exceeding [`i64::MAX`].
///
/// Choose `nth` when you want `&T` directly without panicking; choose
/// [`position`] when you need the 0-based index itself.
#[must_use]
pub fn nth<T>(list: &[T], n: i64) -> Option<&T> {
    list.get(position(list.len(), n)?)
}

/// Says where several matches are, for the message that asks for an
/// index: `, at lines 20, 24, and 30`. Each of `lines` is the line of one
/// match, or `None` for a match that records none. The text is empty when
/// any line is unknown, so a message never names a line it cannot.
pub(crate) fn at_lines(lines: &[Option<i64>]) -> AtLines<'_> {
    AtLines(lines)
}

/// Writes the line list directly into the diagnostic that requested it.
pub(crate) struct AtLines<'a>(&'a [Option<i64>]);

impl fmt::Display for AtLines<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let lines = self.0;
        if lines.contains(&None) {
            return Ok(());
        }
        for (index, line) in lines.iter().flatten().enumerate() {
            let separator = match (index, lines.len()) {
                (0, 1) => ", at line ",
                (0, _) => ", at lines ",
                (1, 2) => " and ",
                (i, n) if i + 1 == n => ", and ",
                _ => ", ",
            };
            f.write_str(separator)?;
            line.fmt(f)?;
        }
        Ok(())
    }
}

/// A parsed rule that matches one Markdown block by `*`, kind, or fence language.
///
/// Build one with [`Selector::parse`] from selector text (`*`, a lowercase
/// [`Kind`] name, or `fence <lang>`), then test individual blocks with
/// [`Selector::selects`] or raw `kind`/`lang` fields with
/// [`Selector::matches`]. A `Selector` does not carry a match index or walk
/// section trees; the caller collects matching blocks and passes their line
/// numbers (and any index) to [`pick`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Selector {
    /// Matches every block, regardless of its kind or language.
    ///
    /// Written as `*` in selector syntax. [`Selector::matches`] returns
    /// `true` for this variant even when `kind` is empty or unrecognized.
    Any,
    /// Matches every block whose kind equals the contained [`Kind`].
    ///
    /// Written as a canonical lowercase kind name from [`Kind::name`]
    /// (`frontmatter`, `section`, `prose`, `fence`, `list`, or `rule`).
    /// `Selector::Kind(Kind::Fence)` matches fences of any language,
    /// including unnamed ones.
    Kind(Kind),
    /// Matches only [`Kind::Fence`] blocks whose language equals this
    /// string exactly and case-sensitively.
    ///
    /// An empty string (written `fence ""` in selector syntax) matches a
    /// fence with no language (`lang` is `Some("")`). It does not match a
    /// block that has no `lang` field (`None`).
    Fence(String),
}

/// The word that selects every block.
const ANY: &str = "*";

impl Selector {
    /// Parses selector text into a [`Selector`].
    ///
    /// Accepts three forms: `*` for every block, a lowercase [`Kind::name`]
    /// (`frontmatter`, `section`, `prose`, `fence`, `list`, or `rule`), or
    /// `fence` followed by a single language token. Surrounding whitespace
    /// and extra whitespace between the two words are ignored. The exact
    /// token `""` (two ASCII double quotes) parses as `Selector::Fence("")`
    /// to match fences with no language; every other language token is kept
    /// verbatim with no unquoting or escaping.
    ///
    /// `parse` does not accept section paths or `[n]` indices; parse section
    /// paths with [`Path::parse`](crate::Path::parse) or
    /// [`split`](crate::split), and pass any match index separately to
    /// [`pick`].
    ///
    /// # Errors
    ///
    /// Returns a plain `String` message (with no caller function name
    /// prefix) when:
    ///
    /// - `given` is empty, whitespace-only, or starts with a word that is
    ///   neither `*` nor a lowercase [`Kind::name`] (matching is
    ///   case-sensitive, so `"Fence"` fails).
    /// - A language or extra word follows `*` or any kind other than
    ///   `fence`.
    /// - More than one word follows `fence`.
    ///
    /// In the first case, the message quotes only the first word (or `""`
    /// when `given` is empty or whitespace-only); in the second and third
    /// cases, it quotes `given` verbatim without trimming.
    pub fn parse(given: &str) -> Result<Selector, String> {
        let mut words = given.split_whitespace();
        let word = words.next().unwrap_or_default();
        let kind = Kind::from_name(word);
        if kind.is_none() && word != ANY {
            let kinds = Kind::ALL.map(Kind::name).join(", ");
            return Err(format!(
                "unknown kind \"{word}\"; kinds are {kinds}, and {ANY} selects every block"
            ));
        }
        match (kind, words.next(), words.next()) {
            (None, None, _) => Ok(Selector::Any),
            (Some(kind), None, _) => Ok(Selector::Kind(kind)),
            (Some(Kind::Fence), Some(lang), None) => Ok(Selector::Fence(
                if lang == "\"\"" { "" } else { lang }.to_owned(),
            )),
            (Some(Kind::Fence), Some(_), Some(_)) => Err(format!(
                "a fence selector takes one language, got \"{given}\""
            )),
            _ => Err(format!(
                "only a fence selector takes a language, got \"{given}\""
            )),
        }
    }

    /// Reports whether this selector matches raw `kind` and optional `lang`
    /// fields.
    ///
    /// Reach for `matches` when testing serialized or foreign block records
    /// (such as tables holding string fields). When you already have a
    /// parsed [`Block`], call [`Selector::selects`] instead so `kind` and
    /// `lang` are extracted automatically.
    ///
    /// - [`Selector::Any`] always returns `true`, even when `kind` is empty
    ///   or does not name a known [`Kind`].
    /// - [`Selector::Kind`] compares `kind` exactly and case-sensitively
    ///   against [`Kind::name`], so unknown strings return `false`.
    /// - [`Selector::Fence`] requires `kind` to equal `Kind::Fence.name()`
    ///   (`"fence"`) and `lang` to equal `Some(wanted)` exactly and
    ///   case-sensitively. `lang` of `None` returns `false`, including when
    ///   the selector's language is empty (`""`).
    #[must_use]
    pub fn matches(&self, kind: &str, lang: Option<&str>) -> bool {
        match self {
            Selector::Any => true,
            Selector::Kind(wanted) => wanted.name() == kind,
            Selector::Fence(wanted) => kind == Kind::Fence.name() && lang == Some(wanted.as_str()),
        }
    }

    /// Reports whether this selector matches `block` itself.
    ///
    /// Extracts `lang` as `Some(lang)` for [`Block::Fence`] and `None` for
    /// every other [`Block`] variant, then delegates to
    /// [`Selector::matches`]. Only `block` is inspected; it does not
    /// descend into a [`Block::Section`]'s child blocks.
    ///
    /// Choose `selects` when filtering parsed [`Block`] values directly.
    /// Choose [`Selector::matches`] when you only have raw `kind` and
    /// `lang` strings.
    #[must_use]
    pub fn selects(&self, block: &Block) -> bool {
        let lang = match block {
            Block::Fence { lang, .. } => Some(lang.as_str()),
            _ => None,
        };
        self.matches(block.kind().name(), lang)
    }
}

/// Outcome of choosing one match from a section's selector results via
/// [`pick`].
///
/// Absence is returned as `Ok(Pick::Missing(..))` rather than `Err(..)` so
/// the caller can decide whether a miss is an empty result or a hard error.
/// Ambiguity (multiple matches with no index) is returned as `Err(..)` from
/// [`pick`] because only the caller can choose which match to keep.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Pick {
    /// The 0-based position of the chosen match in the `lines` slice passed
    /// to [`pick`] (and in the caller's parallel list of matched blocks).
    Match(usize),
    /// No block matched at the requested position, either because zero
    /// blocks matched or because `n` was `0`, out of range, or `lines.len()`
    /// exceeded [`i64::MAX`].
    ///
    /// Carries a plain `String` diagnostic naming the trimmed selector and
    /// `place`, with no caller function name prefix.
    Missing(String),
}

/// Resolves a list of selector matches in one section down to a single
/// 0-based match position, or explains why none or more than one matched.
///
/// `pick` does not parse `given` or run a [`Selector`]; the caller collects
/// all matches in order and passes their line numbers in `lines` (using
/// `None` for any match without a recorded line). `given` is trimmed for
/// display in messages, and `place` names the searched container verbatim
/// (for example, `"/Guide"` or ``section `Template` ``) in
/// [`Pick::Missing`] messages. `place` is not included in the ambiguity
/// `Err` message.
///
/// Behavior by case:
///
/// - Zero matches (`lines` is empty): always returns
///   `Ok(Pick::Missing(..))` saying no block matches in `place`, even when
///   `n` is `Some(0)` or out of range.
/// - Non-empty `lines` with `Some(n)`: resolves `n` using [`position`] and
///   returns `Ok(Pick::Match(at))`, or `Ok(Pick::Missing(..))` with the
///   match count, `place`, and `n` when `n` names no match.
/// - Exactly one match with `None`: returns `Ok(Pick::Match(0))`.
/// - Multiple matches with `None`: returns `Err(..)` asking for an index.
///
/// Choose `pick` when enforcing single-match semantics and building user
/// diagnostics; choose [`position`] or [`nth`] when you already require a
/// specific index and do not need miss or ambiguity messages.
///
/// # Errors
///
/// Returns a plain `String` message (with no caller function name prefix)
/// when `n` is `None` and `lines` has two or more entries. If every entry in
/// `lines` is `Some`, the message lists all of them (for example,
/// `, at lines 20, 24, and 30`). If any entry is `None`, the line list is
/// omitted completely so the message never reports partial line numbers.
pub fn pick(
    given: &str,
    place: &str,
    lines: &[Option<i64>],
    n: Option<i64>,
) -> Result<Pick, String> {
    let given = given.trim();
    let count = lines.len();
    if count == 0 {
        return Ok(Pick::Missing(format!(
            "no block in {place} matches selector \"{given}\""
        )));
    }
    match n {
        Some(n) => Ok(match position(count, n) {
            Some(at) => Pick::Match(at),
            None => Pick::Missing(format!(
                "selector \"{given}\" matches {count} block{} in {place}; there is no block {n}",
                if count == 1 { "" } else { "s" }
            )),
        }),
        None if count == 1 => Ok(Pick::Match(0)),
        None => Err(format!(
            "selector \"{given}\" matches {count} blocks{}; add an index, such as 1 for the first",
            at_lines(lines)
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::{Pick, Selector, at_lines, nth, pick, position};
    use crate::{Block, Kind};

    #[test]
    fn a_position_counts_from_zero_and_only_inside_the_matches() {
        assert_eq!(position(3, 1), Some(0));
        assert_eq!(position(3, -1), Some(2));
        assert_eq!(position(3, 4), None);
        assert_eq!(position(0, 1), None);
    }

    #[test]
    fn the_lines_of_several_matches_read_as_a_sentence_lists_them() {
        assert_eq!(
            at_lines(&[Some(3), Some(7)]).to_string(),
            ", at lines 3 and 7"
        );
        assert_eq!(
            at_lines(&[Some(20), Some(24), Some(30)]).to_string(),
            ", at lines 20, 24, and 30"
        );
        assert_eq!(at_lines(&[Some(5)]).to_string(), ", at line 5");
        assert_eq!(
            at_lines(&[Some(i64::MIN), Some(0), Some(0), Some(i64::MAX)]).to_string(),
            ", at lines -9223372036854775808, 0, 0, and 9223372036854775807"
        );
        // One unknown line leaves the lines out altogether.
        assert_eq!(at_lines(&[Some(3), None]).to_string(), "");
        assert_eq!(at_lines(&[Some(1), None, Some(2)]).to_string(), "");
        assert_eq!(at_lines(&[]).to_string(), "");
    }

    #[test]
    fn a_positive_index_counts_from_the_front_and_a_negative_one_from_the_back() {
        let list = ["a", "b", "c"];
        assert_eq!(nth(&list, 1), Some(&"a"));
        assert_eq!(nth(&list, 3), Some(&"c"));
        assert_eq!(nth(&list, -1), Some(&"c"));
        assert_eq!(nth(&list, -3), Some(&"a"));
    }

    #[test]
    fn zero_and_an_index_past_either_end_name_nothing() {
        let list = ["a", "b", "c"];
        for n in [0, 4, -4, i64::MAX, i64::MIN] {
            assert_eq!(nth(&list, n), None, "{n}");
        }
        assert_eq!(nth::<&str>(&[], 1), None);
        assert_eq!(nth::<&str>(&[], -1), None);
    }

    #[test]
    fn without_an_index_the_pick_is_the_only_match() {
        assert_eq!(
            pick("fence", "\"/G\"", &[Some(20)], None),
            Ok(Pick::Match(0))
        );
        assert_eq!(
            pick(" list ", "\"/Guide/Templates\"", &[], None),
            Ok(Pick::Missing(
                "no block in \"/Guide/Templates\" matches selector \"list\"".to_owned()
            ))
        );
        assert_eq!(
            pick("fence", "\"/G\"", &[Some(20), Some(24), Some(30)], None),
            Err(
                "selector \"fence\" matches 3 blocks, at lines 20, 24, and 30; add an index, \
                 such as 1 for the first"
                    .to_owned()
            )
        );
        assert_eq!(
            pick("prose", "\"/G\"", &[None, Some(4)], None),
            Err(
                "selector \"prose\" matches 2 blocks; add an index, such as 1 for the first"
                    .to_owned()
            )
        );
    }

    #[test]
    fn with_an_index_the_pick_is_that_match_or_a_miss() {
        let lines = [Some(20), Some(24), Some(30)];
        assert_eq!(pick("fence", "\"/G\"", &lines, Some(3)), Ok(Pick::Match(2)));
        assert_eq!(
            pick("fence", "\"/G\"", &lines, Some(-1)),
            Ok(Pick::Match(2))
        );
        assert_eq!(
            pick("fence", "\"/G\"", &lines, Some(-3)),
            Ok(Pick::Match(0))
        );
        assert_eq!(
            pick("fence", "\"/Guide/Templates\"", &lines, Some(4)),
            Ok(Pick::Missing(
                "selector \"fence\" matches 3 blocks in \"/Guide/Templates\"; there is no \
                 block 4"
                    .to_owned()
            ))
        );
        assert_eq!(
            pick("fence", "section `Template`", &[Some(25)], Some(2)),
            Ok(Pick::Missing(
                "selector \"fence\" matches 1 block in section `Template`; there is no block 2"
                    .to_owned()
            ))
        );
        assert_eq!(
            pick("list", "section `Template`", &[], Some(1)),
            Ok(Pick::Missing(
                "no block in section `Template` matches selector \"list\"".to_owned()
            ))
        );
    }

    fn fence(lang: &str) -> Block {
        Block::Fence {
            line: 1,
            source: format!("```{lang}\n```\n"),
            lang: lang.to_owned(),
            info: lang.to_owned(),
            text: String::new(),
        }
    }

    fn rule() -> Block {
        Block::Rule {
            line: 1,
            source: "---\n".to_owned(),
        }
    }

    #[test]
    fn a_kind_alone_is_a_selector() {
        for kind in Kind::ALL {
            assert_eq!(Selector::parse(kind.name()), Ok(Selector::Kind(kind)));
        }
        assert_eq!(Selector::parse("  list\t"), Ok(Selector::Kind(Kind::List)));
    }

    #[test]
    fn a_star_alone_selects_every_block() {
        assert_eq!(Selector::parse("*"), Ok(Selector::Any));
        assert_eq!(Selector::parse(" *\t"), Ok(Selector::Any));
        assert!(Selector::Any.selects(&fence("lua")));
        assert!(Selector::Any.selects(&rule()));
        // Whatever the `kind` field holds, a name of no kind included.
        assert!(Selector::Any.matches("note", None));
        assert!(Selector::Any.matches("", None));
        for given in ["**", "*fence", "* *"] {
            assert!(Selector::parse(given).is_err(), "{given:?}");
        }
    }

    #[test]
    fn a_fence_selector_may_name_one_language() {
        assert_eq!(
            Selector::parse("fence markdown"),
            Ok(Selector::Fence("markdown".to_owned()))
        );
        assert_eq!(
            Selector::parse("  fence    c++ "),
            Ok(Selector::Fence("c++".to_owned()))
        );
        assert_eq!(
            Selector::parse("fence \"\""),
            Ok(Selector::Fence(String::new()))
        );
    }

    #[test]
    fn a_first_word_that_is_no_kind_is_refused() {
        for (given, word) in [
            ("fences", "fences"),
            ("fences lua", "fences"),
            ("Fence", "Fence"),
            ("code", "code"),
            ("", ""),
            ("   ", ""),
        ] {
            assert_eq!(
                Selector::parse(given),
                Err(format!(
                    "unknown kind \"{word}\"; kinds are frontmatter, section, prose, fence, list, \
                     rule, and * selects every block"
                )),
                "{given:?}"
            );
        }
    }

    #[test]
    fn a_language_on_any_other_kind_and_a_second_language_are_refused() {
        assert_eq!(
            Selector::parse("list lua"),
            Err("only a fence selector takes a language, got \"list lua\"".to_owned())
        );
        assert_eq!(
            Selector::parse("* lua"),
            Err("only a fence selector takes a language, got \"* lua\"".to_owned())
        );
        assert_eq!(
            Selector::parse("prose a b"),
            Err("only a fence selector takes a language, got \"prose a b\"".to_owned())
        );
        assert_eq!(
            Selector::parse("fence lua strict"),
            Err("a fence selector takes one language, got \"fence lua strict\"".to_owned())
        );
    }

    #[test]
    fn a_kind_matches_every_block_of_that_kind() {
        let fences = Selector::Kind(Kind::Fence);
        assert!(fences.selects(&fence("lua")));
        assert!(fences.selects(&fence("")));
        assert!(!fences.selects(&rule()));
        assert!(Selector::Kind(Kind::Rule).selects(&rule()));
        assert!(!Selector::Kind(Kind::Rule).matches("break", None));
    }

    #[test]
    fn a_language_matches_exactly_and_the_empty_one_matches_a_fence_with_none() {
        let lua = Selector::Fence("lua".to_owned());
        assert!(lua.selects(&fence("lua")));
        assert!(!lua.selects(&fence("Lua")));
        assert!(!lua.selects(&fence("luau")));
        assert!(!lua.selects(&fence("")));
        let unnamed = Selector::Fence(String::new());
        assert!(unnamed.selects(&fence("")));
        assert!(!unnamed.selects(&fence("lua")));
        // A block with no `lang` field has no language, not the empty one.
        assert!(!unnamed.matches("fence", None));
        assert!(!lua.matches("prose", Some("lua")));
    }
}
