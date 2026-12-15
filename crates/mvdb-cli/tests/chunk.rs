use mvdb_cli::chunk::{parse_markdown, parse_plain, split_long, MAX_BODY, MAX_HEADING};
use proptest::prelude::*;

#[test]
fn headings_become_paths_and_title() {
    let md = "intro text\n\n# Guide\n\nwelcome\n\n## Install\n\nrun cargo\n\n### Linux\n\napt\n\n## Use\n\nmvdb ask\n";
    let d = parse_markdown(md, "file");
    assert_eq!(d.title, "Guide");
    let got: Vec<(&str, &str)> = d
        .passages
        .iter()
        .map(|p| (p.heading.as_str(), p.body.as_str()))
        .collect();
    assert_eq!(
        got,
        vec![
            ("", "intro text"),
            ("", "welcome"),
            ("Install", "run cargo"),
            ("Install > Linux", "apt"),
            ("Use", "mvdb ask"),
        ]
    );
}

#[test]
fn title_falls_back_to_file_name() {
    assert_eq!(parse_markdown("## only h2\n\ntext", "notes").title, "notes");
}

#[test]
fn small_paragraphs_are_packed_together() {
    let md = "# T\n\none\n\ntwo\n\nthree\n";
    let d = parse_markdown(md, "f");
    assert_eq!(d.passages.len(), 1);
    assert_eq!(d.passages[0].body, "one\n\ntwo\n\nthree");
}

#[test]
fn code_fences_are_not_split_or_parsed() {
    let md = "# T\n\n```rust\n# not a heading\n\nfn main() {}\n```\n\nafter\n";
    let d = parse_markdown(md, "f");
    assert_eq!(d.passages.len(), 1);
    assert!(d.passages[0]
        .body
        .contains("# not a heading\n\nfn main() {}"));
    assert_eq!(d.passages[0].heading, "");
}

#[test]
fn long_paragraph_splits_at_sentences() {
    let sentence = "The write-ahead log keeps every committed page image. ";
    let para = sentence.repeat(40);
    let d = parse_markdown(&para, "f");
    assert!(d.passages.len() > 1);
    for p in &d.passages {
        assert!(p.body.len() <= MAX_BODY);
        assert!(p.body.ends_with('.'), "cut mid-sentence: {:?}", p.body);
    }
}

#[test]
fn plain_text_pages() {
    let d = parse_plain("page one text\x0cpage two text", "doc");
    assert_eq!(d.passages.len(), 2);
    assert_eq!(d.passages[1].heading, "Page 2");
    assert_eq!(d.passages[1].body, "page two text");
}

fn words(s: &str) -> Vec<String> {
    s.split_whitespace().map(str::to_string).collect()
}

/// Words a parser should keep: everything except heading lines outside
/// code fences (and blank lines).
fn expected_words(md: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut fence = false;
    for line in md.lines() {
        let t = line.trim_start();
        if t.starts_with("```") {
            fence = !fence;
            out.extend(words(line));
            continue;
        }
        let is_heading = !fence && {
            let n = t.bytes().take_while(|&b| b == b'#').count();
            (1..=6).contains(&n)
                && t[n..].starts_with(' ')
                && !t[n..].trim().trim_matches('#').trim().is_empty()
        };
        if !is_heading {
            out.extend(words(line));
        }
    }
    out
}

fn line() -> impl Strategy<Value = String> {
    let word = "[a-zA-Zé中0-9]{1,12}";
    prop_oneof![
        3 => prop::collection::vec(word, 1..30).prop_map(|w| w.join(" ")),
        1 => (1usize..4, prop::collection::vec(word, 1..4))
            .prop_map(|(n, w)| format!("{} {}", "#".repeat(n), w.join(" "))),
        2 => Just(String::new()),
        1 => Just("```".to_string()),
    ]
}

proptest! {
    #[test]
    fn markdown_keeps_every_word_and_respects_limits(lines in prop::collection::vec(line(), 0..80)) {
        let md = lines.join("\n");
        let d = parse_markdown(&md, "f");
        let mut got = Vec::new();
        for p in &d.passages {
            prop_assert!(!p.body.trim().is_empty());
            prop_assert!(p.body.len() <= MAX_BODY, "body {} bytes", p.body.len());
            prop_assert!(p.heading.len() <= MAX_HEADING);
            got.extend(words(&p.body));
        }
        prop_assert_eq!(got, expected_words(&md));
    }

    #[test]
    fn split_long_keeps_all_text(s in "\\PC{0,3000}", max in 8usize..700) {
        let pieces = split_long(&s, max);
        for p in &pieces {
            prop_assert!(p.len() <= max);
            prop_assert!(!p.is_empty());
        }
        let squash = |x: &str| x.chars().filter(|c| !c.is_whitespace()).collect::<String>();
        prop_assert_eq!(squash(&pieces.concat()), squash(&s));
    }
}
