//! Helper for the crash test (`tests/crash.rs`); not a user-facing tool.
//!
//! Runs transactions forever against the database at `argv[1]`. Each
//! transaction moves money between accounts, adds or removes "filler" rows
//! in a second tree (to force B+ tree splits and merges), and bumps a
//! counter. After each commit returns it prints `C <counter>` to stdout.
//! The test kills this process at a random moment and checks the database.

use std::io::Write;

use mvdb_storage::{Db, Options};

const ACCOUNTS: u32 = 16;
const START: u64 = 1000;

fn main() {
    let mut args = std::env::args().skip(1);
    let path = args.next().expect("usage: mvdb-crash-worker <db> <seed>");
    let mut seed: u64 = args.next().and_then(|s| s.parse().ok()).unwrap_or(1) | 1;
    let mut rnd = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };

    let db = Db::open(
        &path,
        Options {
            cache_pages: 32,
            checkpoint_pages: 50,
        },
    )
    .expect("open");
    let bank = db.tree(0).unwrap();
    let filler = db.tree(1).unwrap();

    let mut tx = db.begin();
    if tx.get(bank, b"n").unwrap().is_none() {
        for a in 0..ACCOUNTS {
            tx.put(bank, &a.to_be_bytes(), &START.to_le_bytes())
                .unwrap();
        }
        tx.put(bank, b"n", &0u64.to_le_bytes()).unwrap();
        tx.put(bank, b"filler", &0u64.to_le_bytes()).unwrap();
    }
    tx.commit().unwrap();

    let u64v = |v: Vec<u8>| u64::from_le_bytes(v.try_into().unwrap());
    let stdout = std::io::stdout();
    loop {
        let mut tx = db.begin();
        let from = (rnd() % ACCOUNTS as u64) as u32;
        let to = (rnd() % ACCOUNTS as u64) as u32;
        let fb = u64v(tx.get(bank, &from.to_be_bytes()).unwrap().unwrap());
        let amount = rnd() % (fb + 1);
        tx.put(bank, &from.to_be_bytes(), &(fb - amount).to_le_bytes())
            .unwrap();
        let tb = u64v(tx.get(bank, &to.to_be_bytes()).unwrap().unwrap());
        tx.put(bank, &to.to_be_bytes(), &(tb + amount).to_le_bytes())
            .unwrap();

        // Filler rows: the count of live rows is stored in the bank tree, so
        // atomicity across two trees is checked too.
        let mut count = u64v(tx.get(bank, b"filler").unwrap().unwrap());
        for _ in 0..(rnd() % 40) {
            let k = ((rnd() % 4000) as u32).to_be_bytes();
            let present = tx.get(filler, &k).unwrap().is_some();
            if rnd() % 3 == 0 {
                if present {
                    tx.delete(filler, &k).unwrap();
                    count -= 1;
                }
            } else {
                if !present {
                    count += 1;
                }
                tx.put(filler, &k, &[(rnd() % 251) as u8; 300]).unwrap();
            }
        }
        tx.put(bank, b"filler", &count.to_le_bytes()).unwrap();

        let n = u64v(tx.get(bank, b"n").unwrap().unwrap()) + 1;
        tx.put(bank, b"n", &n.to_le_bytes()).unwrap();
        tx.commit().unwrap();

        let mut out = stdout.lock();
        writeln!(out, "C {n}").unwrap();
        out.flush().unwrap();
    }
}
