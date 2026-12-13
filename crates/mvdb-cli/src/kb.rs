//! The knowledge base: documents and passages in SQL tables, plus a
//! hybrid (BM25 + HNSW) index over the passages, all in one file.
//!
//! Tables (query them yourself with `mvdb sql`):
//!
//! ```sql
//! documents (id INTEGER PRIMARY KEY, path TEXT, title TEXT, kind TEXT, hash TEXT, passages INT, bytes INT)
//! passages  (id INTEGER PRIMARY KEY, doc_id INT, ord INT, heading TEXT, body TEXT)
//! kb_meta   (name TEXT, value TEXT)
//! ```
//!
//! A passage id is also its id in the search index.
//!
//! Crash safety: each SQL statement and each index update is its own
//! transaction. Import writes passages first and the `documents` row
//! last, so a document row means "fully imported". On open, passages
//! whose document row is missing (an import that was killed) are deleted.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use mvdb_search::{Params, SearchIndex};
use mvdb_sql::{Database, Value};

use crate::chunk::{self, ParsedDoc};
use crate::embed::{fnv1a, Embedder};
use crate::llm::Llm;
use crate::{Error, Result};

const EMBED_BATCH: usize = 32;
/// Use exact (flat) vector search below this many passages; see
/// [`mvdb_search::Params::flat_below`]. A one-shot CLI command would
/// otherwise rebuild the HNSW graph on every run.
pub const FLAT_BELOW: usize = 20_000;
const INSERT_BATCH: usize = 16;

/// A knowledge base over an open [`Database`].
pub struct Kb<'db> {
    db: &'db Database,
    index: SearchIndex<'db>,
    embedder: Option<Box<dyn Embedder>>,
    embedder_name: String,
    ids: Mutex<Ids>,
}

impl std::fmt::Debug for Kb<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Kb")
            .field("embedder", &self.embedder_name)
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
struct Ids {
    next_doc: i64,
    next_passage: i64,
}

/// What happened to one imported file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// New document.
    Added,
    /// Content changed; old passages were replaced.
    Updated,
    /// Same content as last time; nothing done.
    Unchanged,
}

/// Summary of an import.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ImportReport {
    /// New documents.
    pub added: usize,
    /// Re-imported documents whose content changed.
    pub updated: usize,
    /// Documents with unchanged content.
    pub unchanged: usize,
    /// Passages written.
    pub passages: usize,
    /// Files that could not be imported, with the reason.
    pub failed: Vec<(PathBuf, String)>,
}

/// One retrieved passage.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchHit {
    /// Passage id.
    pub passage_id: i64,
    /// Document path.
    pub path: String,
    /// Document title.
    pub title: String,
    /// Heading path inside the document.
    pub heading: String,
    /// Passage text.
    pub body: String,
    /// Fused RRF score.
    pub score: f64,
    /// Rank in the keyword list (1-based).
    pub text_rank: Option<usize>,
    /// Rank in the vector list (1-based).
    pub vector_rank: Option<usize>,
}

/// An answer with the passages it was based on.
#[derive(Debug, Clone, PartialEq)]
pub struct Answer {
    /// The model's answer, citing sources as `[n]`.
    pub text: String,
    /// Sources, numbered from 1 in this order.
    pub sources: Vec<SearchHit>,
}

/// One row of [`Kb::documents`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocInfo {
    /// Document id.
    pub id: i64,
    /// Path.
    pub path: String,
    /// Title.
    pub title: String,
    /// `markdown`, `text` or `pdf`.
    pub kind: String,
    /// Number of passages.
    pub passages: i64,
}

/// Knowledge-base counters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stats {
    /// Documents.
    pub documents: u64,
    /// Passages.
    pub passages: u64,
    /// Passages with a vector.
    pub vectors: u64,
    /// Embedder name (`none` for keyword-only).
    pub embedder: String,
}

/// File kinds the importer understands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// `.md`, `.markdown`
    Markdown,
    /// `.txt`
    Text,
    /// `.pdf`
    Pdf,
}

impl Kind {
    /// Kind from a file extension, if supported.
    pub fn from_path(p: &Path) -> Option<Kind> {
        let ext = p.extension()?.to_str()?.to_ascii_lowercase();
        match ext.as_str() {
            "md" | "markdown" | "mdx" => Some(Kind::Markdown),
            "txt" | "text" | "rst" => Some(Kind::Text),
            "pdf" => Some(Kind::Pdf),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Kind::Markdown => "markdown",
            Kind::Text => "text",
            Kind::Pdf => "pdf",
        }
    }
}

/// Quote a string as a SQL literal.
pub fn sql_str(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

fn as_int(v: &Value) -> i64 {
    match v {
        Value::Int(i) => *i,
        _ => 0,
    }
}

fn as_text(v: &Value) -> String {
    match v {
        Value::Text(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

impl<'db> Kb<'db> {
    /// Open (creating the tables if needed). `embedder` must match the one
    /// the knowledge base was built with; `None` means keyword-only.
    pub fn open(db: &'db Database, embedder: Option<Box<dyn Embedder>>) -> Result<Self> {
        for ddl in [
            "CREATE TABLE documents (id INTEGER PRIMARY KEY, path TEXT NOT NULL, title TEXT, \
             kind TEXT, hash TEXT, passages INT, bytes INT)",
            "CREATE TABLE passages (id INTEGER PRIMARY KEY, doc_id INT NOT NULL, ord INT NOT NULL, \
             heading TEXT, body TEXT NOT NULL)",
            "CREATE TABLE kb_meta (name TEXT NOT NULL, value TEXT)",
        ] {
            match db.execute(ddl) {
                Ok(_) => {}
                Err(mvdb_sql::Error::Semantic(m)) if m.contains("already exists") => {}
                Err(e) => return Err(e.into()),
            }
        }
        let embedder_name = embedder.as_ref().map_or("none".into(), |e| e.name());
        let params = Params {
            flat_below: FLAT_BELOW,
            ..Params::default()
        };
        let index = SearchIndex::open_with(db.storage(), params)?;
        let kb = Kb {
            db,
            index,
            embedder,
            embedder_name,
            ids: Mutex::new(Ids {
                next_doc: 1,
                next_passage: 1,
            }),
        };
        kb.check_embedder()?;
        kb.repair()?;
        Ok(kb)
    }

    /// The SQL database underneath.
    pub fn db(&self) -> &'db Database {
        self.db
    }

    /// Name of the embedder in use (`none` for keyword-only).
    pub fn embedder_name(&self) -> &str {
        &self.embedder_name
    }

    fn meta(&self, key: &str) -> Result<Option<String>> {
        let r = self.db.execute(&format!(
            "SELECT value FROM kb_meta WHERE name = {}",
            sql_str(key)
        ))?;
        Ok(r.rows.first().map(|row| as_text(&row[0])))
    }

    fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        self.db.execute(&format!(
            "DELETE FROM kb_meta WHERE name = {}",
            sql_str(key)
        ))?;
        self.db.execute(&format!(
            "INSERT INTO kb_meta (name, value) VALUES ({}, {})",
            sql_str(key),
            sql_str(value)
        ))?;
        Ok(())
    }

    /// Vectors from different models cannot be compared, so refuse to mix.
    fn check_embedder(&self) -> Result<()> {
        match self.meta("embedder")? {
            Some(stored) if stored != self.embedder_name => Err(Error::Config(format!(
                "this knowledge base was built with embedder `{stored}`, but `{}` was given; \
                 use the same embedder (MVDB_EMBEDDER / --embedder) or import into a new file",
                self.embedder_name
            ))),
            Some(_) => Ok(()),
            None => self.set_meta("embedder", &self.embedder_name),
        }
    }

    /// Delete passages left behind by an interrupted import and find the
    /// next free ids.
    fn repair(&self) -> Result<()> {
        let docs: HashSet<i64> = self
            .db
            .execute("SELECT id FROM documents")?
            .rows
            .iter()
            .map(|r| as_int(&r[0]))
            .collect();
        let mut max_doc = docs.iter().copied().max().unwrap_or(0);
        let mut max_passage = 0;
        let mut orphans = Vec::new();
        for r in self.db.execute("SELECT id, doc_id FROM passages")?.rows {
            let (id, doc) = (as_int(&r[0]), as_int(&r[1]));
            max_passage = max_passage.max(id);
            max_doc = max_doc.max(doc);
            if !docs.contains(&doc) {
                orphans.push(id);
            }
        }
        for id in orphans {
            self.index.remove(id as u64)?;
            self.db
                .execute(&format!("DELETE FROM passages WHERE id = {id}"))?;
        }
        *self.ids.lock().unwrap() = Ids {
            next_doc: max_doc + 1,
            next_passage: max_passage + 1,
        };
        Ok(())
    }

    /// Import a file or (recursively) a directory. Unsupported file types
    /// inside directories are skipped silently; `progress` is called once
    /// per file with a short status.
    pub fn import_path(
        &self,
        path: &Path,
        progress: &mut dyn FnMut(&Path, &str),
    ) -> Result<ImportReport> {
        let mut files = Vec::new();
        collect_files(path, true, &mut files)?;
        files.sort();
        let mut report = ImportReport::default();
        for file in files {
            match self.import_file(&file) {
                Ok((outcome, n)) => {
                    match outcome {
                        Outcome::Added => report.added += 1,
                        Outcome::Updated => report.updated += 1,
                        Outcome::Unchanged => report.unchanged += 1,
                    }
                    report.passages += n;
                    let what = match outcome {
                        Outcome::Added => format!("added, {}", plural(n, "passage")),
                        Outcome::Updated => format!("updated, {}", plural(n, "passage")),
                        Outcome::Unchanged => "unchanged".into(),
                    };
                    progress(&file, &what);
                }
                Err(e) => {
                    progress(&file, &format!("failed: {e}"));
                    report.failed.push((file, e.to_string()));
                }
            }
        }
        Ok(report)
    }

    /// Import one file. Returns the outcome and the number of passages written.
    pub fn import_file(&self, file: &Path) -> Result<(Outcome, usize)> {
        let kind = Kind::from_path(file)
            .ok_or_else(|| Error::Config(format!("unsupported file type: {}", file.display())))?;
        let bytes = std::fs::read(file)?;
        let path = std::fs::canonicalize(file)?.to_string_lossy().into_owned();
        let stem = file
            .file_stem()
            .map_or_else(|| path.clone(), |s| s.to_string_lossy().into_owned());
        let hash = format!("{:016x}", fnv1a(&bytes));
        if let Some((_, old_hash)) = self.find_doc(&path)? {
            if old_hash == hash {
                return Ok((Outcome::Unchanged, 0));
            }
        }
        let text = match kind {
            Kind::Pdf => pdf_text(&bytes)?,
            _ => String::from_utf8_lossy(&bytes).into_owned(),
        };
        let parsed = match kind {
            Kind::Markdown => chunk::parse_markdown(&text, &stem),
            _ => chunk::parse_plain(&text, &stem),
        };
        self.import_parsed(&path, kind, &hash, bytes.len(), &parsed)
    }

    /// Import already-parsed text under `path` (the identity of the
    /// document: importing the same path again replaces it).
    pub fn import_text(&self, path: &str, kind: Kind, text: &str) -> Result<(Outcome, usize)> {
        let hash = format!("{:016x}", fnv1a(text.as_bytes()));
        if let Some((_, old)) = self.find_doc(path)? {
            if old == hash {
                return Ok((Outcome::Unchanged, 0));
            }
        }
        let stem = Path::new(path)
            .file_stem()
            .map_or_else(|| path.to_string(), |s| s.to_string_lossy().into_owned());
        let parsed = match kind {
            Kind::Markdown => chunk::parse_markdown(text, &stem),
            _ => chunk::parse_plain(text, &stem),
        };
        self.import_parsed(path, kind, &hash, text.len(), &parsed)
    }

    fn find_doc(&self, path: &str) -> Result<Option<(i64, String)>> {
        let r = self.db.execute(&format!(
            "SELECT id, hash FROM documents WHERE path = {}",
            sql_str(path)
        ))?;
        Ok(r.rows
            .first()
            .map(|row| (as_int(&row[0]), as_text(&row[1]))))
    }

    fn import_parsed(
        &self,
        path: &str,
        kind: Kind,
        hash: &str,
        bytes: usize,
        parsed: &ParsedDoc,
    ) -> Result<(Outcome, usize)> {
        // Embed first: if the embedder fails, nothing has changed yet.
        let texts: Vec<String> = parsed
            .passages
            .iter()
            .map(|p| index_text(&parsed.title, &p.heading, &p.body))
            .collect();
        let vectors: Option<Vec<Vec<f32>>> = match &self.embedder {
            None => None,
            Some(e) => {
                let mut all = Vec::with_capacity(texts.len());
                for batch in texts.chunks(EMBED_BATCH) {
                    let refs: Vec<&str> = batch.iter().map(String::as_str).collect();
                    all.extend(e.embed(&refs)?);
                }
                Some(all)
            }
        };

        let (outcome, doc_id) = match self.find_doc(path)? {
            Some((id, _)) => {
                self.delete_doc(id)?;
                (Outcome::Updated, id)
            }
            None => {
                let mut ids = self.ids.lock().unwrap();
                ids.next_doc += 1;
                (Outcome::Added, ids.next_doc - 1)
            }
        };
        let first = {
            let mut ids = self.ids.lock().unwrap();
            let first = ids.next_passage;
            ids.next_passage += parsed.passages.len() as i64;
            first
        };

        for (b, batch) in parsed.passages.chunks(INSERT_BATCH).enumerate() {
            let rows: Vec<String> = batch
                .iter()
                .enumerate()
                .map(|(i, p)| {
                    let ord = b * INSERT_BATCH + i;
                    format!(
                        "({}, {doc_id}, {ord}, {}, {})",
                        first + ord as i64,
                        sql_str(&p.heading),
                        sql_str(&p.body)
                    )
                })
                .collect();
            self.db.execute(&format!(
                "INSERT INTO passages (id, doc_id, ord, heading, body) VALUES {}",
                rows.join(", ")
            ))?;
        }
        for (i, text) in texts.iter().enumerate() {
            let v = vectors.as_ref().map(|v| v[i].as_slice());
            self.index.upsert((first + i as i64) as u64, text, v)?;
        }
        // Last: the document row marks the import as complete.
        self.db.execute(&format!(
            "INSERT INTO documents (id, path, title, kind, hash, passages, bytes) \
             VALUES ({doc_id}, {}, {}, {}, {}, {}, {bytes})",
            sql_str(path),
            sql_str(chunk::truncate(&parsed.title, 200)),
            sql_str(kind.as_str()),
            sql_str(hash),
            parsed.passages.len()
        ))?;
        Ok((outcome, parsed.passages.len()))
    }

    fn delete_doc(&self, id: i64) -> Result<()> {
        let r = self
            .db
            .execute(&format!("SELECT id FROM passages WHERE doc_id = {id}"))?;
        // Document row first: from here on the passages are orphans that
        // `repair` would also clean up.
        self.db
            .execute(&format!("DELETE FROM documents WHERE id = {id}"))?;
        for row in &r.rows {
            self.index.remove(as_int(&row[0]) as u64)?;
        }
        self.db
            .execute(&format!("DELETE FROM passages WHERE doc_id = {id}"))?;
        Ok(())
    }

    /// Remove a document by path. Returns whether it existed.
    pub fn remove(&self, path: &str) -> Result<bool> {
        let path = std::fs::canonicalize(path)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| path.to_string());
        match self.find_doc(&path)? {
            Some((id, _)) => {
                self.delete_doc(id)?;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// Hybrid search: BM25 over the passage text fused with vector
    /// similarity (when an embedder is configured).
    pub fn search(&self, query: &str, k: usize) -> Result<Vec<SearchHit>> {
        let qvec = match &self.embedder {
            Some(e) if self.index.vector_count() > 0 => e.embed(&[query])?.pop(),
            _ => None,
        };
        let hits = self.index.search_hybrid(query, qvec.as_deref(), k)?;
        let mut docs: HashMap<i64, (String, String)> = HashMap::new();
        let mut out = Vec::with_capacity(hits.len());
        for h in hits {
            let r = self.db.execute(&format!(
                "SELECT doc_id, heading, body FROM passages WHERE id = {}",
                h.id
            ))?;
            let Some(row) = r.rows.first() else {
                continue; // index entry without a row: interrupted import
            };
            let doc_id = as_int(&row[0]);
            let (path, title) = match docs.entry(doc_id) {
                Entry::Occupied(e) => e.get().clone(),
                Entry::Vacant(e) => {
                    let d = self.db.execute(&format!(
                        "SELECT path, title FROM documents WHERE id = {doc_id}"
                    ))?;
                    let Some(d) = d.rows.first() else { continue };
                    e.insert((as_text(&d[0]), as_text(&d[1]))).clone()
                }
            };
            out.push(SearchHit {
                passage_id: h.id as i64,
                path,
                title,
                heading: as_text(&row[1]),
                body: as_text(&row[2]),
                score: h.score,
                text_rank: h.text_rank,
                vector_rank: h.vector_rank,
            });
        }
        Ok(out)
    }

    /// Retrieve `k` passages and ask `llm` to answer from them.
    pub fn ask(&self, llm: &dyn Llm, question: &str, k: usize) -> Result<Answer> {
        let sources = self.search(question, k)?;
        if sources.is_empty() {
            return Ok(Answer {
                text: "I found nothing in the knowledge base about that.".into(),
                sources,
            });
        }
        let (system, user) = build_prompt(question, &sources);
        let text = llm.complete(&system, &user)?;
        Ok(Answer { text, sources })
    }

    /// All documents, by id.
    pub fn documents(&self) -> Result<Vec<DocInfo>> {
        let r = self
            .db
            .execute("SELECT id, path, title, kind, passages FROM documents ORDER BY id")?;
        Ok(r.rows
            .iter()
            .map(|row| DocInfo {
                id: as_int(&row[0]),
                path: as_text(&row[1]),
                title: as_text(&row[2]),
                kind: as_text(&row[3]),
                passages: as_int(&row[4]),
            })
            .collect())
    }

    /// Counters.
    pub fn stats(&self) -> Result<Stats> {
        let docs = self.documents()?;
        Ok(Stats {
            documents: docs.len() as u64,
            passages: docs.iter().map(|d| d.passages as u64).sum(),
            vectors: self.index.vector_count() as u64,
            embedder: self.embedder_name.clone(),
        })
    }
}

fn plural(n: usize, word: &str) -> String {
    if n == 1 {
        format!("1 {word}")
    } else {
        format!("{n} {word}s")
    }
}

/// Text that goes into the search index for a passage: title and heading
/// words help ranking ("WAL" in a heading should match a WAL question).
fn index_text(title: &str, heading: &str, body: &str) -> String {
    format!("{title}\n{heading}\n{body}")
}

/// System prompt and user message for a RAG answer.
pub fn build_prompt(question: &str, sources: &[SearchHit]) -> (String, String) {
    let system = "You answer questions using only the numbered sources below, which come from \
the user's own notes and documents. Cite the sources you use inline, like [1] or [2][3]. \
If the sources do not contain the answer, say that plainly instead of guessing. \
Be concise and concrete."
        .to_string();
    let mut user = String::from("Sources:\n\n");
    for (i, s) in sources.iter().enumerate() {
        let place = if s.heading.is_empty() {
            s.title.clone()
        } else {
            format!("{} > {}", s.title, s.heading)
        };
        user.push_str(&format!(
            "[{}] {} ({})\n{}\n\n",
            i + 1,
            place,
            s.path,
            s.body
        ));
    }
    user.push_str(&format!("Question: {question}"));
    (system, user)
}

fn collect_files(path: &Path, top: bool, out: &mut Vec<PathBuf>) -> Result<()> {
    let meta = std::fs::metadata(path)?;
    if meta.is_dir() {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if !top && (name.starts_with('.') || name == "target" || name == "node_modules") {
            return Ok(());
        }
        for entry in std::fs::read_dir(path)? {
            collect_files(&entry?.path(), false, out)?;
        }
    } else if top || Kind::from_path(path).is_some() {
        out.push(path.to_path_buf());
    }
    Ok(())
}

#[cfg(feature = "pdf")]
fn pdf_text(bytes: &[u8]) -> Result<String> {
    // The PDF parser can panic on malformed files; one bad PDF must not
    // abort a whole import.
    match std::panic::catch_unwind(|| pdf_extract::extract_text_from_mem(bytes)) {
        Ok(Ok(t)) => Ok(t),
        Ok(Err(e)) => Err(Error::Config(format!("cannot read PDF: {e}"))),
        Err(_) => Err(Error::Config("cannot read PDF: parser crashed".into())),
    }
}

#[cfg(not(feature = "pdf"))]
fn pdf_text(_bytes: &[u8]) -> Result<String> {
    Err(Error::Config(
        "PDF support was not compiled in (build with --features pdf)".into(),
    ))
}
