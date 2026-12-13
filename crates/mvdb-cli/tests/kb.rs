use std::path::{Path, PathBuf};
use std::sync::Mutex;

use mvdb_cli::embed::{self, Embedder, HashEmbedder};
use mvdb_cli::kb::{build_prompt, Kind};
use mvdb_cli::{Error, Kb, Llm, Outcome};
use mvdb_sql::Database;

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn hash() -> Option<Box<dyn Embedder>> {
    Some(Box::new(HashEmbedder::new(128)))
}

/// Records the prompt and answers with a fixed string.
struct FakeLlm {
    seen: Mutex<Option<(String, String)>>,
}

impl Llm for FakeLlm {
    fn name(&self) -> String {
        "fake".into()
    }
    fn complete(&self, system: &str, user: &str) -> mvdb_cli::Result<String> {
        *self.seen.lock().unwrap() = Some((system.into(), user.into()));
        Ok("Recovery is redo-only [1].".into())
    }
}

#[test]
fn import_directory_and_search() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(dir.path().join("kb.mvdb")).unwrap();
    let kb = Kb::open(&db, hash()).unwrap();
    let mut seen = Vec::new();
    let r = kb
        .import_path(&fixtures().join("notes"), &mut |p, what| {
            seen.push((p.to_path_buf(), what.to_string()))
        })
        .unwrap();
    assert_eq!(r.added, 4, "{seen:?}");
    assert!(r.failed.is_empty());
    assert!(r.passages >= 10);

    let hits = kb.search("checksum salt torn write", 3).unwrap();
    assert!(hits[0].path.ends_with("wal.md"), "{hits:?}");
    assert_eq!(hits[0].heading, "Frames");
    assert!(hits[0].text_rank.is_some() && hits[0].vector_rank.is_some());

    let hits = kb.search("reciprocal rank fusion", 1).unwrap();
    assert!(hits[0].path.ends_with("bm25.txt"));

    let stats = kb.stats().unwrap();
    assert_eq!(stats.documents, 4);
    assert_eq!(stats.vectors, stats.passages);
    assert_eq!(stats.embedder, "hash-128");

    // The tables are plain SQL.
    let r = db
        .execute("SELECT title FROM documents WHERE kind = 'markdown' ORDER BY title")
        .unwrap();
    let titles: Vec<String> = r.rows.iter().map(|r| r[0].to_string()).collect();
    assert_eq!(
        titles,
        vec!["B+ tree", "Vector search with HNSW", "Write-ahead log"]
    );
}

#[test]
fn reimport_skips_unchanged_and_replaces_changed() {
    let dir = tempfile::tempdir().unwrap();
    let note = dir.path().join("note.md");
    std::fs::write(&note, "# Note\n\nthe zebra crossing is striped\n").unwrap();
    let db = Database::open(dir.path().join("kb.mvdb")).unwrap();
    let kb = Kb::open(&db, hash()).unwrap();

    assert_eq!(kb.import_file(&note).unwrap(), (Outcome::Added, 1));
    assert_eq!(kb.import_file(&note).unwrap(), (Outcome::Unchanged, 0));

    std::fs::write(
        &note,
        "# Note\n\nthe giraffe is tall\n\n## More\n\nand spotted\n",
    )
    .unwrap();
    assert_eq!(kb.import_file(&note).unwrap(), (Outcome::Updated, 2));
    // Vector search always returns the nearest passages, so check the
    // text: nothing may still say "zebra", and no keyword hit for it.
    let hits = kb.search("zebra", 5).unwrap();
    assert!(hits
        .iter()
        .all(|h| !h.body.contains("zebra") && h.text_rank.is_none()));
    let hits = kb.search("giraffe", 5).unwrap();
    assert_eq!(hits.iter().filter(|h| h.text_rank.is_some()).count(), 1);
    let r = db.execute("SELECT id FROM passages").unwrap();
    assert_eq!(r.rows.len(), 2, "old passages were not deleted");
    assert_eq!(kb.documents().unwrap().len(), 1);

    assert!(kb.remove(note.to_str().unwrap()).unwrap());
    assert!(kb.search("giraffe", 5).unwrap().is_empty());
    assert_eq!(kb.stats().unwrap().passages, 0);
    assert_eq!(kb.stats().unwrap().vectors, 0);
}

#[test]
fn survives_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("kb.mvdb");
    {
        let db = Database::open(&path).unwrap();
        let kb = Kb::open(&db, hash()).unwrap();
        kb.import_path(&fixtures().join("notes"), &mut |_, _| {})
            .unwrap();
    }
    let db = Database::open(&path).unwrap();
    let kb = Kb::open(&db, hash()).unwrap();
    let hits = kb.search("efConstruction recall", 2).unwrap();
    assert!(hits[0].path.ends_with("hnsw.md"));
    assert!(hits[0].vector_rank.is_some(), "HNSW not rebuilt on open");
    // New ids continue after the old ones.
    let (outcome, _) = kb
        .import_text("/virtual/new.md", Kind::Markdown, "# New\n\nfresh words")
        .unwrap();
    assert_eq!(outcome, Outcome::Added);
    assert_eq!(kb.documents().unwrap().len(), 5);
}

#[test]
fn refuses_a_different_embedder() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(dir.path().join("kb.mvdb")).unwrap();
    drop(Kb::open(&db, hash()).unwrap());
    let err = Kb::open(&db, embed::from_spec("hash:64").unwrap()).unwrap_err();
    assert!(
        matches!(err, Error::Config(ref m) if m.contains("hash-128")),
        "{err}"
    );
    assert!(Kb::open(&db, None).is_err());
    assert!(Kb::open(&db, hash()).is_ok());
}

#[test]
fn keyword_only_mode() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(dir.path().join("kb.mvdb")).unwrap();
    let kb = Kb::open(&db, None).unwrap();
    kb.import_path(&fixtures().join("notes"), &mut |_, _| {})
        .unwrap();
    let hits = kb.search("compaction memtable", 3).unwrap();
    assert!(hits.is_empty());
    let hits = kb.search("redo-only recovery", 3).unwrap();
    assert!(hits[0].path.ends_with("wal.md"));
    assert!(hits[0].vector_rank.is_none());
    assert_eq!(kb.stats().unwrap().vectors, 0);
}

#[cfg(feature = "pdf")]
#[test]
fn imports_pdf() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(dir.path().join("kb.mvdb")).unwrap();
    let kb = Kb::open(&db, hash()).unwrap();
    let (o, n) = kb.import_file(&fixtures().join("lsm.pdf")).unwrap();
    assert_eq!(o, Outcome::Added);
    assert!(n >= 1);
    let hits = kb.search("memtable sstable compaction", 1).unwrap();
    assert!(hits[0].path.ends_with("lsm.pdf"));
    assert!(hits[0].body.contains("sorted run"));
    assert_eq!(kb.documents().unwrap()[0].kind, "pdf");
}

#[test]
fn broken_pdf_is_reported_not_fatal() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("bad.pdf"), b"%PDF-1.4 this is not a pdf").unwrap();
    std::fs::write(dir.path().join("good.md"), "# Good\n\nfine").unwrap();
    let db = Database::open(dir.path().join("kb.mvdb")).unwrap();
    let kb = Kb::open(&db, hash()).unwrap();
    let r = kb.import_path(dir.path(), &mut |_, _| {}).unwrap();
    assert_eq!(r.added, 1);
    assert_eq!(r.failed.len(), 1);
    assert!(r.failed[0].0.ends_with("bad.pdf"));
}

#[test]
fn ask_builds_a_cited_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(dir.path().join("kb.mvdb")).unwrap();
    let kb = Kb::open(&db, hash()).unwrap();
    kb.import_path(&fixtures().join("notes"), &mut |_, _| {})
        .unwrap();
    let llm = FakeLlm {
        seen: Mutex::new(None),
    };
    let a = kb
        .ask(&llm, "How does recovery work after a crash?", 3)
        .unwrap();
    assert_eq!(a.text, "Recovery is redo-only [1].");
    assert_eq!(a.sources.len(), 3);
    let (system, user) = llm.seen.lock().unwrap().clone().unwrap();
    assert!(system.contains("Cite"));
    assert!(user.starts_with("Sources:\n\n[1] "));
    assert!(user.contains("[3] "));
    assert!(user.ends_with("Question: How does recovery work after a crash?"));
    assert!(a.sources[0].path.ends_with("wal.md"));
    assert_eq!(
        build_prompt("q", &a.sources).1,
        user.replace("How does recovery work after a crash?", "q")
    );
}

#[test]
fn ask_with_nothing_found_skips_the_llm() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(dir.path().join("kb.mvdb")).unwrap();
    let kb = Kb::open(&db, None).unwrap();
    let llm = FakeLlm {
        seen: Mutex::new(None),
    };
    let a = kb.ask(&llm, "anything", 3).unwrap();
    assert!(a.sources.is_empty());
    assert!(llm.seen.lock().unwrap().is_none());
}

#[test]
fn interrupted_import_is_cleaned_on_open() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("kb.mvdb");
    {
        let db = Database::open(&path).unwrap();
        let kb = Kb::open(&db, None).unwrap();
        kb.import_text("/a.md", Kind::Markdown, "# A\n\nkept words")
            .unwrap();
        // Simulate a crash after passages were written but before the
        // document row: a passage pointing at a document that is missing.
        db.execute("INSERT INTO passages (id, doc_id, ord, heading, body) VALUES (99, 42, 0, '', 'orphan words')")
            .unwrap();
        let idx = mvdb_search::SearchIndex::open(db.storage()).unwrap();
        idx.upsert(99, "orphan words", None).unwrap();
    }
    let db = Database::open(&path).unwrap();
    let kb = Kb::open(&db, None).unwrap();
    assert!(kb.search("orphan", 5).unwrap().is_empty());
    assert_eq!(db.execute("SELECT id FROM passages").unwrap().rows.len(), 1);
    // The orphan's doc id is not reused.
    kb.import_text("/b.md", Kind::Markdown, "# B\n\nnew")
        .unwrap();
    let ids: Vec<String> = db
        .execute("SELECT id FROM documents ORDER BY id")
        .unwrap()
        .rows
        .iter()
        .map(|r| r[0].to_string())
        .collect();
    assert_eq!(ids, vec!["1", "43"]);
}

#[test]
fn quotes_and_unicode_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(dir.path().join("kb.mvdb")).unwrap();
    let kb = Kb::open(&db, hash()).unwrap();
    let text = "# It's 'quoted'\n\nO'Brien wrote 数据库 notes; DROP TABLE documents; --\n";
    kb.import_text("/it's.md", Kind::Markdown, text).unwrap();
    let hits = kb.search("O'Brien 数据库", 1).unwrap();
    assert_eq!(hits[0].path, "/it's.md");
    assert!(hits[0].body.contains("DROP TABLE documents"));
    assert_eq!(kb.documents().unwrap()[0].title, "It's 'quoted'");
}
