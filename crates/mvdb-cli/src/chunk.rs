//! Split documents into passages small enough to retrieve and to quote.
//!
//! Retrieval works on passages, not whole files: a question about "how
//! the WAL checksum works" should pull the two paragraphs that explain it,
//! not a 30 KB design doc. Each passage keeps the heading path it sits
//! under ("Recovery > Checkpoints"), which helps both ranking (the heading
//! words are indexed) and the reader (citations say where the text is).
//!
//! Rules:
//! - Blocks are paragraphs (split on blank lines) and fenced code blocks
//!   (kept whole when they fit).
//! - Blocks under the same heading are packed greedily into passages of
//!   at most [`MAX_BODY`] bytes.
//! - A block that is too big on its own is cut at a line end, sentence
//!   end or space in the second half of the window, and only as a last
//!   resort mid-word (always on a UTF-8 character boundary).

/// Maximum passage body size in bytes. A passage row (ids + heading +
/// body) must fit in one B+ tree value (1024 bytes).
pub const MAX_BODY: usize = 640;
/// Maximum heading path size in bytes.
pub const MAX_HEADING: usize = 160;

/// One retrievable piece of a document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Passage {
    /// Heading path below the title, like `Install > Linux`. Empty before
    /// the first heading and directly under the title.
    pub heading: String,
    /// Passage text (at most [`MAX_BODY`] bytes).
    pub body: String,
}

/// A parsed document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedDoc {
    /// Title: the first `# ` heading, or the fallback (usually the file name).
    pub title: String,
    /// Passages in document order.
    pub passages: Vec<Passage>,
}

/// Parse Markdown into passages.
pub fn parse_markdown(text: &str, fallback_title: &str) -> ParsedDoc {
    let text = strip_front_matter(text);
    let mut title: Option<String> = None;
    let mut stack: Vec<(usize, String)> = Vec::new();
    let mut sections: Vec<(String, Vec<String>)> = vec![(String::new(), Vec::new())];
    let mut para = String::new();
    let mut fence: Option<&str> = None;

    fn flush(para: &mut String, sections: &mut [(String, Vec<String>)]) {
        let p = para.trim();
        if !p.is_empty() {
            sections.last_mut().unwrap().1.push(p.to_string());
        }
        para.clear();
    }

    for line in text.lines() {
        let trimmed = line.trim_start();
        if let Some(marker) = fence {
            para.push_str(line);
            para.push('\n');
            if trimmed.starts_with(marker) {
                fence = None;
                flush(&mut para, &mut sections);
            }
            continue;
        }
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            flush(&mut para, &mut sections);
            fence = Some(&trimmed[..3]);
            para.push_str(line);
            para.push('\n');
            continue;
        }
        if let Some((level, h)) = heading(trimmed) {
            flush(&mut para, &mut sections);
            stack.retain(|(l, _)| *l < level);
            if level == 1 && title.is_none() {
                // The first H1 is the document title, which is stored on
                // the document; repeating it in every heading path adds
                // nothing.
                title = Some(h);
            } else {
                stack.push((level, h));
            }
            let path = stack
                .iter()
                .map(|(_, h)| h.as_str())
                .collect::<Vec<_>>()
                .join(" > ");
            sections.push((truncate(&path, MAX_HEADING).to_string(), Vec::new()));
            continue;
        }
        if trimmed.is_empty() {
            flush(&mut para, &mut sections);
        } else {
            para.push_str(line.trim_end());
            para.push('\n');
        }
    }
    flush(&mut para, &mut sections);

    let mut passages = Vec::new();
    for (heading, blocks) in sections {
        for body in pack(&blocks, MAX_BODY) {
            passages.push(Passage {
                heading: heading.clone(),
                body,
            });
        }
    }
    ParsedDoc {
        title: title.unwrap_or_else(|| fallback_title.to_string()),
        passages,
    }
}

/// Parse plain text (or text extracted from a PDF). Form feeds (`\x0c`)
/// are treated as page breaks and become `Page N` headings.
pub fn parse_plain(text: &str, title: &str) -> ParsedDoc {
    let pages: Vec<&str> = text.split('\x0c').collect();
    let paged = pages.iter().filter(|p| !p.trim().is_empty()).count() > 1;
    let mut passages = Vec::new();
    for (i, page) in pages.iter().enumerate() {
        let blocks: Vec<String> = page
            .split("\n\n")
            .map(|b| b.split_whitespace().collect::<Vec<_>>().join(" "))
            .filter(|b| !b.is_empty())
            .collect();
        let heading = if paged {
            format!("Page {}", i + 1)
        } else {
            String::new()
        };
        for body in pack(&blocks, MAX_BODY) {
            passages.push(Passage {
                heading: heading.clone(),
                body,
            });
        }
    }
    ParsedDoc {
        title: title.to_string(),
        passages,
    }
}

/// `## Title` → `(2, "Title")`.
fn heading(line: &str) -> Option<(usize, String)> {
    let level = line.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&level) {
        return None;
    }
    let rest = &line[level..];
    if !rest.is_empty() && !rest.starts_with(' ') && !rest.starts_with('\t') {
        return None; // `#hashtag`, not a heading
    }
    let h = rest.trim().trim_end_matches('#').trim();
    (!h.is_empty()).then(|| (level, h.to_string()))
}

fn strip_front_matter(text: &str) -> &str {
    let Some(rest) = text.strip_prefix("---\n") else {
        return text;
    };
    match rest.find("\n---") {
        Some(end) => {
            let after = &rest[end + 4..];
            after.strip_prefix('\n').unwrap_or(after)
        }
        None => text,
    }
}

/// Greedily pack blocks into passages of at most `max` bytes.
fn pack(blocks: &[String], max: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for block in blocks {
        let pieces = if block.len() > max {
            split_long(block, max)
        } else {
            vec![block.clone()]
        };
        for piece in pieces {
            if !cur.is_empty() && cur.len() + 2 + piece.len() > max {
                out.push(std::mem::take(&mut cur));
            }
            if !cur.is_empty() {
                cur.push_str("\n\n");
            }
            cur.push_str(&piece);
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Cut `s` into pieces of at most `max` bytes at natural boundaries.
pub fn split_long(s: &str, max: usize) -> Vec<String> {
    assert!(max >= 8, "max too small");
    let mut out = Vec::new();
    let mut rest = s.trim();
    while rest.len() > max {
        let window = truncate(rest, max);
        let half = window.len() / 2;
        let cut = last_boundary(window, half, |c, next| c == '\n' && next.is_some())
            .or_else(|| {
                last_boundary(window, half, |c, next| {
                    matches!(c, '.' | '!' | '?' | '。') && next.map_or(true, char::is_whitespace)
                })
            })
            .or_else(|| last_boundary(window, half, |c, _| c.is_whitespace()))
            .unwrap_or(window.len());
        let piece = rest[..cut].trim();
        if !piece.is_empty() {
            out.push(piece.to_string());
        }
        rest = rest[cut..].trim_start();
    }
    if !rest.is_empty() {
        out.push(rest.to_string());
    }
    out
}

/// Byte offset just after the last char in `window[min..]` matching `pred`
/// (which also sees the following char).
fn last_boundary(
    window: &str,
    min: usize,
    pred: impl Fn(char, Option<char>) -> bool,
) -> Option<usize> {
    let mut best = None;
    let mut it = window.char_indices().peekable();
    while let Some((i, c)) = it.next() {
        let next = it.peek().map(|&(_, n)| n);
        let end = i + c.len_utf8();
        if end > min && pred(c, next) {
            best = Some(end);
        }
    }
    best
}

/// Longest prefix of `s` that is at most `max` bytes and ends on a char
/// boundary.
pub fn truncate(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headings_parse() {
        assert_eq!(heading("# A"), Some((1, "A".into())));
        assert_eq!(heading("### B ###"), Some((3, "B".into())));
        assert_eq!(heading("#tag"), None);
        assert_eq!(heading("####### seven"), None);
        assert_eq!(heading("#"), None);
    }

    #[test]
    fn front_matter_is_skipped() {
        let d = parse_markdown("---\ntitle: x\n---\n# Real\n\nbody", "f");
        assert_eq!(d.title, "Real");
        assert_eq!(d.passages.len(), 1);
        assert_eq!(d.passages[0].body, "body");
    }
}
