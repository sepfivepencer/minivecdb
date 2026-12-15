//! Tokenizer for notes and code.
//!
//! - Lowercases and splits on anything that is not a letter, digit or `_`.
//! - Keeps code identifiers whole **and** also emits their parts:
//!   `read_page` → `read_page`, `read`, `page`; `BufferPool` →
//!   `bufferpool`, `buffer`, `pool`. A search for the exact identifier
//!   matches, and so does a search for one of its words.
//! - Drops a small list of English stop words and single characters.
//! - No stemming: exact names matter more than morphology for this use, and
//!   the vector side covers synonyms and word forms.

const STOP: [&str; 33] = [
    "a", "an", "and", "are", "as", "at", "be", "by", "for", "from", "has", "in", "is", "it", "its",
    "of", "on", "or", "that", "the", "this", "to", "was", "were", "will", "with", "what", "how",
    "why", "when", "do", "does", "can",
];

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Split camelCase / PascalCase / snake_case into lowercase parts.
fn sub_parts(word: &str) -> Vec<String> {
    let mut parts = Vec::new();
    for piece in word.split('_').filter(|p| !p.is_empty()) {
        let chars: Vec<char> = piece.chars().collect();
        let mut start = 0;
        for i in 1..chars.len() {
            let boundary = (chars[i].is_uppercase() && chars[i - 1].is_lowercase())
                || (chars[i].is_uppercase()
                    && i + 1 < chars.len()
                    && chars[i + 1].is_lowercase()
                    && chars[i - 1].is_uppercase())
                || (chars[i].is_ascii_digit() != chars[i - 1].is_ascii_digit());
            if boundary {
                parts.push(chars[start..i].iter().collect::<String>().to_lowercase());
                start = i;
            }
        }
        parts.push(chars[start..].iter().collect::<String>().to_lowercase());
    }
    parts
}

fn keep(t: &str) -> bool {
    t.chars().count() > 1 && !STOP.contains(&t)
}

/// Tokens of `text`, in order, with duplicates (term frequency matters).
pub fn tokenize(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for word in text
        .split(|c: char| !is_word_char(c))
        .filter(|w| !w.is_empty())
    {
        let whole = word.to_lowercase();
        let parts = sub_parts(word);
        if keep(&whole) {
            out.push(whole.clone());
        }
        if parts.len() > 1 {
            for p in parts {
                if p != whole && keep(&p) {
                    out.push(p);
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_and_stop_words() {
        assert_eq!(
            tokenize("The B+ tree is a balanced tree!"),
            vec!["tree", "balanced", "tree"]
        );
    }

    #[test]
    fn code_identifiers_kept_and_split() {
        assert_eq!(tokenize("read_page"), vec!["read_page", "read", "page"]);
        assert_eq!(tokenize("BufferPool"), vec!["bufferpool", "buffer", "pool"]);
        assert_eq!(tokenize("HTTPServer"), vec!["httpserver", "http", "server"]);
        assert_eq!(tokenize("utf8"), vec!["utf8", "utf"]);
    }

    #[test]
    fn unicode_lowercase() {
        assert_eq!(tokenize("Straße Ünïcode"), vec!["straße", "ünïcode"]);
    }
}
