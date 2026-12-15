//! Knowledge-base latency: hybrid search in process, and the same search
//! over the TCP protocol on loopback.

use std::sync::atomic::{AtomicBool, Ordering};

use criterion::{criterion_group, criterion_main, Criterion};
use mvdb_cli::client::Client;
use mvdb_cli::embed::HashEmbedder;
use mvdb_cli::kb::Kind;
use mvdb_cli::protocol::Request;
use mvdb_cli::server::Server;
use mvdb_cli::Kb;
use mvdb_sql::Database;
use rand::rngs::SmallRng;
use rand::{Rng, SeedableRng};

const WORDS: &str = "page buffer pool eviction latch lock wal checkpoint recovery redo undo \
btree split merge leaf interior key value index scan join hash nested loop cost optimizer plan \
vector embedding cosine graph layer neighbor recall token term posting frequency query rank \
fusion document passage chunk heading prompt model answer cite source server client protocol";

fn corpus(kb: &Kb<'_>, docs: usize) {
    let words: Vec<&str> = WORDS.split_whitespace().collect();
    let mut rng = SmallRng::seed_from_u64(7);
    for d in 0..docs {
        let mut md = format!("# Note {d}\n\n");
        for s in 0..6 {
            md.push_str(&format!("## Section {s}\n\n"));
            for _ in 0..2 {
                let n = rng.gen_range(40..90);
                let p: Vec<&str> = (0..n)
                    .map(|_| words[rng.gen_range(0..words.len())])
                    .collect();
                md.push_str(&p.join(" "));
                md.push_str(".\n\n");
            }
        }
        kb.import_text(&format!("/bench/note{d}.md"), Kind::Markdown, &md)
            .unwrap();
    }
}

fn bench(c: &mut Criterion) {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(dir.path().join("kb.mvdb")).unwrap();
    let kb = Kb::open(&db, Some(Box::new(HashEmbedder::new(256)))).unwrap();
    corpus(&kb, 500);
    let passages = kb.stats().unwrap().passages;

    let mut g = c.benchmark_group(format!("kb_{passages}_passages"));
    g.bench_function("search_in_process", |b| {
        b.iter(|| kb.search("checkpoint recovery latch", 5).unwrap())
    });

    let server = Server::bind("127.0.0.1:0").unwrap();
    let addr = server.local_addr().unwrap();
    let stop = AtomicBool::new(false);
    std::thread::scope(|s| {
        s.spawn(|| server.serve(&kb, None, &stop).unwrap());
        let mut client = Client::connect(addr).unwrap();
        g.bench_function("ping_over_tcp", |b| {
            b.iter(|| client.call(&Request::Ping).unwrap())
        });
        g.bench_function("search_over_tcp", |b| {
            b.iter(|| {
                client
                    .call(&Request::Search {
                        query: "checkpoint recovery latch".into(),
                        k: 5,
                    })
                    .unwrap()
            })
        });
        drop(client);
        stop.store(true, Ordering::SeqCst);
        let _ = std::net::TcpStream::connect(addr);
    });
    g.finish();
}

criterion_group!(benches, bench);
criterion_main!(benches);
