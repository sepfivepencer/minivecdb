//! Binder and cost-based optimizer.
//!
//! Steps for a SELECT:
//!
//! 1. **Bind** names: every column reference becomes `(table, column)`.
//! 2. Gather the WHERE clause and all JOIN ... ON conditions into one list of
//!    **conjuncts** (they are equivalent for inner joins).
//! 3. **Predicate pushdown:** conjuncts that touch one table go to that
//!    table's access path.
//! 4. **Access path:** `pk = const` becomes a primary-key lookup, `pk </<=/>/>=
//!    const` a primary-key range scan, anything else a sequential scan with a
//!    filter.
//! 5. **Join order and algorithm (greedy):** start from the cheapest table,
//!    then repeatedly add the table whose join is cheapest, preferring
//!    tables connected by a predicate (no accidental cross products). For each
//!    candidate we cost an index nested loop (equi-join on the new table's
//!    primary key), a hash join (any equi-join), and a plain nested loop.
//! 6. ORDER BY → Sort, projection → Project, LIMIT → Limit.
//!
//! Cost unit: roughly "rows touched". Estimates come from the row counts kept
//! in the catalog plus fixed selectivities (the classic System R defaults).

use std::ops::Bound;

use crate::ast::{BinOp, Expr, Select, SelectItem};
use crate::catalog::TableMeta;
use crate::error::{sem, Result};
use crate::expr::BExpr;
use crate::value::Value;

/// Cost of one primary-key probe (a B+ tree descent).
const PROBE_COST: f64 = 3.0;

/// A physical plan node with its estimates.
#[derive(Debug, Clone)]
pub struct Plan {
    /// The operator.
    pub op: Op,
    /// Estimated output rows.
    pub rows: f64,
    /// Estimated total cost.
    pub cost: f64,
    /// Output row layout: (table, number of columns), or for Project the
    /// projected width under table `usize::MAX`.
    pub layout: Vec<(usize, usize)>,
}

/// Physical operators.
#[derive(Debug, Clone)]
pub enum Op {
    /// Full scan of table `t`, with an optional pushed-down filter.
    SeqScan { t: usize, filter: Option<BExpr> },
    /// Primary-key point lookup.
    PkLookup {
        t: usize,
        key: i64,
        filter: Option<BExpr>,
    },
    /// Primary-key range scan.
    PkRange {
        t: usize,
        lo: Bound<i64>,
        hi: Bound<i64>,
        filter: Option<BExpr>,
    },
    /// For each outer row, look up the inner table by primary key.
    IndexNestedLoop {
        outer: Box<Plan>,
        t: usize,
        outer_key: BExpr,
        filter: Option<BExpr>,
    },
    /// Hash join on `left_key = right_key`; builds the hash table on the
    /// smaller side.
    HashJoin {
        left: Box<Plan>,
        right: Box<Plan>,
        left_key: BExpr,
        right_key: BExpr,
        build_left: bool,
        extra: Option<BExpr>,
    },
    /// Nested loop join (right side materialized once).
    NestedLoop {
        left: Box<Plan>,
        right: Box<Plan>,
        pred: Option<BExpr>,
    },
    /// Filter rows.
    Filter { input: Box<Plan>, pred: BExpr },
    /// Sort by keys (`true` = descending).
    Sort {
        input: Box<Plan>,
        keys: Vec<(BExpr, bool)>,
    },
    /// Compute output columns.
    Project { input: Box<Plan>, exprs: Vec<BExpr> },
    /// Stop after `n` rows.
    Limit { input: Box<Plan>, n: u64 },
}

/// A bound, optimized SELECT.
#[derive(Debug)]
pub struct Planned {
    /// Root of the plan.
    pub plan: Plan,
    /// Output column names.
    pub columns: Vec<String>,
    /// The FROM tables, indexed by the `t` in plan nodes.
    pub tables: Vec<TableMeta>,
    /// Aliases of the FROM tables.
    pub aliases: Vec<String>,
}

/// Name resolution scope.
pub struct Scope<'a> {
    /// FROM tables.
    pub tables: &'a [TableMeta],
    /// Their aliases.
    pub aliases: &'a [String],
}

impl Scope<'_> {
    /// Bind an AST expression.
    pub fn bind(&self, e: &Expr) -> Result<BExpr> {
        Ok(match e {
            Expr::Lit(v) => BExpr::Lit(v.clone()),
            Expr::Column(qual, name) => {
                let mut found = None;
                for (t, meta) in self.tables.iter().enumerate() {
                    if let Some(q) = qual {
                        if !self.aliases[t].eq_ignore_ascii_case(q) {
                            continue;
                        }
                    }
                    if let Some(c) = meta.column(name) {
                        if found.is_some() {
                            return sem(format!("ambiguous column name: {name}"));
                        }
                        found = Some(BExpr::Col(t, c));
                    }
                }
                match found {
                    Some(b) => b,
                    None => {
                        let full = match qual {
                            Some(q) => format!("{q}.{name}"),
                            None => name.clone(),
                        };
                        return sem(format!("no such column: {full}"));
                    }
                }
            }
            Expr::Binary(a, op, b) => {
                BExpr::Binary(Box::new(self.bind(a)?), *op, Box::new(self.bind(b)?))
            }
            Expr::Not(e) => BExpr::Not(Box::new(self.bind(e)?)),
            Expr::Neg(e) => BExpr::Neg(Box::new(self.bind(e)?)),
            Expr::IsNull(e, n) => BExpr::IsNull(Box::new(self.bind(e)?), *n),
        })
    }

    fn col_name(&self, t: usize, c: usize) -> String {
        format!("{}.{}", self.aliases[t], self.tables[t].columns[c].name)
    }
}

/// Estimated fraction of rows a predicate keeps.
fn selectivity(e: &BExpr, tables: &[TableMeta]) -> f64 {
    match e {
        BExpr::Binary(a, BinOp::And, b) => selectivity(a, tables) * selectivity(b, tables),
        BExpr::Binary(a, BinOp::Or, b) => {
            let (x, y) = (selectivity(a, tables), selectivity(b, tables));
            x + y - x * y
        }
        BExpr::Not(e) => 1.0 - selectivity(e, tables),
        BExpr::Binary(a, BinOp::Eq, b) => match (&**a, &**b) {
            (BExpr::Col(t, c), BExpr::Lit(_)) | (BExpr::Lit(_), BExpr::Col(t, c))
                if tables[*t].pk == Some(*c) =>
            {
                1.0 / (tables[*t].row_count.max(1) as f64)
            }
            (BExpr::Col(t1, _), BExpr::Col(t2, _)) if t1 != t2 => {
                // Equi-join: assume the larger side's key is (nearly) unique.
                1.0 / (tables[*t1].row_count.max(tables[*t2].row_count).max(1) as f64)
            }
            _ => 0.1,
        },
        BExpr::Binary(_, BinOp::Ne, _) => 0.9,
        BExpr::Binary(_, BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge, _) => 1.0 / 3.0,
        BExpr::IsNull(_, false) => 0.1,
        BExpr::IsNull(_, true) => 0.9,
        _ => 0.5,
    }
}

/// `Col(t, pk) op Int(v)` (either side), normalized to `(op, v)` with the
/// column on the left.
fn pk_comparison(e: &BExpr, t: usize, pk: usize) -> Option<(BinOp, i64)> {
    if let BExpr::Binary(a, op, b) = e {
        match (&**a, &**b) {
            (BExpr::Col(ta, ca), BExpr::Lit(Value::Int(v))) if *ta == t && *ca == pk => {
                return Some((*op, *v))
            }
            (BExpr::Lit(Value::Int(v)), BExpr::Col(tb, cb)) if *tb == t && *cb == pk => {
                return Some((op.flip(), *v))
            }
            _ => {}
        }
    }
    None
}

fn tighten_lo(cur: Bound<i64>, new: Bound<i64>) -> Bound<i64> {
    let key = |b: &Bound<i64>| match b {
        Bound::Unbounded => (i64::MIN, 0),
        Bound::Included(v) => (*v, 0),
        Bound::Excluded(v) => (*v, 1),
    };
    if key(&new) > key(&cur) {
        new
    } else {
        cur
    }
}

fn tighten_hi(cur: Bound<i64>, new: Bound<i64>) -> Bound<i64> {
    let key = |b: &Bound<i64>| match b {
        Bound::Unbounded => (i64::MAX, 1),
        Bound::Included(v) => (*v, 1),
        Bound::Excluded(v) => (*v, 0),
    };
    if key(&new) < key(&cur) {
        new
    } else {
        cur
    }
}

/// Choose the access path for table `t` given its local conjuncts.
fn access_path(t: usize, meta: &TableMeta, local: Vec<BExpr>, tables: &[TableMeta]) -> Plan {
    let n = meta.row_count.max(1) as f64;
    let layout = vec![(t, meta.columns.len())];
    let sel: f64 = local.iter().map(|e| selectivity(e, tables)).product();
    if let Some(pk) = meta.pk {
        // Point lookup?
        if let Some(i) = local
            .iter()
            .position(|e| matches!(pk_comparison(e, t, pk), Some((BinOp::Eq, _))))
        {
            let mut rest = local;
            let (_, key) = pk_comparison(&rest.remove(i), t, pk).unwrap();
            let rest_sel: f64 = rest.iter().map(|e| selectivity(e, tables)).product();
            return Plan {
                op: Op::PkLookup {
                    t,
                    key,
                    filter: BExpr::and_all(rest),
                },
                rows: rest_sel.min(1.0),
                cost: PROBE_COST,
                layout,
            };
        }
        // Range?
        let (mut lo, mut hi) = (Bound::Unbounded, Bound::Unbounded);
        let mut rest = Vec::new();
        let mut range_sel = 1.0;
        for e in local {
            match pk_comparison(&e, t, pk) {
                Some((BinOp::Gt, v)) => lo = tighten_lo(lo, Bound::Excluded(v)),
                Some((BinOp::Ge, v)) => lo = tighten_lo(lo, Bound::Included(v)),
                Some((BinOp::Lt, v)) => hi = tighten_hi(hi, Bound::Excluded(v)),
                Some((BinOp::Le, v)) => hi = tighten_hi(hi, Bound::Included(v)),
                _ => {
                    rest.push(e);
                    continue;
                }
            }
            range_sel /= 3.0;
        }
        if lo != Bound::Unbounded || hi != Bound::Unbounded {
            let rest_sel: f64 = rest.iter().map(|e| selectivity(e, tables)).product();
            let scanned = (n * range_sel).max(1.0);
            return Plan {
                op: Op::PkRange {
                    t,
                    lo,
                    hi,
                    filter: BExpr::and_all(rest),
                },
                rows: (scanned * rest_sel).max(1.0),
                cost: PROBE_COST + scanned,
                layout,
            };
        }
        return Plan {
            op: Op::SeqScan {
                t,
                filter: BExpr::and_all(rest),
            },
            rows: (n * sel).max(1.0),
            cost: n,
            layout,
        };
    }
    Plan {
        op: Op::SeqScan {
            t,
            filter: BExpr::and_all(local),
        },
        rows: (n * sel).max(1.0),
        cost: n,
        layout,
    }
}

/// `left_expr = right_expr` where one side reads only `left_mask` tables
/// and the other only `right_mask`; returns (left side, right side).
fn equi_sides(e: &BExpr, left_mask: u64, right_mask: u64) -> Option<(BExpr, BExpr)> {
    if let BExpr::Binary(a, BinOp::Eq, b) = e {
        let (ta, tb) = (a.tables(), b.tables());
        if ta != 0 && tb != 0 {
            if ta & !left_mask == 0 && tb & !right_mask == 0 {
                return Some(((**a).clone(), (**b).clone()));
            }
            if tb & !left_mask == 0 && ta & !right_mask == 0 {
                return Some(((**b).clone(), (**a).clone()));
            }
        }
    }
    None
}

/// Plan a SELECT whose FROM tables are already resolved.
pub fn plan_select(sel: &Select, tables: Vec<TableMeta>, aliases: Vec<String>) -> Result<Planned> {
    if tables.len() > 64 {
        return sem("too many tables in one query (max 64)");
    }
    let scope = Scope {
        tables: &tables,
        aliases: &aliases,
    };

    // 1-2. Bind and gather conjuncts.
    let mut conjuncts = Vec::new();
    for e in sel.join_on.iter().chain(sel.filter.iter()) {
        scope.bind(e)?.conjuncts(&mut conjuncts);
    }

    // 3-4. Push single-table predicates into access paths.
    let mut local: Vec<Vec<BExpr>> = vec![Vec::new(); tables.len()];
    let mut multi = Vec::new();
    let mut constant = Vec::new();
    for c in conjuncts {
        let m = c.tables();
        if m == 0 {
            constant.push(c);
        } else if m.count_ones() == 1 {
            local[m.trailing_zeros() as usize].push(c);
        } else {
            multi.push(c);
        }
    }
    let base: Vec<Plan> = local
        .iter()
        .enumerate()
        .map(|(t, l)| access_path(t, &tables[t], l.clone(), &tables))
        .collect();

    // 5. Greedy join ordering.
    let mut remaining: Vec<usize> = (0..tables.len()).collect();
    let first = *remaining
        .iter()
        .min_by(|&&a, &&b| base[a].rows.total_cmp(&base[b].rows))
        .unwrap();
    remaining.retain(|&t| t != first);
    let mut cur = base[first].clone();
    let mut mask: u64 = 1 << first;

    while !remaining.is_empty() {
        let mut best: Option<(Plan, usize, Vec<usize>)> = None;
        let any_connected = remaining.iter().any(|&t| {
            multi
                .iter()
                .any(|c| c.tables() & (1 << t) != 0 && c.tables() & !(mask | (1 << t)) == 0)
        });
        for &t in &remaining {
            let tm = 1u64 << t;
            let applicable: Vec<usize> = (0..multi.len())
                .filter(|&i| multi[i].tables() & tm != 0 && multi[i].tables() & !(mask | tm) == 0)
                .collect();
            if any_connected && applicable.is_empty() {
                continue; // avoid a cross product while a real join exists
            }
            let candidates = join_candidates(
                &cur,
                mask,
                t,
                &base[t],
                &tables,
                &local[t],
                &multi,
                &applicable,
            );
            for plan in candidates {
                if best.as_ref().map_or(true, |(b, _, _)| plan.cost < b.cost) {
                    best = Some((plan, t, applicable.clone()));
                }
            }
        }
        let (plan, t, used) = best.expect("at least one join candidate");
        // Conjuncts consumed by this join are removed from `multi`.
        let mut idx = used;
        idx.sort_unstable_by(|a, b| b.cmp(a));
        for i in idx {
            multi.remove(i);
        }
        cur = plan;
        mask |= 1 << t;
        remaining.retain(|&r| r != t);
    }

    // Leftovers (e.g. constant predicates) become a filter on top.
    let leftovers: Vec<BExpr> = multi.into_iter().chain(constant).collect();
    if let Some(pred) = BExpr::and_all(leftovers) {
        let rows = cur.rows * selectivity(&pred, &tables);
        let cost = cur.cost + cur.rows;
        let layout = cur.layout.clone();
        cur = Plan {
            op: Op::Filter {
                input: Box::new(cur),
                pred,
            },
            rows,
            cost,
            layout,
        };
    }

    // 6. Projection list (needed by ORDER BY alias resolution too).
    let mut exprs = Vec::new();
    let mut columns = Vec::new();
    if sel.items.is_empty() {
        for (t, meta) in tables.iter().enumerate() {
            for (c, col) in meta.columns.iter().enumerate() {
                exprs.push(BExpr::Col(t, c));
                columns.push(col.name.clone());
            }
        }
    } else {
        for item in &sel.items {
            match item {
                SelectItem::Star => {
                    for (t, meta) in tables.iter().enumerate() {
                        for (c, col) in meta.columns.iter().enumerate() {
                            exprs.push(BExpr::Col(t, c));
                            columns.push(col.name.clone());
                        }
                    }
                }
                SelectItem::Expr(e, alias) => {
                    exprs.push(scope.bind(e)?);
                    columns.push(match (alias, e) {
                        (Some(a), _) => a.clone(),
                        (None, Expr::Column(_, c)) => c.clone(),
                        (None, _) => format!("col{}", columns.len() + 1),
                    });
                }
            }
        }
    }

    if !sel.order_by.is_empty() {
        let mut keys = Vec::new();
        for (e, desc) in &sel.order_by {
            let bound = match e {
                Expr::Column(None, name)
                    if columns.iter().any(|c| c.eq_ignore_ascii_case(name)) =>
                {
                    match scope.bind(e) {
                        Ok(b) => b,
                        Err(_) => {
                            let i = columns
                                .iter()
                                .position(|c| c.eq_ignore_ascii_case(name))
                                .unwrap();
                            exprs[i].clone()
                        }
                    }
                }
                _ => scope.bind(e)?,
            };
            keys.push((bound, *desc));
        }
        let n = cur.rows.max(2.0);
        let (rows, layout) = (cur.rows, cur.layout.clone());
        let cost = cur.cost + n * n.log2();
        cur = Plan {
            op: Op::Sort {
                input: Box::new(cur),
                keys,
            },
            rows,
            cost,
            layout,
        };
    }

    let width = exprs.len();
    let (rows, cost) = (cur.rows, cur.cost);
    cur = Plan {
        op: Op::Project {
            input: Box::new(cur),
            exprs,
        },
        rows,
        cost,
        layout: vec![(usize::MAX, width)],
    };
    if let Some(n) = sel.limit {
        let (rows, cost, layout) = (cur.rows.min(n as f64), cur.cost, cur.layout.clone());
        cur = Plan {
            op: Op::Limit {
                input: Box::new(cur),
                n,
            },
            rows,
            cost,
            layout,
        };
    }
    Ok(Planned {
        plan: cur,
        columns,
        tables,
        aliases,
    })
}

/// Cost every way of joining `cur` with table `t`.
#[allow(clippy::too_many_arguments)]
fn join_candidates(
    cur: &Plan,
    mask: u64,
    t: usize,
    base: &Plan,
    tables: &[TableMeta],
    local: &[BExpr],
    multi: &[BExpr],
    applicable: &[usize],
) -> Vec<Plan> {
    let tm = 1u64 << t;
    let preds: Vec<BExpr> = applicable.iter().map(|&i| multi[i].clone()).collect();
    let join_sel: f64 = preds.iter().map(|e| selectivity(e, tables)).product();
    let out_rows = (cur.rows * base.rows * join_sel).max(1.0);
    let mut layout = cur.layout.clone();
    layout.push((t, tables[t].columns.len()));
    let mut out = Vec::new();

    // Index nested loop: some predicate is `t.pk = <expr over cur>`.
    if let Some(pk) = tables[t].pk {
        for (i, p) in preds.iter().enumerate() {
            if let Some((outer, inner)) = equi_sides(p, mask, tm) {
                if inner == BExpr::Col(t, pk) {
                    let mut rest: Vec<BExpr> = preds.clone();
                    rest.remove(i);
                    rest.extend(local.iter().cloned());
                    out.push(Plan {
                        op: Op::IndexNestedLoop {
                            outer: Box::new(cur.clone()),
                            t,
                            outer_key: outer,
                            filter: BExpr::and_all(rest),
                        },
                        rows: out_rows,
                        cost: cur.cost + cur.rows * PROBE_COST,
                        layout: layout.clone(),
                    });
                    break;
                }
            }
        }
    }

    // Hash join on the first equi-join predicate.
    if let Some((i, (lk, rk))) = preds
        .iter()
        .enumerate()
        .find_map(|(i, p)| equi_sides(p, mask, tm).map(|s| (i, s)))
    {
        let mut rest = preds.clone();
        rest.remove(i);
        out.push(Plan {
            op: Op::HashJoin {
                left: Box::new(cur.clone()),
                right: Box::new(base.clone()),
                left_key: lk,
                right_key: rk,
                build_left: cur.rows < base.rows,
                extra: BExpr::and_all(rest),
            },
            rows: out_rows,
            cost: cur.cost + base.cost + cur.rows + base.rows,
            layout: layout.clone(),
        });
    }

    // Nested loop always works.
    out.push(Plan {
        op: Op::NestedLoop {
            left: Box::new(cur.clone()),
            right: Box::new(base.clone()),
            pred: BExpr::and_all(preds),
        },
        rows: out_rows,
        cost: cur.cost + base.cost + cur.rows * base.rows,
        layout,
    });
    out
}

/// Render a plan as indented lines (for EXPLAIN).
pub fn explain(p: &Planned) -> Vec<String> {
    let scope = Scope {
        tables: &p.tables,
        aliases: &p.aliases,
    };
    let name = |t: usize, c: usize| scope.col_name(t, c);
    let show = |e: &BExpr| e.display(&name);
    let opt = |e: &Option<BExpr>| match e {
        Some(e) => format!(" filter={}", show(e)),
        None => String::new(),
    };
    let tname = |t: usize| {
        if p.aliases[t].eq_ignore_ascii_case(&p.tables[t].name) {
            p.tables[t].name.clone()
        } else {
            format!("{} AS {}", p.tables[t].name, p.aliases[t])
        }
    };
    let bound = |b: &Bound<i64>, lo: bool| match (b, lo) {
        (Bound::Unbounded, true) => "-inf".to_string(),
        (Bound::Unbounded, false) => "+inf".to_string(),
        (Bound::Included(v), true) => format!("[{v}"),
        (Bound::Excluded(v), true) => format!("({v}"),
        (Bound::Included(v), false) => format!("{v}]"),
        (Bound::Excluded(v), false) => format!("{v})"),
    };
    let mut out = Vec::new();
    fn walk(plan: &Plan, depth: usize, out: &mut Vec<String>, label: &dyn Fn(&Op) -> String) {
        out.push(format!(
            "{}{}  (rows={:.0} cost={:.0})",
            "  ".repeat(depth),
            label(&plan.op),
            plan.rows,
            plan.cost
        ));
        match &plan.op {
            Op::SeqScan { .. } | Op::PkLookup { .. } | Op::PkRange { .. } => {}
            Op::IndexNestedLoop { outer, .. } => walk(outer, depth + 1, out, label),
            Op::HashJoin { left, right, .. } | Op::NestedLoop { left, right, .. } => {
                walk(left, depth + 1, out, label);
                walk(right, depth + 1, out, label);
            }
            Op::Filter { input, .. }
            | Op::Sort { input, .. }
            | Op::Project { input, .. }
            | Op::Limit { input, .. } => walk(input, depth + 1, out, label),
        }
    }
    let label = |op: &Op| -> String {
        match op {
            Op::SeqScan { t, filter } => format!("SeqScan {}{}", tname(*t), opt(filter)),
            Op::PkLookup { t, key, filter } => {
                format!("PkLookup {} key={key}{}", tname(*t), opt(filter))
            }
            Op::PkRange { t, lo, hi, filter } => format!(
                "PkRange {} {}, {}{}",
                tname(*t),
                bound(lo, true),
                bound(hi, false),
                opt(filter)
            ),
            Op::IndexNestedLoop {
                t,
                outer_key,
                filter,
                ..
            } => format!(
                "IndexNestedLoop probe {} pk = {}{}",
                tname(*t),
                show(outer_key),
                opt(filter)
            ),
            Op::HashJoin {
                left_key,
                right_key,
                build_left,
                extra,
                ..
            } => format!(
                "HashJoin {} = {} build={}{}",
                show(left_key),
                show(right_key),
                if *build_left { "left" } else { "right" },
                opt(extra)
            ),
            Op::NestedLoop { pred, .. } => format!(
                "NestedLoop{}",
                pred.as_ref()
                    .map(|e| format!(" on {}", show(e)))
                    .unwrap_or_default()
            ),
            Op::Filter { pred, .. } => format!("Filter {}", show(pred)),
            Op::Sort { keys, .. } => format!(
                "Sort {}",
                keys.iter()
                    .map(|(e, d)| format!("{}{}", show(e), if *d { " DESC" } else { "" }))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Op::Project { exprs, .. } => format!(
                "Project {}",
                exprs.iter().map(&show).collect::<Vec<_>>().join(", ")
            ),
            Op::Limit { n, .. } => format!("Limit {n}"),
        }
    };
    walk(&p.plan, 0, &mut out, &label);
    out
}
