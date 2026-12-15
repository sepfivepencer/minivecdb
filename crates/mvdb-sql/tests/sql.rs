//! End-to-end SQL tests. Written before the planner and executor.

use mvdb_sql::{Database, QueryResult, Value};
use proptest::prelude::*;

fn db() -> (tempfile::TempDir, Database) {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(dir.path().join("t.mvdb")).unwrap();
    (dir, db)
}

fn rows(r: &QueryResult) -> Vec<Vec<String>> {
    r.rows
        .iter()
        .map(|row| row.iter().map(|v| v.to_string()).collect())
        .collect()
}

fn q(db: &Database, sql: &str) -> Vec<Vec<String>> {
    rows(&db.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e}")))
}

fn setup(db: &Database) {
    db.execute("CREATE TABLE users (id INT PRIMARY KEY, name TEXT NOT NULL, age INT)")
        .unwrap();
    db.execute("CREATE TABLE orders (id INT PRIMARY KEY, user_id INT, total FLOAT)")
        .unwrap();
    db.execute("INSERT INTO users VALUES (1, 'ada', 36), (2, 'bob', 25), (3, 'cy', NULL)")
        .unwrap();
    db.execute(
        "INSERT INTO orders (id, user_id, total) VALUES (10, 1, 9.5), (11, 1, 20), (12, 2, 3.25), (13, 4, 1)",
    )
    .unwrap();
}

#[test]
fn create_insert_select() {
    let (_d, db) = db();
    setup(&db);
    assert_eq!(
        q(&db, "SELECT * FROM users"),
        vec![
            vec!["1", "ada", "36"],
            vec!["2", "bob", "25"],
            vec!["3", "cy", "NULL"]
        ]
    );
    let r = db
        .execute("SELECT name, age + 1 AS next FROM users WHERE age > 30")
        .unwrap();
    assert_eq!(r.columns, vec!["name", "next"]);
    assert_eq!(rows(&r), vec![vec!["ada", "37"]]);
}

#[test]
fn where_null_and_boolean_logic() {
    let (_d, db) = db();
    setup(&db);
    assert_eq!(
        q(&db, "SELECT id FROM users WHERE age IS NULL"),
        vec![vec!["3"]]
    );
    assert_eq!(
        q(&db, "SELECT id FROM users WHERE age < 30 OR name = 'cy'"),
        vec![vec!["2"], vec!["3"]]
    );
    // NULL comparisons are unknown, so NOT (age > 30) excludes cy.
    assert_eq!(
        q(&db, "SELECT id FROM users WHERE NOT age > 30"),
        vec![vec!["2"]]
    );
}

#[test]
fn primary_key_rules() {
    let (_d, db) = db();
    setup(&db);
    assert!(db
        .execute("INSERT INTO users VALUES (1, 'dup', 1)")
        .is_err());
    assert!(
        db.execute("INSERT INTO users VALUES (5, NULL, 1)").is_err(),
        "NOT NULL"
    );
    assert!(
        db.execute("INSERT INTO users VALUES ('x', 'a', 1)")
            .is_err(),
        "type check"
    );
    // A failed multi-row insert is atomic.
    assert!(db
        .execute("INSERT INTO users VALUES (7, 'ok', 1), (1, 'dup', 1)")
        .is_err());
    assert!(q(&db, "SELECT id FROM users WHERE id = 7").is_empty());
}

#[test]
fn table_without_primary_key_gets_row_ids() {
    let (_d, db) = db();
    db.execute("CREATE TABLE notes (body TEXT)").unwrap();
    db.execute("INSERT INTO notes VALUES ('a'), ('b')").unwrap();
    db.execute("INSERT INTO notes VALUES ('c')").unwrap();
    assert_eq!(
        q(&db, "SELECT body FROM notes"),
        vec![vec!["a"], vec!["b"], vec!["c"]]
    );
}

#[test]
fn inner_join_both_syntaxes() {
    let (_d, db) = db();
    setup(&db);
    let mut want = vec![vec!["ada", "9.5"], vec!["ada", "20"], vec!["bob", "3.25"]];
    want.sort();
    let mut a = q(
        &db,
        "SELECT u.name, o.total FROM users u JOIN orders o ON o.user_id = u.id",
    );
    a.sort();
    assert_eq!(a, want);
    let mut b = q(
        &db,
        "SELECT users.name, orders.total FROM orders, users WHERE users.id = orders.user_id",
    );
    b.sort();
    assert_eq!(b, want);
}

#[test]
fn three_way_join_with_filter_order_limit() {
    let (_d, db) = db();
    setup(&db);
    db.execute("CREATE TABLE items (order_id INT, sku TEXT)")
        .unwrap();
    db.execute("INSERT INTO items VALUES (10, 'pen'), (10, 'ink'), (11, 'pad'), (12, 'pen')")
        .unwrap();
    assert_eq!(
        q(
            &db,
            "SELECT u.name, i.sku FROM users u JOIN orders o ON o.user_id = u.id \
             JOIN items i ON i.order_id = o.id WHERE i.sku <> 'ink' ORDER BY u.name DESC, i.sku LIMIT 2"
        ),
        vec![vec!["bob", "pen"], vec!["ada", "pad"]]
    );
}

#[test]
fn update_and_delete() {
    let (_d, db) = db();
    setup(&db);
    let r = db
        .execute("UPDATE users SET age = age + 1 WHERE age IS NOT NULL")
        .unwrap();
    assert_eq!(r.affected, 2);
    assert_eq!(
        q(&db, "SELECT age FROM users WHERE id = 1"),
        vec![vec!["37"]]
    );
    let r = db.execute("DELETE FROM orders WHERE total < 10").unwrap();
    assert_eq!(r.affected, 3);
    assert_eq!(q(&db, "SELECT id FROM orders"), vec![vec!["11"]]);
}

#[test]
fn errors_are_reported() {
    let (_d, db) = db();
    setup(&db);
    assert!(db.execute("SELECT nope FROM users").is_err());
    assert!(
        db.execute("SELECT id FROM users u JOIN orders o ON o.user_id = u.id")
            .is_err(),
        "ambiguous id"
    );
    assert!(db.execute("SELECT * FROM missing").is_err());
    assert!(db.execute("CREATE TABLE users (x INT)").is_err());
    assert!(db.execute("SELEC 1").is_err());
}

#[test]
fn explain_picks_access_paths_and_joins() {
    let (_d, db) = db();
    setup(&db);
    let plan = |sql: &str| {
        db.execute(&format!("EXPLAIN {sql}"))
            .unwrap()
            .rows
            .iter()
            .map(|r| r[0].to_string())
            .collect::<Vec<_>>()
            .join("\n")
    };
    assert!(plan("SELECT * FROM users WHERE id = 2").contains("PkLookup"));
    assert!(plan("SELECT * FROM users WHERE id >= 2 AND id < 3").contains("PkRange"));
    assert!(plan("SELECT * FROM users WHERE age = 2").contains("SeqScan"));
    // With 3 users and 4 orders, scanning both and hashing is cheapest.
    assert!(plan("SELECT * FROM orders o JOIN users u ON u.id = o.user_id").contains("HashJoin"));
    // With many users, probing users by primary key for each order wins.
    let values: Vec<String> = (100..1100).map(|i| format!("({i}, 'u{i}', 20)")).collect();
    db.execute(&format!("INSERT INTO users VALUES {}", values.join(",")))
        .unwrap();
    assert!(
        plan("SELECT * FROM orders o JOIN users u ON u.id = o.user_id").contains("IndexNestedLoop")
    );
    // Equi-join on non-key columns: hash join.
    let p = plan("SELECT * FROM users u JOIN orders o ON o.total = u.age");
    assert!(p.contains("HashJoin"), "{p}");
    // Non-equi join: nested loop.
    assert!(plan("SELECT * FROM users u JOIN orders o ON o.total > u.age").contains("NestedLoop"));
}

#[test]
fn persists_across_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.mvdb");
    {
        let db = Database::open(&path).unwrap();
        setup(&db);
    }
    let db = Database::open(&path).unwrap();
    assert_eq!(
        q(&db, "SELECT name FROM users WHERE id = 2"),
        vec![vec!["bob"]]
    );
}

#[test]
fn many_rows_stream_through_scan() {
    let (_d, db) = db();
    db.execute("CREATE TABLE n (id INT PRIMARY KEY, v INT)")
        .unwrap();
    for chunk in 0..20 {
        let values: Vec<String> = (0..100)
            .map(|i| {
                let id = chunk * 100 + i;
                format!("({id}, {})", id % 7)
            })
            .collect();
        db.execute(&format!("INSERT INTO n VALUES {}", values.join(",")))
            .unwrap();
    }
    let r = db.execute("SELECT id FROM n WHERE v = 3").unwrap();
    assert_eq!(r.rows.len(), (0..2000).filter(|i| i % 7 == 3).count());
    assert_eq!(r.rows[0], vec![Value::Int(3)]);
}

type Rec = (i64, Option<i64>);
type JoinPred = fn(&Rec, usize, &Rec, usize) -> bool;

proptest! {
    #![proptest_config(ProptestConfig { cases: 24, ..ProptestConfig::default() })]

    /// Every join algorithm must return the same multiset as a brute-force
    /// nested loop computed in the test.
    #[test]
    fn joins_match_brute_force(
        a in prop::collection::vec((0i64..6, prop::option::of(0i64..6)), 0..25),
        b in prop::collection::vec((0i64..6, prop::option::of(0i64..6)), 0..25),
    ) {
        let (_d, db) = db();
        db.execute("CREATE TABLE a (id INT PRIMARY KEY, x INT, k INT)").unwrap();
        db.execute("CREATE TABLE b (id INT PRIMARY KEY, y INT, k INT)").unwrap();
        for (i, (x, k)) in a.iter().enumerate() {
            let k = k.map_or("NULL".to_string(), |v| v.to_string());
            db.execute(&format!("INSERT INTO a VALUES ({i}, {x}, {k})")).unwrap();
        }
        for (i, (y, k)) in b.iter().enumerate() {
            let k = k.map_or("NULL".to_string(), |v| v.to_string());
            db.execute(&format!("INSERT INTO b VALUES ({i}, {y}, {k})")).unwrap();
        }
        // hash join (k = k), index nested loop (b.id = a.x), nested loop (x < y)
        let cases: [(&str, JoinPred); 3] = [
            ("SELECT a.id, b.id FROM a JOIN b ON a.k = b.k", |ra, _, rb, _| ra.1.is_some() && ra.1 == rb.1),
            ("SELECT a.id, b.id FROM a JOIN b ON b.id = a.x", |ra, _, _, ib| ra.0 == ib as i64),
            ("SELECT a.id, b.id FROM a JOIN b ON a.x < b.y", |ra, _, rb, _| ra.0 < rb.0),
        ];
        for (sql, pred) in cases {
            let mut got = q(&db, sql);
            got.sort();
            let mut want = Vec::new();
            for (ia, ra) in a.iter().enumerate() {
                for (ib, rb) in b.iter().enumerate() {
                    if pred(ra, ia, rb, ib) {
                        want.push(vec![ia.to_string(), ib.to_string()]);
                    }
                }
            }
            want.sort();
            prop_assert_eq!(got, want, "{}", sql);
        }
    }
}
