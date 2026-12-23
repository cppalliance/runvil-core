//! Whisper conditioning prompt construction and fitting.

use runvil_speech_whisper_ffi::WhisperContext;

const MAX_PROMPT_CHARS: usize = 800;
pub(crate) const MAX_PROMPT_TOKENS: usize = 224;
pub(crate) const GLOSSARY_TOKEN_BUDGET: usize = MAX_PROMPT_TOKENS / 2;

fn tail_chars(text: &str, max: usize) -> &str {
    let mut start = text.len().saturating_sub(max);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

pub(crate) fn sanitize_prompt(prompt: &str) -> String {
    // A NUL is rare in recognized text. Only look farther back if one
    // displaced a character that would otherwise fit in the suffix.
    let tail = tail_chars(prompt, MAX_PROMPT_CHARS);
    if !tail.contains('\0') {
        return tail.to_owned();
    }
    let mut remaining = MAX_PROMPT_CHARS;
    let mut start = prompt.len();
    for (index, character) in prompt.char_indices().rev() {
        if character == '\0' {
            continue;
        }
        let Some(left) = remaining.checked_sub(character.len_utf8()) else {
            break;
        };
        remaining = left;
        start = index;
    }
    prompt[start..].replace('\0', "")
}

#[cfg(test)]
fn glossary_prompt(vocabulary: &[String]) -> Option<String> {
    fit_glossary_counted(vocabulary, usize::MAX, |_| 0)
}

fn token_count(context: &WhisperContext, text: &str) -> usize {
    context
        .tokenize(text, text.len().max(1))
        .map_or(usize::MAX, |tokens| tokens.len())
}

pub(crate) fn fit_glossary(
    context: &WhisperContext,
    vocabulary: &[String],
    budget: usize,
) -> Option<String> {
    fit_glossary_counted(vocabulary, budget, |text| token_count(context, text))
}

fn fit_glossary_counted(
    vocabulary: &[String],
    budget: usize,
    count: impl Fn(&str) -> usize,
) -> Option<String> {
    if vocabulary.is_empty() {
        return None;
    }
    let mut fitted = String::from("Glossary: ");
    let mut ends = Vec::new();
    'terms: for (index, term) in vocabulary.iter().enumerate() {
        let mut chars = term.trim().chars().filter(|&c| c != '\0').peekable();
        if chars.peek().is_none() {
            continue;
        }
        if !ends.is_empty() {
            fitted.push_str(", ");
        }
        for c in chars {
            if fitted.len() + c.len_utf8() + 1 > MAX_PROMPT_CHARS {
                break 'terms;
            }
            fitted.push(c);
        }
        ends.push((fitted.len(), index + 1));
    }
    while let Some((end, kept)) = ends.pop() {
        fitted.truncate(end);
        fitted.push('.');
        if count(&fitted) <= budget {
            if kept < vocabulary.len() {
                tracing::debug!(
                    kept,
                    dropped = vocabulary.len() - kept,
                    "truncated voice vocabulary"
                );
            }
            return Some(fitted);
        }
    }
    None
}

pub(crate) fn final_prompt(
    context: &WhisperContext,
    glossary: Option<&str>,
    transcript: &str,
) -> String {
    let Some(glossary) = glossary else {
        return sanitize_prompt(transcript);
    };
    let cleaned = sanitize_prompt(transcript);
    let char_budget = MAX_PROMPT_CHARS.saturating_sub(glossary.len() + 1);
    let mut tail = tail_chars(&cleaned, char_budget).trim_start();
    let mut combined = String::with_capacity(glossary.len() + 1 + tail.len());
    combined.push_str(glossary);
    loop {
        if tail.is_empty() {
            return glossary.to_owned();
        }
        combined.truncate(glossary.len());
        combined.push(' ');
        combined.push_str(tail);
        if token_count(context, &combined) <= MAX_PROMPT_TOKENS {
            return combined;
        }
        tail = match tail.find(char::is_whitespace) {
            Some(index) => tail[index..].trim_start(),
            None => "",
        };
    }
}

/// The interim prompt: the glossary alone, within the whole prompt budget.
pub(crate) fn interim_prompt(context: &WhisperContext, vocabulary: &[String]) -> Option<String> {
    interim_prompt_counted(vocabulary, |text| token_count(context, text))
}

fn interim_prompt_counted(vocabulary: &[String], count: impl Fn(&str) -> usize) -> Option<String> {
    fit_glossary_counted(vocabulary, MAX_PROMPT_TOKENS, count)
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use runvil_speech_engine::test_fixtures::native::require_fixture;
    use runvil_speech_whisper_ffi::WhisperLibrary;

    use super::*;

    static NATIVE_TEST: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn native_fixture_root() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
    }

    #[test]
    fn native_prompt_test_keeps_its_backend_fixture_root() {
        assert_eq!(
            native_fixture_root(),
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
        );
    }

    fn require_context() -> WhisperContext {
        let library_path = require_fixture(
            "RUNVIL_WHISPER_LIBRARY",
            &native_fixture_root(),
            "whisper.dll",
        );
        let model_path = require_fixture(
            "RUNVIL_WHISPER_MODEL",
            &native_fixture_root(),
            "ggml-tiny.en.bin",
        );
        let library = WhisperLibrary::load(&library_path).expect("packaged whisper runtime loads");
        WhisperContext::new(&library, &model_path).expect("whisper fixture model loads")
    }

    #[test]
    fn sanitize_prompt_strips_nulls_and_caps_length() {
        assert_eq!(sanitize_prompt("hello"), "hello");
        assert_eq!(sanitize_prompt("a\0b"), "ab");
        assert_eq!(
            sanitize_prompt(&"x".repeat(MAX_PROMPT_CHARS + 100)).len(),
            MAX_PROMPT_CHARS
        );
        let multibyte = sanitize_prompt(&"é".repeat(MAX_PROMPT_CHARS + 10));
        assert!(multibyte.len() <= MAX_PROMPT_CHARS);
        assert!(multibyte.chars().all(|character| character == 'é'));
    }

    #[test]
    fn oversized_term_stops_glossary_before_tokenization() {
        let vocabulary = [" café ".to_owned(), "é".repeat(100_000), "later".to_owned()];
        let result = fit_glossary_counted(&vocabulary, 1, |text| {
            assert_eq!(text, "Glossary: café.");
            1
        });
        assert_eq!(result.as_deref(), Some("Glossary: café."));
        let history = format!("x{}\0", "a".repeat(MAX_PROMPT_CHARS - 1));
        assert_eq!(sanitize_prompt(&history), history.trim_end_matches('\0'));
    }

    #[test]
    fn glossary_prompt_rejects_empty_terms() {
        assert_eq!(glossary_prompt(&[]), None);
        assert_eq!(glossary_prompt(&[String::new()]), None);
        assert_eq!(glossary_prompt(&[" \0 ".to_owned()]), None);
    }

    #[test]
    fn glossary_prompt_cleans_and_formats_terms() {
        let vocabulary: Vec<String> = [" tokio ", "ax\0um", ""].map(str::to_owned).into();
        assert_eq!(
            glossary_prompt(&vocabulary),
            Some("Glossary: tokio, axum.".to_owned())
        );
    }

    /// The interim prompt stays glossary-only. Seeding it with the finalized
    /// tail (capped at 32 tokens, with the glossary trimmed to 64) was
    /// measured on two native `jfk.wav` captures and rejected: UPWR was 47/22
    /// (2.14) both unseeded and seeded, and the seeded capture re-emitted no
    /// prompt text, because the clip's only forced final stays pending until
    /// the commit, so no interim pass had finalized history to seed from.
    #[test]
    fn interim_prompt_is_the_glossary_alone_within_the_whole_prompt_budget() {
        let one_token_per_word = |text: &str| text.split_whitespace().count();
        let vocabulary = vec!["a".to_owned(); MAX_PROMPT_TOKENS * 2];
        let kept = MAX_PROMPT_TOKENS - one_token_per_word("Glossary:");
        assert_eq!(
            interim_prompt_counted(&vocabulary, one_token_per_word),
            glossary_prompt(&vocabulary[..kept]),
            "the glossary keeps every term that fits the whole prompt budget"
        );
        assert_eq!(interim_prompt_counted(&[], one_token_per_word), None);
    }

    /// The gateway hands whisper the configured vocabulary first and the
    /// client's prompt terms after it, so an oversized list must lose its
    /// trailing terms and keep the leading ones.
    #[test]
    fn an_oversized_comma_list_keeps_its_leading_terms() {
        let one_token_per_word = |text: &str| text.split_whitespace().count();
        let terms: Vec<String> = (0..GLOSSARY_TOKEN_BUDGET * 2)
            .map(|index| format!("t{index}"))
            .collect();
        let kept = GLOSSARY_TOKEN_BUDGET - one_token_per_word("Glossary:");

        let fitted = fit_glossary_counted(&terms, GLOSSARY_TOKEN_BUDGET, one_token_per_word);

        assert_eq!(
            fitted,
            glossary_prompt(&terms[..kept]),
            "the glossary keeps the leading terms that fit the budget"
        );
        let fitted = fitted.expect("the leading terms fit");
        assert!(fitted.starts_with("Glossary: t0, t1, "));
        assert!(
            fitted.ends_with(&format!("t{}.", kept - 1)),
            "the last kept term is the last one that fit: {fitted}"
        );
        assert!(!fitted.contains(&format!("t{kept},")));
    }

    #[test]
    #[ignore = "requires packaged whisper and model fixtures"]
    fn fit_glossary_enforces_character_and_token_boundaries() {
        let _guard = NATIVE_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let context = require_context();

        let exact_char_limit = vec!["a".repeat(MAX_PROMPT_CHARS - "Glossary: .".len())];
        let exact = fit_glossary(&context, &exact_char_limit, usize::MAX)
            .expect("a glossary exactly at the character limit fits");
        assert_eq!(exact.len(), MAX_PROMPT_CHARS);
        let over_char_limit = vec!["a".repeat(MAX_PROMPT_CHARS - "Glossary: .".len() + 1)];
        assert_eq!(
            fit_glossary(&context, &over_char_limit, usize::MAX),
            None,
            "a glossary one character over the limit is rejected"
        );

        let vocabulary: Vec<String> = ["MCP", "GGUF", "Lua"].map(str::to_owned).into();
        let full = glossary_prompt(&vocabulary).expect("the vocabulary is usable");
        let exact_token_budget = token_count(&context, &full);
        assert_eq!(
            fit_glossary(&context, &vocabulary, exact_token_budget),
            Some(full.clone()),
            "a glossary exactly at the token limit fits"
        );
        let trimmed = fit_glossary(&context, &vocabulary, exact_token_budget - 1)
            .expect("the leading glossary terms still fit");
        assert_ne!(trimmed, full, "one token less forces truncation");
        assert!(token_count(&context, &trimmed) < exact_token_budget);
    }

    #[test]
    #[ignore = "requires packaged whisper and model fixtures"]
    fn final_prompt_enforces_combined_character_and_token_boundaries() {
        let _guard = NATIVE_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let context = require_context();
        let glossary = "Glossary: MCP, GGUF, Lua.";

        let character_limited =
            final_prompt(&context, Some(glossary), &"a".repeat(MAX_PROMPT_CHARS * 2));
        assert_eq!(
            character_limited.len(),
            MAX_PROMPT_CHARS,
            "the combined prompt fills but never exceeds its character budget"
        );
        assert!(character_limited.starts_with(glossary));
        assert!(token_count(&context, &character_limited) <= MAX_PROMPT_TOKENS);

        let token_limited = final_prompt(&context, Some(glossary), &"x q z v j ".repeat(200));
        assert!(token_limited.starts_with(glossary));
        assert!(token_limited.len() <= MAX_PROMPT_CHARS);
        assert!(
            token_count(&context, &token_limited) <= MAX_PROMPT_TOKENS,
            "the combined prompt stays within whisper's token budget"
        );
        assert!(
            token_limited.len() < MAX_PROMPT_CHARS,
            "the token budget, not the character budget, limits this fixture"
        );
        assert!(
            token_limited.trim_end().ends_with("x q z v j"),
            "truncation retains the transcript tail"
        );
    }
}
