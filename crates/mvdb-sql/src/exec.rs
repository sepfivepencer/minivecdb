//! Volcano-model executor.
//!
//! Every operator implements [`Operator::next`], which returns one row at a
//! time ("pull" model). A parent calls `next` on its children until they
//! return `None`. Scans stream table data in batches from the storage layer,
//! so a big table never has to fit in memory unless an operator needs it
//! (sort, hash-join build side, nested-loop inner side).

use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::Bound;

use mvdb_storage::{TreeId, Txn};

use crate::catalog::{rowid_key, TableMeta};
use crate::error::Result;
use crate::expr::CExpr;
use crate::plan::{Op, Plan};
use crate::value::{decode_row, HashKey, Row, Value};

/// Rows fetched from storage per batch.
const BATCH: usize = 256;

/// Shared state for one statement.
pub struct Ctx<'db> {
    /// The statement's transaction.
    pub txn: RefCell<Txn<'db>>,
    /// FROM tables.
    pub tables: Vec<TableMeta>,
}

/// A pull-based operator.
pub trait Operator {
    /// Next output row, or `None` when done.
    fn next(&mut self) -> Result<Option<Row>>;
}

/// Build the operator tree for a plan.
pub fn build<'a>(plan: &Plan, ctx: &'a Ctx<'_>) -> Box<dyn Operator + 'a> {
    let compile = |e: &Option<crate::expr::BExpr>, layout: &[(usize, usize)]| {
        e.as_ref().map(|e| e.compile(layout))
    };
    match &plan.op {
        Op::SeqScan { t, filter } => Box::new(Scan::new(
            ctx,
            ctx.tables[*t].tree,
            Bound::Unbounded,
            Bound::Unbounded,
            compile(filter, &plan.layout),
        )),
        Op::PkRange { t, lo, hi, filter } => {
            let k = |b: &Bound<i64>| match b {
                Bound::Unbounded => Bound::Unbounded,
                Bound::Included(v) => Bound::Included(rowid_key(*v).to_vec()),
                Bound::Excluded(v) => Bound::Excluded(rowid_key(*v).to_vec()),
            };
            Box::new(Scan::new(
                ctx,
                ctx.tables[*t].tree,
                k(lo),
                k(hi),
                compile(filter, &plan.layout),
            ))
        }
        Op::PkLookup { t, key, filter } => Box::new(Lookup {
            ctx,
            tree: ctx.tables[*t].tree,
            key: *key,
            filter: compile(filter, &plan.layout),
            done: false,
        }),
        Op::IndexNestedLoop {
            outer,
            t,
            outer_key,
            filter,
        } => Box::new(IndexNestedLoop {
            ctx,
            outer: build(outer, ctx),
            tree: ctx.tables[*t].tree,
            key: outer_key.compile(&outer.layout),
            filter: compile(filter, &plan.layout),
        }),
        Op::HashJoin {
            left,
            right,
            left_key,
            right_key,
            build_left,
            extra,
        } => Box::new(HashJoin {
            left: Some(build(left, ctx)),
            right: Some(build(right, ctx)),
            left_key: left_key.compile(&left.layout),
            right_key: right_key.compile(&right.layout),
            build_left: *build_left,
            extra: compile(extra, &plan.layout),
            table: None,
            probe_row: None,
            matches: Vec::new(),
            pos: 0,
        }),
        Op::NestedLoop { left, right, pred } => Box::new(NestedLoop {
            left: build(left, ctx),
            right: Some(build(right, ctx)),
            inner: Vec::new(),
            pred: compile(pred, &plan.layout),
            cur: None,
            pos: 0,
        }),
        Op::Filter { input, pred } => Box::new(Filter {
            input: build(input, ctx),
            pred: pred.compile(&input.layout),
        }),
        Op::Sort { input, keys } => Box::new(Sort {
            input: Some(build(input, ctx)),
            keys: keys
                .iter()
                .map(|(e, d)| (e.compile(&input.layout), *d))
                .collect(),
            rows: Vec::new(),
        }),
        Op::Project { input, exprs } => Box::new(Project {
            input: build(input, ctx),
            exprs: exprs.iter().map(|e| e.compile(&input.layout)).collect(),
        }),
        Op::Limit { input, n } => Box::new(Limit {
            input: build(input, ctx),
            left: *n,
        }),
    }
}

/// Sequential or primary-key range scan, streamed in batches.
struct Scan<'a, 'db> {
    ctx: &'a Ctx<'db>,
    tree: TreeId,
    next_lo: Option<Bound<Vec<u8>>>,
    hi: Bound<Vec<u8>>,
    filter: Option<CExpr>,
    buf: std::vec::IntoIter<(Vec<u8>, Vec<u8>)>,
}

impl<'a, 'db> Scan<'a, 'db> {
    fn new(
        ctx: &'a Ctx<'db>,
        tree: TreeId,
        lo: Bound<Vec<u8>>,
        hi: Bound<Vec<u8>>,
        filter: Option<CExpr>,
    ) -> Self {
        Self {
            ctx,
            tree,
            next_lo: Some(lo),
            hi,
            filter,
            buf: Vec::new().into_iter(),
        }
    }
}

impl Operator for Scan<'_, '_> {
    fn next(&mut self) -> Result<Option<Row>> {
        loop {
            if let Some((_, v)) = self.buf.next() {
                let row = decode_row(&v)?;
                if let Some(f) = &self.filter {
                    if !f.matches(&row)? {
                        continue;
                    }
                }
                return Ok(Some(row));
            }
            let Some(lo) = self.next_lo.take() else {
                return Ok(None);
            };
            let (rows, resume) = self.ctx.txn.borrow_mut().range_batch(
                self.tree,
                lo.as_ref().map(|k| k.as_slice()),
                self.hi.as_ref().map(|k| k.as_slice()),
                BATCH,
            )?;
            self.next_lo = resume.map(Bound::Excluded);
            self.buf = rows.into_iter();
        }
    }
}

struct Lookup<'a, 'db> {
    ctx: &'a Ctx<'db>,
    tree: TreeId,
    key: i64,
    filter: Option<CExpr>,
    done: bool,
}

impl Operator for Lookup<'_, '_> {
    fn next(&mut self) -> Result<Option<Row>> {
        if self.done {
            return Ok(None);
        }
        self.done = true;
        let v = self
            .ctx
            .txn
            .borrow_mut()
            .get(self.tree, &rowid_key(self.key))?;
        match v {
            None => Ok(None),
            Some(v) => {
                let row = decode_row(&v)?;
                match &self.filter {
                    Some(f) if !f.matches(&row)? => Ok(None),
                    _ => Ok(Some(row)),
                }
            }
        }
    }
}

struct IndexNestedLoop<'a, 'db> {
    ctx: &'a Ctx<'db>,
    outer: Box<dyn Operator + 'a>,
    tree: TreeId,
    key: CExpr,
    filter: Option<CExpr>,
}

impl Operator for IndexNestedLoop<'_, '_> {
    fn next(&mut self) -> Result<Option<Row>> {
        while let Some(mut row) = self.outer.next()? {
            let id = match self.key.eval(&row)? {
                Value::Int(i) => i,
                Value::Float(f) if f.fract() == 0.0 => f as i64,
                _ => continue, // NULL or non-integer never matches a row id
            };
            let Some(v) = self.ctx.txn.borrow_mut().get(self.tree, &rowid_key(id))? else {
                continue;
            };
            row.extend(decode_row(&v)?);
            if let Some(f) = &self.filter {
                if !f.matches(&row)? {
                    continue;
                }
            }
            return Ok(Some(row));
        }
        Ok(None)
    }
}

struct HashJoin<'a> {
    left: Option<Box<dyn Operator + 'a>>,
    right: Option<Box<dyn Operator + 'a>>,
    left_key: CExpr,
    right_key: CExpr,
    build_left: bool,
    extra: Option<CExpr>,
    table: Option<HashMap<HashKey, Vec<Row>>>,
    probe_row: Option<Row>,
    matches: Vec<Row>,
    pos: usize,
}

impl Operator for HashJoin<'_> {
    fn next(&mut self) -> Result<Option<Row>> {
        if self.table.is_none() {
            // Build phase: hash the whole build side.
            let (mut input, key) = if self.build_left {
                (self.left.take().unwrap(), &self.left_key)
            } else {
                (self.right.take().unwrap(), &self.right_key)
            };
            let mut table: HashMap<HashKey, Vec<Row>> = HashMap::new();
            while let Some(row) = input.next()? {
                if let Some(k) = key.eval(&row)?.hash_key() {
                    table.entry(k).or_default().push(row);
                }
            }
            self.table = Some(table);
        }
        loop {
            // Emit pending matches for the current probe row.
            while self.pos < self.matches.len() {
                let m = &self.matches[self.pos];
                self.pos += 1;
                let probe = self.probe_row.as_ref().unwrap();
                let mut out = if self.build_left {
                    let mut o = m.clone();
                    o.extend(probe.iter().cloned());
                    o
                } else {
                    let mut o = probe.clone();
                    o.extend(m.iter().cloned());
                    o
                };
                if let Some(f) = &self.extra {
                    if !f.matches(&out)? {
                        continue;
                    }
                }
                return Ok(Some(std::mem::take(&mut out)));
            }
            // Probe phase: next row from the other side.
            let (probe, key) = if self.build_left {
                (self.right.as_mut().unwrap(), &self.right_key)
            } else {
                (self.left.as_mut().unwrap(), &self.left_key)
            };
            let Some(row) = probe.next()? else {
                return Ok(None);
            };
            self.matches = match key.eval(&row)?.hash_key() {
                Some(k) => self
                    .table
                    .as_ref()
                    .unwrap()
                    .get(&k)
                    .cloned()
                    .unwrap_or_default(),
                None => Vec::new(),
            };
            self.pos = 0;
            self.probe_row = Some(row);
        }
    }
}

struct NestedLoop<'a> {
    left: Box<dyn Operator + 'a>,
    right: Option<Box<dyn Operator + 'a>>,
    inner: Vec<Row>,
    pred: Option<CExpr>,
    cur: Option<Row>,
    pos: usize,
}

impl Operator for NestedLoop<'_> {
    fn next(&mut self) -> Result<Option<Row>> {
        if let Some(mut r) = self.right.take() {
            while let Some(row) = r.next()? {
                self.inner.push(row);
            }
        }
        loop {
            if self.cur.is_none() || self.pos >= self.inner.len() {
                match self.left.next()? {
                    Some(l) => {
                        self.cur = Some(l);
                        self.pos = 0;
                    }
                    None => return Ok(None),
                }
                if self.inner.is_empty() {
                    continue;
                }
            }
            let mut out = self.cur.clone().unwrap();
            out.extend(self.inner[self.pos].iter().cloned());
            self.pos += 1;
            match &self.pred {
                Some(p) if !p.matches(&out)? => continue,
                _ => return Ok(Some(out)),
            }
        }
    }
}

struct Filter<'a> {
    input: Box<dyn Operator + 'a>,
    pred: CExpr,
}

impl Operator for Filter<'_> {
    fn next(&mut self) -> Result<Option<Row>> {
        while let Some(r) = self.input.next()? {
            if self.pred.matches(&r)? {
                return Ok(Some(r));
            }
        }
        Ok(None)
    }
}

struct Sort<'a> {
    input: Option<Box<dyn Operator + 'a>>,
    keys: Vec<(CExpr, bool)>,
    rows: Vec<Row>,
}

impl Operator for Sort<'_> {
    fn next(&mut self) -> Result<Option<Row>> {
        if let Some(mut input) = self.input.take() {
            let mut keyed = Vec::new();
            while let Some(r) = input.next()? {
                let k: Vec<Value> = self
                    .keys
                    .iter()
                    .map(|(e, _)| e.eval(&r))
                    .collect::<Result<_>>()?;
                keyed.push((k, r));
            }
            let dirs: Vec<bool> = self.keys.iter().map(|(_, d)| *d).collect();
            keyed.sort_by(|(a, _), (b, _)| {
                for (i, d) in dirs.iter().enumerate() {
                    let o = a[i].sort_cmp(&b[i]);
                    let o = if *d { o.reverse() } else { o };
                    if o.is_ne() {
                        return o;
                    }
                }
                std::cmp::Ordering::Equal
            });
            // Reverse so we can pop from the end in order.
            self.rows = keyed.into_iter().rev().map(|(_, r)| r).collect();
        }
        Ok(self.rows.pop())
    }
}

struct Project<'a> {
    input: Box<dyn Operator + 'a>,
    exprs: Vec<CExpr>,
}

impl Operator for Project<'_> {
    fn next(&mut self) -> Result<Option<Row>> {
        match self.input.next()? {
            None => Ok(None),
            Some(r) => Ok(Some(
                self.exprs
                    .iter()
                    .map(|e| e.eval(&r))
                    .collect::<Result<_>>()?,
            )),
        }
    }
}

struct Limit<'a> {
    input: Box<dyn Operator + 'a>,
    left: u64,
}

impl Operator for Limit<'_> {
    fn next(&mut self) -> Result<Option<Row>> {
        if self.left == 0 {
            return Ok(None);
        }
        self.left -= 1;
        self.input.next()
    }
}
