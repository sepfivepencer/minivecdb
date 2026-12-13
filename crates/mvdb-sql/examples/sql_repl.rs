//! A tiny interactive SQL shell.
//!
//! `cargo run -p mvdb-sql --example sql_repl -- my.mvdb`

use std::io::{BufRead, Write};

fn main() {
    let path = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "repl.mvdb".into());
    let db = mvdb_sql::Database::open(&path).expect("open database");
    println!("MiniVecDB SQL shell on {path}. End statements with ';', Ctrl-D to quit.");
    let stdin = std::io::stdin();
    let mut buf = String::new();
    print!("sql> ");
    std::io::stdout().flush().unwrap();
    for line in stdin.lock().lines().map_while(Result::ok) {
        buf.push_str(&line);
        buf.push('\n');
        if line.trim_end().ends_with(';') {
            match db.execute(buf.trim()) {
                Ok(r) => print!("{r}"),
                Err(e) => println!("{e}"),
            }
            buf.clear();
            print!("sql> ");
        } else {
            print!("...> ");
        }
        std::io::stdout().flush().unwrap();
    }
}
