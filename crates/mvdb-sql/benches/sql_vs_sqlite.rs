//! MiniVecDB SQL vs SQLite on the same schema and queries.
//!
//! Both sides: one file on disk, prepared/parsed per call as each system
//! normally does (SQLite uses cached prepared statements; MiniVecDB parses
//! and plans every statement, it has no statement cache yet). SQLite runs
//! with `synchronous=FULL` and WAL journal mode so each autocommit statement
//! is durable on both sides.

use std::hint::black_box;

use criterion::{criterion_group, criterion_main, Criterion};
use mvdb_sql::Database;
use rand::rngs::SmallRng;
use rand::{Rng, SeedableRng};
use rusqlite::Connection;

const USERS: i64 = 10_000;
const ORDERS: i64 = 20_000;

fn setup_mvdb(dir: &std::path::Path) -> Database {
    let db = Database::open(dir.join("b.mvdb")).unwrap();
    db.execute("CREATE TABLE users (id INT PRIMARY KEY, name TEXT, age INT)")
        .unwrap();
    db.execute("CREATE TABLE orders (id INT PRIMARY KEY, user_id INT, total FLOAT)")
        .unwrap();
    for chunk in 0..(USERS / 500) {
        let v: Vec<String> = (chunk * 500..(chunk + 1) * 500)
            .map(|i| format!("({i}, 'user{i}', {})", 18 + i % 60))
            .collect();
        db.execute(&format!("INSERT INTO users VALUES {}", v.join(",")))
            .unwrap();
    }
    for chunk in 0..(ORDERS / 500) {
        let v: Vec<String> = (chunk * 500..(chunk + 1) * 500)
            .map(|i| format!("({i}, {}, {}.5)", (i * 7919) % USERS, i % 100))
            .collect();
        db.execute(&format!("INSERT INTO orders VALUES {}", v.join(",")))
            .unwrap();
    }
    db
}

fn setup_sqlite(dir: &std::path::Path) -> Connection {
    let c = Connection::open(dir.join("b.db")).unwrap();
    c.execute_batch(
        "PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;
         CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT, age INT);
         CREATE TABLE orders (id INTEGER PRIMARY KEY, user_id INT, total REAL);",
    )
    .unwrap();
    let tx = c.unchecked_transaction().unwrap();
    for i in 0..USERS {
        tx.execute(
            "INSERT INTO users VALUES (?1, ?2, ?3)",
            rusqlite::params![i, format!("user{i}"), 18 + i % 60],
        )
        .unwrap();
    }
    for i in 0..ORDERS {
        tx.execute(
            "INSERT INTO orders VALUES (?1, ?2, ?3)",
            rusqlite::params![i, (i * 7919) % USERS, (i % 100) as f64 + 0.5],
        )
        .unwrap();
    }
    tx.commit().unwrap();
    c
}

fn bench(c: &mut Criterion) {
    let dir = tempfile::tempdir().unwrap();
    let m = setup_mvdb(dir.path());
    let s = setup_sqlite(dir.path());
    let mut rng = SmallRng::seed_from_u64(3);

    let mut g = c.benchmark_group("sql_point_select");
    g.bench_function("minivecdb", |b| {
        b.iter(|| {
            let id = rng.gen_range(0..USERS);
            black_box(
                m.execute(&format!("SELECT name FROM users WHERE id = {id}"))
                    .unwrap(),
            )
        })
    });
    g.bench_function("sqlite", |b| {
        b.iter(|| {
            let id = rng.gen_range(0..USERS);
            let mut st = s
                .prepare_cached("SELECT name FROM users WHERE id = ?1")
                .unwrap();
            let v: String = st.query_row([id], |r| r.get(0)).unwrap();
            black_box(v)
        })
    });
    g.finish();

    let mut g = c.benchmark_group("sql_join_filter");
    g.sample_size(20);
    let q =
        "SELECT u.name, o.total FROM orders o JOIN users u ON u.id = o.user_id WHERE o.total > 98";
    g.bench_function("minivecdb", |b| b.iter(|| black_box(m.execute(q).unwrap())));
    g.bench_function("sqlite", |b| {
        b.iter(|| {
            let mut st = s.prepare_cached(q).unwrap();
            let n = st.query_map([], |r| r.get::<_, String>(0)).unwrap().count();
            black_box(n)
        })
    });
    g.finish();

    let mut g = c.benchmark_group("sql_insert_durable");
    g.sample_size(30);
    let mut next = 1_000_000i64;
    g.bench_function("minivecdb", |b| {
        b.iter(|| {
            next += 1;
            m.execute(&format!("INSERT INTO users VALUES ({next}, 'n', 30)"))
                .unwrap()
        })
    });
    g.bench_function("sqlite", |b| {
        b.iter(|| {
            next += 1;
            let mut st = s
                .prepare_cached("INSERT INTO users VALUES (?1, 'n', 30)")
                .unwrap();
            st.execute([next]).unwrap()
        })
    });
    g.finish();
}

criterion_group!(benches, bench);
criterion_main!(benches);
