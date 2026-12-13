//! `mvdb`: a private knowledge base in one file.
//!
//! ```text
//! mvdb import ~/notes              # Markdown, text and PDF files
//! mvdb search "wal checksum"       # hybrid keyword + vector search
//! mvdb ask "how does recovery work?" --llm ollama:llama3.2
//! mvdb sql "SELECT title FROM documents"
//! mvdb serve --addr 127.0.0.1:7878 # binary protocol over TCP
//! mvdb remote 127.0.0.1:7878 search "wal checksum"
//! ```

use std::io::{BufRead, IsTerminal, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;

use clap::{Parser, Subcommand};
use mvdb_cli::client::Client;
use mvdb_cli::protocol::{Request, Response, WireHit};
use mvdb_cli::server::Server;
use mvdb_cli::{embed, llm, Kb, Result, SearchHit};
use mvdb_sql::{Database, QueryResult};

#[derive(Parser, Debug)]
#[command(
    name = "mvdb",
    version,
    about = "A private knowledge base in one file: SQL + full-text + vector search, with RAG answers"
)]
struct Cli {
    /// Database file.
    #[arg(long, global = true, env = "MVDB_DB", default_value = "kb.mvdb")]
    db: PathBuf,

    /// Embedder: hash, hash:<dim>, ollama:<model>, openai:<model>, cmd:<command> or none.
    #[arg(long, global = true, env = "MVDB_EMBEDDER", default_value = "hash")]
    embedder: String,

    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// Import Markdown, text and PDF files (directories are walked recursively).
    Import {
        /// Files or directories.
        #[arg(required = true)]
        paths: Vec<PathBuf>,
    },
    /// Hybrid search over passages.
    Search {
        /// Query.
        query: String,
        /// Number of results.
        #[arg(short, default_value_t = 5)]
        k: usize,
        /// Print whole passages instead of one-line snippets.
        #[arg(long)]
        full: bool,
    },
    /// Answer a question from your documents, with citations.
    Ask {
        /// Question.
        question: String,
        /// Passages to retrieve.
        #[arg(short, default_value_t = 6)]
        k: usize,
        /// LLM: none, ollama:<model>, openai:<model> or anthropic[:<model>].
        #[arg(long, env = "MVDB_LLM", default_value = "none")]
        llm: String,
    },
    /// Run SQL. With no statement, read statements from stdin (one per line).
    Sql {
        /// Statement.
        statement: Option<String>,
    },
    /// List imported documents.
    Docs,
    /// Remove a document by path.
    Remove {
        /// Path as imported.
        path: String,
    },
    /// Show counters.
    Stats,
    /// Serve the knowledge base over TCP.
    Serve {
        /// Address to listen on.
        #[arg(long, default_value = "127.0.0.1:7878")]
        addr: String,
        /// LLM for `ask` requests.
        #[arg(long, env = "MVDB_LLM", default_value = "none")]
        llm: String,
    },
    /// Talk to a running server.
    Remote {
        /// Server address.
        addr: String,
        #[command(subcommand)]
        req: RemoteCmd,
    },
}

#[derive(Subcommand, Debug)]
enum RemoteCmd {
    /// Check the server is alive.
    Ping,
    /// Run one SQL statement.
    Sql {
        /// Statement.
        statement: String,
    },
    /// Hybrid search.
    Search {
        /// Query.
        query: String,
        /// Number of results.
        #[arg(short, default_value_t = 5)]
        k: u32,
    },
    /// Ask the server's LLM.
    Ask {
        /// Question.
        question: String,
        /// Passages to retrieve.
        #[arg(short, default_value_t = 6)]
        k: u32,
    },
    /// Show counters.
    Stats,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<()> {
    if let Cmd::Remote { addr, req } = cli.cmd {
        return remote(&addr, req);
    }
    let db = Database::open(&cli.db)?;
    let kb = Kb::open(&db, embed::from_spec(&cli.embedder)?)?;
    match cli.cmd {
        Cmd::Import { paths } => {
            let mut total = mvdb_cli::ImportReport::default();
            for p in &paths {
                let r = kb.import_path(p, &mut |file, what| {
                    println!("{}  {what}", display_path(&file.to_string_lossy()));
                })?;
                total.added += r.added;
                total.updated += r.updated;
                total.unchanged += r.unchanged;
                total.passages += r.passages;
                total.failed.extend(r.failed);
            }
            println!(
                "\n{} added, {} updated, {} unchanged, {} failed; {} passages written",
                total.added,
                total.updated,
                total.unchanged,
                total.failed.len(),
                total.passages
            );
            db.storage().checkpoint()?;
        }
        Cmd::Search { query, k, full } => {
            let hits = kb.search(&query, k)?;
            if hits.is_empty() {
                println!("no results");
            }
            for (i, h) in hits.iter().enumerate() {
                print_hit(i + 1, h, full);
            }
        }
        Cmd::Ask { question, k, llm } => {
            let model = llm::from_spec(&llm)?;
            match model {
                Some(model) => {
                    let a = kb.ask(model.as_ref(), &question, k)?;
                    println!("{}\n", a.text.trim());
                    println!("Sources:");
                    for (i, s) in a.sources.iter().enumerate() {
                        println!(
                            "  [{}] {}{}",
                            i + 1,
                            display_path(&s.path),
                            heading_suffix(&s.heading)
                        );
                    }
                }
                None => {
                    let hits = kb.search(&question, k)?;
                    eprintln!(
                        "(no LLM configured: showing the retrieved passages. \
                         Set --llm ollama:<model>, openai:<model> or anthropic.)\n"
                    );
                    for (i, h) in hits.iter().enumerate() {
                        print_hit(i + 1, h, true);
                    }
                }
            }
        }
        Cmd::Sql { statement } => match statement {
            Some(s) => print!("{}", db.execute(&s)?),
            None => sql_repl(&db)?,
        },
        Cmd::Docs => {
            let docs = kb.documents()?;
            for d in &docs {
                println!(
                    "{:>4}  {:<8} {:>4} passages  {}  ({})",
                    d.id,
                    d.kind,
                    d.passages,
                    d.title,
                    display_path(&d.path)
                );
            }
            println!("({} documents)", docs.len());
        }
        Cmd::Remove { path } => {
            if kb.remove(&path)? {
                println!("removed {path}");
            } else {
                println!("not found: {path}");
            }
        }
        Cmd::Stats => {
            let s = kb.stats()?;
            let w = db.storage().wal_stats();
            println!("documents  {}", s.documents);
            println!("passages   {}", s.passages);
            println!("vectors    {}", s.vectors);
            println!("embedder   {}", s.embedder);
            println!("wal        {w:?}");
        }
        Cmd::Serve { addr, llm } => {
            let model = llm::from_spec(&llm)?;
            let server = Server::bind(&addr)?;
            eprintln!(
                "mvdb serving {} on {} (embedder {}, llm {})",
                cli.db.display(),
                server.local_addr()?,
                kb.embedder_name(),
                model.as_ref().map_or("none".into(), |m| m.name())
            );
            let stop = AtomicBool::new(false);
            server.serve(&kb, model.as_deref(), &stop)?;
        }
        Cmd::Remote { .. } => unreachable!(),
    }
    Ok(())
}

/// Show stored (absolute) paths relative to the current directory when
/// they are inside it.
fn display_path(p: &str) -> String {
    let Ok(cwd) = std::env::current_dir() else {
        return p.to_string();
    };
    match std::path::Path::new(p).strip_prefix(&cwd) {
        Ok(rel) => rel.display().to_string(),
        Err(_) => p.to_string(),
    }
}

fn heading_suffix(h: &str) -> String {
    if h.is_empty() {
        String::new()
    } else {
        format!(" — {h}")
    }
}

fn snippet(body: &str, max: usize) -> String {
    let one_line = body
        .lines()
        .filter(|l| !l.trim_start().starts_with("```"))
        .flat_map(str::split_whitespace)
        .collect::<Vec<_>>()
        .join(" ");
    let cut = mvdb_cli::chunk::truncate(&one_line, max);
    if cut.len() < one_line.len() {
        format!("{cut}…")
    } else {
        one_line
    }
}

fn print_hit(n: usize, h: &SearchHit, full: bool) {
    let ranks = match (h.text_rank, h.vector_rank) {
        (Some(t), Some(v)) => format!("keyword #{t}, vector #{v}"),
        (Some(t), None) => format!("keyword #{t}"),
        (None, Some(v)) => format!("vector #{v}"),
        (None, None) => String::new(),
    };
    println!(
        "{n}. {}{}  [{ranks}]",
        display_path(&h.path),
        heading_suffix(&h.heading)
    );
    if full {
        for line in h.body.lines() {
            println!("   {line}");
        }
        println!();
    } else {
        println!("   {}", snippet(&h.body, 160));
    }
}

fn sql_repl(db: &Database) -> Result<()> {
    let stdin = std::io::stdin();
    let interactive = stdin.is_terminal();
    let mut out = std::io::stdout();
    loop {
        if interactive {
            print!("mvdb> ");
            out.flush()?;
        }
        let mut line = String::new();
        if stdin.lock().read_line(&mut line)? == 0 {
            break;
        }
        let line = line.trim().trim_end_matches(';');
        if line.is_empty() || line.starts_with("--") {
            continue;
        }
        if line == ".quit" || line == ".exit" {
            break;
        }
        match db.execute(line) {
            Ok(r) => print!("{r}"),
            Err(e) => println!("{e}"),
        }
    }
    Ok(())
}

fn print_wire_hits(hits: &[WireHit]) {
    for (i, h) in hits.iter().enumerate() {
        println!(
            "{}. {}{}  [score {:.4}]",
            i + 1,
            display_path(&h.path),
            heading_suffix(&h.heading),
            h.score
        );
        println!("   {}", snippet(&h.body, 160));
    }
}

fn remote(addr: &str, cmd: RemoteCmd) -> Result<()> {
    let mut c = Client::connect(addr)?;
    let req = match cmd {
        RemoteCmd::Ping => Request::Ping,
        RemoteCmd::Sql { statement } => Request::Sql(statement),
        RemoteCmd::Search { query, k } => Request::Search { query, k },
        RemoteCmd::Ask { question, k } => Request::Ask { question, k },
        RemoteCmd::Stats => Request::Stats,
    };
    match c.call(&req)? {
        Response::Pong => println!("pong from {}", c.server),
        Response::Rows { columns, rows } => print!(
            "{}",
            QueryResult {
                columns,
                rows,
                affected: 0
            }
        ),
        Response::Affected(n) => println!("OK ({n} rows affected)"),
        Response::Hits(h) => print_wire_hits(&h),
        Response::Answer { text, sources } => {
            println!("{}\n\nSources:", text.trim());
            for (i, s) in sources.iter().enumerate() {
                println!("  [{}] {}{}", i + 1, s.path, heading_suffix(&s.heading));
            }
        }
        Response::Stats {
            documents,
            passages,
            vectors,
            embedder,
        } => println!(
            "documents {documents}\npassages  {passages}\nvectors   {vectors}\nembedder  {embedder}"
        ),
        other => println!("{other:?}"),
    }
    Ok(())
}
