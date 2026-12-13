//! Runs the real `mvdb` binary.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

fn mvdb(db: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_mvdb"))
        .arg("--db")
        .arg(db)
        .args(args)
        .env_remove("MVDB_EMBEDDER")
        .env_remove("MVDB_LLM")
        .output()
        .unwrap()
}

fn ok(o: &Output) -> String {
    assert!(
        o.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
    String::from_utf8(o.stdout.clone()).unwrap()
}

fn notes() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/notes")
}

#[test]
fn import_search_ask_sql() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("kb.mvdb");
    let out = ok(&mvdb(&db, &["import", notes().to_str().unwrap()]));
    assert!(
        out.contains("4 added, 0 updated, 0 unchanged, 0 failed"),
        "{out}"
    );

    let out = ok(&mvdb(&db, &["import", notes().to_str().unwrap()]));
    assert!(out.contains("0 added, 0 updated, 4 unchanged"), "{out}");

    let out = ok(&mvdb(&db, &["search", "torn write checksum", "-k", "2"]));
    assert!(out.starts_with("1. "), "{out}");
    assert!(out.lines().next().unwrap().contains("wal.md"), "{out}");
    assert!(out.contains("wal.md — Frames  [keyword #1"), "{out}");

    let o = mvdb(&db, &["ask", "how does recovery work?", "-k", "2"]);
    let out = ok(&o);
    assert!(String::from_utf8_lossy(&o.stderr).contains("no LLM configured"));
    assert!(out.contains("redo-only"), "{out}");

    let out = ok(&mvdb(
        &db,
        &[
            "sql",
            "SELECT kind, title FROM documents WHERE kind = 'text'",
        ],
    ));
    assert!(out.contains("| text | bm25  |"), "{out}");

    let out = ok(&mvdb(&db, &["docs"]));
    assert!(out.contains("(4 documents)"), "{out}");
    let out = ok(&mvdb(&db, &["stats"]));
    assert!(out.contains("embedder   hash-256"), "{out}");

    // Wrong embedder is refused with a clear message.
    let o = mvdb(&db, &["--embedder", "none", "stats"]);
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("built with embedder `hash-256`"));
}

#[test]
fn sql_reads_statements_from_stdin() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("kb.mvdb");
    let mut child = Command::new(env!("CARGO_BIN_EXE_mvdb"))
        .arg("--db")
        .arg(&db)
        .arg("sql")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    use std::io::Write;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"CREATE TABLE t (a INT, b TEXT);\n-- comment\nINSERT INTO t VALUES (1, 'x');\nSELECT b FROM t;\nSELEC oops\n")
        .unwrap();
    let out = ok(&child.wait_with_output().unwrap());
    assert!(out.contains("| x |"), "{out}");
    assert!(out.contains("error"), "{out}");
}

#[test]
fn serve_and_remote() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("kb.mvdb");
    ok(&mvdb(&db, &["import", notes().to_str().unwrap()]));

    let mut server = Command::new(env!("CARGO_BIN_EXE_mvdb"))
        .arg("--db")
        .arg(&db)
        .args(["serve", "--addr", "127.0.0.1:0"])
        .env_remove("MVDB_LLM")
        .env_remove("MVDB_EMBEDDER")
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(server.stderr.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let addr = line
        .split_whitespace()
        .skip_while(|w| *w != "on")
        .nth(1)
        .unwrap_or_else(|| panic!("no address in {line:?}"))
        .to_string();

    let remote = |args: &[&str]| {
        let mut a = vec!["remote", addr.as_str()];
        a.extend_from_slice(args);
        mvdb(Path::new("unused.mvdb"), &a)
    };
    assert!(ok(&remote(&["ping"])).starts_with("pong from mvdb"));
    let out = ok(&remote(&["search", "efConstruction", "-k", "1"]));
    assert!(out.contains("hnsw.md"), "{out}");
    let out = ok(&remote(&[
        "sql",
        "SELECT title FROM documents WHERE kind = 'text'",
    ]));
    assert!(out.contains("bm25"), "{out}");
    let o = remote(&["ask", "anything"]);
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("no LLM configured"));

    server.kill().unwrap();
    server.wait().unwrap();
}
