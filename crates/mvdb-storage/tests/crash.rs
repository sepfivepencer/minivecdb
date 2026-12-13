//! Crash test: SIGKILL a writer at random moments and check that the
//! database always comes back consistent and durable.
//!
//! After every kill we reopen (which runs recovery) and check:
//! - **Durability:** the commit counter is at least the last value the
//!   worker printed (printed only after `commit` returned), and at most one
//!   more (a commit can finish just before the kill but not get printed).
//! - **Atomicity/consistency:** the account balances still sum to the
//!   starting total, and the stored filler-row count matches the rows in the
//!   other tree.
//! - **Structure:** both B+ trees pass `BTree::check`.
//!
//! `MVDB_CRASH_ROUNDS=N` runs more rounds (default 25).

use std::io::{BufRead, BufReader};
use std::ops::Bound;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use mvdb_storage::{Db, Options};

const ACCOUNTS: u32 = 16;
const START: u64 = 1000;

fn u64v(v: Vec<u8>) -> u64 {
    u64::from_le_bytes(v.try_into().unwrap())
}

#[test]
fn survives_random_kills() {
    let rounds: u64 = std::env::var("MVDB_CRASH_ROUNDS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(25);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("crash.mvdb");
    let mut seed = 0x5EED_u64;
    let mut total_commits = 0;

    for round in 0..rounds {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let mut child = Command::new(env!("CARGO_BIN_EXE_mvdb-crash-worker"))
            .arg(&path)
            .arg(seed.to_string())
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn worker");
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        let reader = std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Some(n) = line.strip_prefix("C ") {
                    let _ = tx.send(n.parse::<u64>().unwrap());
                }
            }
        });

        // Wait for at least one commit in this round, then kill at a random
        // moment within the next ~200 ms.
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut last = rx
            .recv_timeout(deadline - Instant::now())
            .expect("worker made no progress");
        std::thread::sleep(Duration::from_millis(10 + (seed >> 33) % 200));
        child.kill().unwrap();
        child.wait().unwrap();
        reader.join().unwrap();
        while let Ok(n) = rx.try_recv() {
            last = n;
        }

        let db = Db::open(&path, Options::default()).expect("recovery failed");
        let bank = db.tree(0).unwrap();
        let filler = db.tree(1).unwrap();
        db.check_tree(bank).unwrap();
        db.check_tree(filler).unwrap();

        let mut t = db.begin();
        let n = u64v(t.get(bank, b"n").unwrap().unwrap());
        assert!(
            n == last || n == last + 1,
            "round {round}: durable counter {n}, last acknowledged {last}"
        );
        let sum: u64 = (0..ACCOUNTS)
            .map(|a| u64v(t.get(bank, &a.to_be_bytes()).unwrap().unwrap()))
            .sum();
        assert_eq!(
            sum,
            START * ACCOUNTS as u64,
            "round {round}: money created or lost"
        );
        let rows = t
            .range(filler, Bound::Unbounded, Bound::Unbounded)
            .unwrap()
            .len() as u64;
        assert_eq!(
            rows,
            u64v(t.get(bank, b"filler").unwrap().unwrap()),
            "round {round}: filler count out of sync"
        );
        total_commits = n;
    }
    println!("{rounds} kills survived, {total_commits} transactions committed");
}
