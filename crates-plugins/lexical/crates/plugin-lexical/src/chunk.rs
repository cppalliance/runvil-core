//! Paragraph, sentence, and word-boundary text chunking with optional overlap.

/// Maximum size constraint for [`chunk_text`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChunkUnit {
    /// Maximum Unicode scalar values per chunk.
    Chars(usize),
    /// Maximum whitespace-delimited words per chunk.
    Words(usize),
}

/// Options for [`chunk_text`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ChunkOpts {
    pub(crate) unit: ChunkUnit,
    pub(crate) overlap: usize,
}

impl Default for ChunkOpts {
    fn default() -> Self {
        Self {
            unit: ChunkUnit::Chars(1_200),
            overlap: 0,
        }
    }
}

/// Splits `text` into clean chunks respecting paragraph, sentence, and word
/// boundaries with optional overlap.
pub(crate) fn chunk_text(text: &str, opts: ChunkOpts) -> Vec<String> {
    if text.trim().is_empty() {
        return Vec::new();
    }
    let paragraphs = split_paragraphs(text);
    let mut pieces: Vec<(String, bool)> = Vec::new();
    for (p_idx, para) in paragraphs.into_iter().enumerate() {
        let sentences = split_sentences(&para);
        for (s_idx, sent) in sentences.into_iter().enumerate() {
            let new_para = p_idx > 0 && s_idx == 0;
            for (u_idx, sub) in split_oversized(&sent, opts.unit).into_iter().enumerate() {
                pieces.push((sub, new_para && u_idx == 0));
            }
        }
    }

    if pieces.is_empty() {
        return Vec::new();
    }

    let mut chunks: Vec<String> = Vec::new();
    let mut current = String::new();

    for (piece, starts_para) in pieces {
        if current.is_empty() {
            current.push_str(&piece);
            continue;
        }
        let sep = if starts_para { "\n\n" } else { " " };
        let candidate_len = match opts.unit {
            ChunkUnit::Chars(_) => {
                current.chars().count() + sep.chars().count() + piece.chars().count()
            }
            ChunkUnit::Words(_) => word_count(&current) + word_count(&piece),
        };
        let cap = match opts.unit {
            ChunkUnit::Chars(c) | ChunkUnit::Words(c) => c,
        };

        if candidate_len <= cap {
            current.push_str(sep);
            current.push_str(&piece);
        } else {
            let finished = std::mem::take(&mut current);
            let prefix = if opts.overlap > 0 {
                overlap_tail(&finished, opts.unit, opts.overlap)
            } else {
                String::new()
            };
            chunks.push(finished);

            if !prefix.is_empty() {
                let with_prefix_len = match opts.unit {
                    ChunkUnit::Chars(_) => prefix.chars().count() + 1 + piece.chars().count(),
                    ChunkUnit::Words(_) => word_count(&prefix) + word_count(&piece),
                };
                if with_prefix_len <= cap {
                    current.push_str(&prefix);
                    current.push(' ');
                }
            }
            current.push_str(&piece);
        }
    }

    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

/// Truncates `text` to at most `max_chars` Unicode scalar values, preferring a
/// whitespace boundary when one occurs at or after 60% of the budget.
pub(crate) fn truncate_word_boundary(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let byte_end = char_byte_index(text, max_chars);
    let prefix = &text[..byte_end];
    let min_keep = (max_chars * 3) / 5;
    if let Some((ws_byte, _)) = prefix.char_indices().rev().find(|(_, c)| c.is_whitespace()) {
        let cut = prefix[..ws_byte].trim_end();
        if cut.chars().count() >= min_keep {
            return cut.to_owned();
        }
    }
    prefix.trim_end().to_owned()
}

fn word_count(s: &str) -> usize {
    s.split_whitespace().count()
}

fn char_byte_index(s: &str, char_idx: usize) -> usize {
    s.char_indices()
        .nth(char_idx)
        .map_or(s.len(), |(byte, _)| byte)
}

fn split_paragraphs(text: &str) -> Vec<String> {
    let mut paragraphs = Vec::new();
    let mut buf = String::new();
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            if !buf.is_empty() {
                paragraphs.push(std::mem::take(&mut buf));
            }
        } else {
            if !buf.is_empty() {
                buf.push(' ');
            }
            buf.push_str(line);
        }
    }
    if !buf.is_empty() {
        paragraphs.push(buf);
    }
    paragraphs
}

fn split_sentences(para: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut start = 0_usize;
    let mut chars = para.char_indices().peekable();
    while let Some((_idx, ch)) = chars.next() {
        if matches!(ch, '.' | '!' | '?')
            && let Some(&(next_idx, next_ch)) = chars.peek()
            && next_ch.is_whitespace()
        {
            let slice = para[start..next_idx].trim();
            if !slice.is_empty() {
                out.push(slice.to_owned());
            }
            start = next_idx;
        }
    }
    let tail = para[start..].trim();
    if !tail.is_empty() {
        out.push(tail.to_owned());
    }
    out
}

fn split_oversized(segment: &str, unit: ChunkUnit) -> Vec<String> {
    match unit {
        ChunkUnit::Chars(cap) => {
            if segment.chars().count() <= cap {
                return vec![segment.to_owned()];
            }
            let mut out = Vec::new();
            let mut cur = String::new();
            for word in segment.split_whitespace() {
                let w_len = word.chars().count();
                if w_len > cap {
                    if !cur.is_empty() {
                        out.push(std::mem::take(&mut cur));
                    }
                    let mut rest = word;
                    while rest.chars().count() > cap {
                        let split = char_byte_index(rest, cap);
                        out.push(rest[..split].to_owned());
                        rest = &rest[split..];
                    }
                    if !rest.is_empty() {
                        cur.push_str(rest);
                    }
                } else if cur.is_empty() {
                    cur.push_str(word);
                } else if cur.chars().count() + 1 + w_len <= cap {
                    cur.push(' ');
                    cur.push_str(word);
                } else {
                    out.push(std::mem::take(&mut cur));
                    cur.push_str(word);
                }
            }
            if !cur.is_empty() {
                out.push(cur);
            }
            out
        }
        ChunkUnit::Words(cap) => {
            let words: Vec<&str> = segment.split_whitespace().collect();
            if words.len() <= cap {
                return vec![segment.to_owned()];
            }
            words.chunks(cap).map(|chunk| chunk.join(" ")).collect()
        }
    }
}

fn overlap_tail(chunk: &str, unit: ChunkUnit, overlap: usize) -> String {
    match unit {
        ChunkUnit::Chars(_) => {
            let total = chunk.chars().count();
            if total <= overlap {
                return chunk.to_owned();
            }
            let start_char = total - overlap;
            let start_byte = char_byte_index(chunk, start_char);
            let slice = &chunk[start_byte..];
            // Prefer starting on a clean word boundary if whitespace appears
            // inside the first half of the overlap window.
            if let Some((ws_byte, ch)) = slice.char_indices().find(|(_, c)| c.is_whitespace()) {
                let after = slice[ws_byte + ch.len_utf8()..].trim();
                if !after.is_empty() {
                    return after.to_owned();
                }
            }
            slice.trim().to_owned()
        }
        ChunkUnit::Words(_) => {
            let words: Vec<&str> = chunk.split_whitespace().collect();
            let keep = overlap.min(words.len());
            words[words.len() - keep..].join(" ")
        }
    }
}

#[cfg(test)]
#[path = "chunk-tests.rs"]
mod tests;
