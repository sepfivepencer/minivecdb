//! MiniVecDB query layer.
//!
//! ```text
//! SQL text ─► lexer ─► parser ─► AST ─► binder + optimizer ─► physical plan ─► volcano executor
//!                                                                              │
//!                                                                 mvdb-storage transactions
//! ```
//!
//! Supported SQL: `CREATE TABLE` (INT, FLOAT, TEXT, BOOL; `INTEGER PRIMARY
//! KEY`; `NOT NULL`), `INSERT`, `SELECT` with inner joins (`JOIN ... ON`
//! or comma joins), `WHERE`, `ORDER BY`, `LIMIT`, `UPDATE`, `DELETE`, and
//! `EXPLAIN SELECT`. Every statement runs in its own serializable
//! transaction (autocommit) and is retried automatically on lock conflicts.

pub mod ast;
pub mod catalog;
pub mod error;
pub mod exec;
pub mod expr;
pub mod lexer;
pub mod parser;
pub mod plan;
pub mod value;

use std::cell::RefCell;
use std::fmt;
use std::ops::Bound;
use std::path::Path;

use mvdb_storage::{Db, Options, TreeId, Txn};

pub use error::{Error, Result};
pub use value::{DataType, Value};

use ast::{Select, Statement};
use catalog::{rowid_from_key, rowid_key, Column, TableMeta, CATALOG_SLOT};
use expr::BExpr;
use plan::Scope;
use value::{decode_row, encode_row};

/// Result of one statement.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct QueryResult {
    /// Column names (empty for statements that return no rows).
    pub columns: Vec<String>,
    /// Rows.
    pub rows: Vec<Vec<Value>>,
    /// Rows inserted, updated or deleted.
    pub affected: u64,
}

impl fmt::Display for QueryResult {
    /// Render as an ASCII table.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.columns.is_empty() {
            return writeln!(f, "OK ({} rows affected)", self.affected);
        }
        let cells: Vec<Vec<String>> = self
            .rows
            .iter()
            .map(|r| r.iter().map(|v| v.to_string()).collect())
            .collect();
        let mut w: Vec<usize> = self.columns.iter().map(|c| c.len()).collect();
        for r in &cells {
            for (i, c) in r.iter().enumerate() {
                w[i] = w[i].max(c.chars().count());
            }
        }
        let line = |f: &mut fmt::Formatter<'_>, cols: &[String]| -> fmt::Result {
            let parts: Vec<String> = cols
                .iter()
                .enumerate()
                .map(|(i, c)| format!(" {c:<width$} ", width = w[i]))
                .collect();
            writeln!(f, "|{}|", parts.join("|"))
        };
        line(f, &self.columns)?;
        writeln!(
            f,
            "|{}|",
            w.iter()
                .map(|n| "-".repeat(n + 2))
                .collect::<Vec<_>>()
                .join("|")
        )?;
        for r in &cells {
            line(f, r)?;
        }
        writeln!(f, "({} rows)", cells.len())
    }
}

/// A SQL database in one file.
pub struct Database {
    db: Db,
    catalog: TreeId,
}

impl fmt::Debug for Database {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Database").finish_non_exhaustive()
    }
}

impl Database {
    /// Open or create a database file.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with(path, Options::default())
    }

    /// Open with storage options.
    pub fn open_with(path: impl AsRef<Path>, opts: Options) -> Result<Self> {
        let db = Db::open(path, opts)?;
        let catalog = db.tree(CATALOG_SLOT)?;
        Ok(Self { db, catalog })
    }

    /// The underlying storage engine (for layers built on top, like the
    /// full-text and vector indexes).
    pub fn storage(&self) -> &Db {
        &self.db
    }

    /// Run one SQL statement in its own transaction.
    pub fn execute(&self, sql: &str) -> Result<QueryResult> {
        let stmt = parser::parse(sql)?;
        if let Statement::CreateTable { .. } = &stmt {
            // Tree creation commits on its own, so do it before the
            // statement transaction.
            return self.with_retry(|txn, me| me.create_table(txn, &stmt));
        }
        self.with_retry(|txn, me| me.run(txn, &stmt))
    }

    /// Run `f` in a transaction, committing on success and retrying (with
    /// the same timestamp, as wait-die requires) on lock conflicts.
    fn with_retry(
        &self,
        f: impl Fn(&mut Option<Txn<'_>>, &Self) -> Result<QueryResult>,
    ) -> Result<QueryResult> {
        let mut ts = None;
        for _ in 0..1000 {
            let txn = match ts {
                None => self.db.begin(),
                Some(ts) => self.db.begin_retry(ts),
            };
            ts = Some(txn.ts());
            let mut slot = Some(txn);
            match f(&mut slot, self) {
                Ok(r) => {
                    if let Some(txn) = slot {
                        txn.commit()?;
                    }
                    return Ok(r);
                }
                Err(Error::Storage(mvdb_storage::Error::Conflict)) => {
                    drop(slot);
                    std::thread::yield_now();
                }
                Err(e) => return Err(e),
            }
        }
        Err(Error::Storage(mvdb_storage::Error::Conflict))
    }

    fn create_table(&self, slot: &mut Option<Txn<'_>>, stmt: &Statement) -> Result<QueryResult> {
        let Statement::CreateTable { name, columns } = stmt else {
            unreachable!()
        };
        let txn = slot.as_mut().unwrap();
        if catalog::get(txn, self.catalog, name)?.is_some() {
            return error::sem(format!("table {name} already exists"));
        }
        let pks: Vec<usize> = columns
            .iter()
            .enumerate()
            .filter(|(_, c)| c.primary_key)
            .map(|(i, _)| i)
            .collect();
        if pks.len() > 1 {
            return error::sem("only one PRIMARY KEY column is supported");
        }
        if let Some(&p) = pks.first() {
            if columns[p].ty != DataType::Int {
                return error::sem("PRIMARY KEY must be an INT column (it is the row id)");
            }
        }
        for (i, c) in columns.iter().enumerate() {
            if columns[..i]
                .iter()
                .any(|d| d.name.eq_ignore_ascii_case(&c.name))
            {
                return error::sem(format!("duplicate column {}", c.name));
            }
        }
        let tree = self.db.create_tree()?;
        let meta = TableMeta {
            name: name.clone(),
            tree,
            columns: columns
                .iter()
                .map(|c| Column {
                    name: c.name.clone(),
                    ty: c.ty,
                    not_null: c.not_null,
                })
                .collect(),
            pk: pks.first().copied(),
            next_rowid: 1,
            row_count: 0,
        };
        catalog::put(txn, self.catalog, &meta)?;
        Ok(QueryResult::default())
    }

    fn run(&self, slot: &mut Option<Txn<'_>>, stmt: &Statement) -> Result<QueryResult> {
        match stmt {
            Statement::CreateTable { .. } => unreachable!(),
            Statement::Insert {
                table,
                columns,
                rows,
            } => self.insert(slot.as_mut().unwrap(), table, columns.as_deref(), rows),
            Statement::Select(sel) => self.select(slot, sel, false),
            Statement::Explain(sel) => self.select(slot, sel, true),
            Statement::Delete { table, filter } => {
                self.modify(slot.as_mut().unwrap(), table, filter.as_ref(), None)
            }
            Statement::Update { table, set, filter } => {
                self.modify(slot.as_mut().unwrap(), table, filter.as_ref(), Some(set))
            }
        }
    }

    fn insert(
        &self,
        txn: &mut Txn<'_>,
        table: &str,
        columns: Option<&[String]>,
        rows: &[Vec<ast::Expr>],
    ) -> Result<QueryResult> {
        let mut meta = catalog::require(txn, self.catalog, table)?;
        let targets: Vec<usize> = match columns {
            None => (0..meta.columns.len()).collect(),
            Some(cols) => cols
                .iter()
                .map(|c| {
                    meta.column(c)
                        .ok_or_else(|| Error::Semantic(format!("table {table} has no column {c}")))
                })
                .collect::<Result<_>>()?,
        };
        let empty = Scope {
            tables: &[],
            aliases: &[],
        };
        for exprs in rows {
            if exprs.len() != targets.len() {
                return error::sem(format!(
                    "{} values for {} columns",
                    exprs.len(),
                    targets.len()
                ));
            }
            let mut row = vec![Value::Null; meta.columns.len()];
            for (e, &c) in exprs.iter().zip(&targets) {
                let v = empty.bind(e)?.compile(&[]).eval(&[])?;
                row[c] = v.coerce(meta.columns[c].ty)?;
            }
            for (c, col) in meta.columns.iter().enumerate() {
                if col.not_null && row[c] == Value::Null {
                    return error::sem(format!("NOT NULL constraint failed: {}", col.name));
                }
            }
            let rowid = match meta.pk {
                Some(p) => match row[p] {
                    Value::Int(i) => i,
                    _ => unreachable!("pk is NOT NULL INT"),
                },
                None => meta.next_rowid,
            };
            let key = rowid_key(rowid);
            if txn.get(meta.tree, &key)?.is_some() {
                return error::sem(format!(
                    "UNIQUE constraint failed: {}.{}",
                    meta.name,
                    meta.pk
                        .map_or("rowid".into(), |p| meta.columns[p].name.clone())
                ));
            }
            let bytes = encode_row(&row);
            if bytes.len() > mvdb_storage::MAX_VALUE_LEN {
                return error::sem(format!(
                    "row is {} bytes; the maximum is {} (overflow pages are not implemented)",
                    bytes.len(),
                    mvdb_storage::MAX_VALUE_LEN
                ));
            }
            txn.put(meta.tree, &key, &bytes)?;
            meta.row_count += 1;
            meta.next_rowid = meta.next_rowid.max(rowid.saturating_add(1));
        }
        catalog::put(txn, self.catalog, &meta)?;
        Ok(QueryResult {
            affected: rows.len() as u64,
            ..Default::default()
        })
    }

    fn select(
        &self,
        slot: &mut Option<Txn<'_>>,
        sel: &Select,
        explain: bool,
    ) -> Result<QueryResult> {
        let txn = slot.as_mut().unwrap();
        let mut tables = Vec::new();
        let mut aliases: Vec<String> = Vec::new();
        for tr in &sel.from {
            if aliases.iter().any(|a| a.eq_ignore_ascii_case(&tr.alias)) {
                return error::sem(format!("duplicate table alias {}", tr.alias));
            }
            tables.push(catalog::require(txn, self.catalog, &tr.name)?);
            aliases.push(tr.alias.clone());
        }
        let planned = plan::plan_select(sel, tables, aliases)?;
        if explain {
            return Ok(QueryResult {
                columns: vec!["plan".into()],
                rows: plan::explain(&planned)
                    .into_iter()
                    .map(|l| vec![Value::Text(l)])
                    .collect(),
                affected: 0,
            });
        }
        // Hand the transaction to the executor context, then take it back.
        let ctx = exec::Ctx {
            txn: RefCell::new(slot.take().unwrap()),
            tables: planned.tables.clone(),
        };
        let res = (|| -> Result<Vec<Vec<Value>>> {
            let mut root = exec::build(&planned.plan, &ctx);
            let mut rows = Vec::new();
            while let Some(r) = root.next()? {
                rows.push(r);
            }
            Ok(rows)
        })();
        *slot = Some(ctx.txn.into_inner());
        Ok(QueryResult {
            columns: planned.columns,
            rows: res?,
            affected: 0,
        })
    }

    /// DELETE (set = None) or UPDATE.
    fn modify(
        &self,
        txn: &mut Txn<'_>,
        table: &str,
        filter: Option<&ast::Expr>,
        set: Option<&Vec<(String, ast::Expr)>>,
    ) -> Result<QueryResult> {
        let mut meta = catalog::require(txn, self.catalog, table)?;
        let tables = [meta.clone()];
        let aliases = [meta.name.clone()];
        let scope = Scope {
            tables: &tables,
            aliases: &aliases,
        };
        let layout = [(0usize, meta.columns.len())];
        let pred = filter
            .map(|e| scope.bind(e))
            .transpose()?
            .map(|b: BExpr| b.compile(&layout));
        let assignments = match set {
            None => None,
            Some(set) => Some(
                set.iter()
                    .map(|(c, e)| {
                        let ci = meta.column(c).ok_or_else(|| {
                            Error::Semantic(format!("table {table} has no column {c}"))
                        })?;
                        if meta.pk == Some(ci) {
                            return error::sem("updating the PRIMARY KEY is not supported");
                        }
                        Ok((ci, scope.bind(e)?.compile(&layout)))
                    })
                    .collect::<Result<Vec<_>>>()?,
            ),
        };
        // Collect matches first, then write (never modify while scanning).
        let mut matched = Vec::new();
        let mut lo: Option<Vec<u8>> = None;
        loop {
            let b = lo
                .as_ref()
                .map_or(Bound::Unbounded, |k| Bound::Excluded(k.as_slice()));
            let (batch, next) = txn.range_batch(meta.tree, b, Bound::Unbounded, 256)?;
            for (k, v) in batch {
                let row = decode_row(&v)?;
                let keep = match &pred {
                    Some(p) => p.matches(&row)?,
                    None => true,
                };
                if keep {
                    matched.push((k, row));
                }
            }
            match next {
                Some(k) => lo = Some(k),
                None => break,
            }
        }
        let n = matched.len() as u64;
        for (k, row) in matched {
            match &assignments {
                None => txn.delete(meta.tree, &k)?,
                Some(assign) => {
                    let mut new = row.clone();
                    for (ci, e) in assign {
                        new[*ci] = e.eval(&row)?.coerce(meta.columns[*ci].ty)?;
                        if meta.columns[*ci].not_null && new[*ci] == Value::Null {
                            return error::sem(format!(
                                "NOT NULL constraint failed: {}",
                                meta.columns[*ci].name
                            ));
                        }
                    }
                    debug_assert_eq!(rowid_from_key(&k), rowid_from_key(&k));
                    txn.put(meta.tree, &k, &encode_row(&new))?;
                }
            }
        }
        if set.is_none() && n > 0 {
            meta.row_count = meta.row_count.saturating_sub(n);
            catalog::put(txn, self.catalog, &meta)?;
        }
        Ok(QueryResult {
            affected: n,
            ..Default::default()
        })
    }
}
