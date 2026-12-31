//! Pure-Rust Porter (1980) English stemmer for optional token stemming.

/// Stems a single lowercased token using the Porter English stemming algorithm.
///
/// Non-ASCII words and words shorter than 3 bytes are returned unchanged.
pub(crate) fn stem_word(word: &str) -> String {
    if word.len() < 3 || !word.bytes().all(|b| b.is_ascii_lowercase()) {
        return word.to_owned();
    }
    let mut w = word.to_owned();
    step1a(&mut w);
    step1b(&mut w);
    step1c(&mut w);
    step2(&mut w);
    step3(&mut w);
    step4(&mut w);
    step5a(&mut w);
    step5b(&mut w);
    w
}

/// Classifies `byte` as a consonant given the preceding byte's classification.
/// Pass `prev_is_consonant = false` at index 0 so a leading `y` is a consonant.
const fn step_consonant(byte: u8, prev_is_consonant: bool) -> bool {
    match byte {
        b'a' | b'e' | b'i' | b'o' | b'u' => false,
        b'y' => !prev_is_consonant,
        _ => true,
    }
}

/// Whether byte `i` of `bytes` is a consonant under Porter's definition.
fn is_consonant(bytes: &[u8], mut i: usize) -> bool {
    let mut invert = false;
    loop {
        let base = match bytes.get(i).copied() {
            Some(b'a' | b'e' | b'i' | b'o' | b'u') => false,
            Some(b'y') if i > 0 => {
                i -= 1;
                invert = !invert;
                continue;
            }
            _ => true,
        };
        return base ^ invert;
    }
}

/// Computes Porter's measure `m` (count of VC sequences) on `bytes`.
fn measure(bytes: &[u8]) -> usize {
    let mut m = 0_usize;
    let mut in_vowel = false;
    let mut prev_c = false;
    for &byte in bytes {
        let c = step_consonant(byte, prev_c);
        if !c {
            in_vowel = true;
        } else if in_vowel {
            m += 1;
            in_vowel = false;
        }
        prev_c = c;
    }
    m
}

/// Whether `bytes` contains at least one vowel.
fn contains_vowel(bytes: &[u8]) -> bool {
    let mut prev_c = false;
    for &byte in bytes {
        let c = step_consonant(byte, prev_c);
        if !c {
            return true;
        }
        prev_c = c;
    }
    false
}

/// Whether `bytes` ends with a doubled consonant.
fn ends_double_consonant(bytes: &[u8]) -> bool {
    let n = bytes.len();
    n >= 2 && bytes[n - 1] == bytes[n - 2] && is_consonant(bytes, n - 1)
}

/// Whether `bytes` ends with consonant-vowel-consonant where the last letter
/// is not `w`, `x`, or `y`.
fn ends_cvc(bytes: &[u8]) -> bool {
    let n = bytes.len();
    if n < 3 {
        return false;
    }
    is_consonant(bytes, n - 1)
        && !is_consonant(bytes, n - 2)
        && is_consonant(bytes, n - 3)
        && !matches!(bytes[n - 1], b'w' | b'x' | b'y')
}

fn step1a(w: &mut String) {
    if let Some(stem) = w.strip_suffix("sses") {
        let keep = stem.len() + 2;
        w.truncate(keep);
    } else if let Some(stem) = w.strip_suffix("ies") {
        let keep = stem.len() + 1;
        w.truncate(keep);
    } else if w.ends_with("ss") {
        // Leave unchanged.
    } else if w.ends_with('s') {
        w.pop();
    }
}

fn step1b(w: &mut String) {
    if let Some(stem) = w.strip_suffix("eed") {
        if measure(stem.as_bytes()) > 0 {
            w.pop();
        }
        return;
    }
    let stripped = if let Some(stem) = w.strip_suffix("ed") {
        if contains_vowel(stem.as_bytes()) {
            let keep = stem.len();
            w.truncate(keep);
            true
        } else {
            false
        }
    } else if let Some(stem) = w.strip_suffix("ing") {
        if contains_vowel(stem.as_bytes()) {
            let keep = stem.len();
            w.truncate(keep);
            true
        } else {
            false
        }
    } else {
        false
    };

    if stripped {
        if w.ends_with("at") || w.ends_with("bl") || w.ends_with("iz") {
            w.push('e');
        } else if ends_double_consonant(w.as_bytes())
            && !matches!(w.as_bytes().last().copied(), Some(b'l' | b's' | b'z'))
        {
            w.pop();
        } else if measure(w.as_bytes()) == 1 && ends_cvc(w.as_bytes()) {
            w.push('e');
        }
    }
}

fn step1c(w: &mut String) {
    if let Some(stem) = w.strip_suffix('y')
        && contains_vowel(stem.as_bytes())
    {
        let keep = stem.len();
        w.truncate(keep);
        w.push('i');
    }
}

fn replace_suffix_if(w: &mut String, rules: &[(&str, &str)], min_measure: usize) {
    for &(suffix, replacement) in rules {
        if let Some(stem) = w.strip_suffix(suffix) {
            if measure(stem.as_bytes()) > min_measure {
                let keep = stem.len();
                w.truncate(keep);
                w.push_str(replacement);
            }
            return;
        }
    }
}

fn step2(w: &mut String) {
    const RULES: [(&str, &str); 21] = [
        ("ational", "ate"),
        ("tional", "tion"),
        ("enci", "ence"),
        ("anci", "ance"),
        ("izer", "ize"),
        ("abli", "able"),
        ("alli", "al"),
        ("entli", "ent"),
        ("eli", "e"),
        ("ousli", "ous"),
        ("ization", "ize"),
        ("ation", "ate"),
        ("ator", "ate"),
        ("alism", "al"),
        ("iveness", "ive"),
        ("fulness", "ful"),
        ("ousness", "ous"),
        ("aliti", "al"),
        ("iviti", "ive"),
        ("biliti", "ble"),
        ("logi", "log"),
    ];
    replace_suffix_if(w, &RULES, 0);
}

fn step3(w: &mut String) {
    const RULES: [(&str, &str); 7] = [
        ("icate", "ic"),
        ("ative", ""),
        ("alize", "al"),
        ("iciti", "ic"),
        ("ical", "ic"),
        ("ful", ""),
        ("ness", ""),
    ];
    replace_suffix_if(w, &RULES, 0);
}

fn step4(w: &mut String) {
    const SUFFIXES: [&str; 18] = [
        "al", "ance", "ence", "er", "ic", "able", "ible", "ant", "ement", "ment", "ent", "ou",
        "ism", "ate", "iti", "ous", "ive", "ize",
    ];
    for suffix in SUFFIXES {
        if let Some(stem) = w.strip_suffix(suffix) {
            if measure(stem.as_bytes()) > 1 {
                let keep = stem.len();
                w.truncate(keep);
            }
            return;
        }
    }
    if let Some(stem) = w.strip_suffix("ion")
        && matches!(stem.as_bytes().last().copied(), Some(b's' | b't'))
        && measure(stem.as_bytes()) > 1
    {
        let keep = stem.len();
        w.truncate(keep);
    }
}

fn step5a(w: &mut String) {
    if let Some(stem) = w.strip_suffix('e') {
        let m = measure(stem.as_bytes());
        if m > 1 || (m == 1 && !ends_cvc(stem.as_bytes())) {
            w.pop();
        }
    }
}

fn step5b(w: &mut String) {
    if w.ends_with("ll") && measure(w.as_bytes()) > 1 {
        w.pop();
    }
}

#[cfg(test)]
#[path = "stem-tests.rs"]
mod tests;
