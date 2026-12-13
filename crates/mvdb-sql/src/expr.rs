//! Bound and compiled expressions, and their evaluation.
//!
//! - [`BExpr`] (bound): column references resolved to `(table, column)`.
//!   The optimizer works on these because they do not depend on where a
//!   column ends up in a joined row.
//! - [`CExpr`] (compiled): column references turned into positions in a
//!   concrete row layout, ready to evaluate.

use std::cmp::Ordering;

use crate::ast::BinOp;
use crate::error::{sem, Result};
use crate::value::Value;

/// A bound expression.
#[derive(Debug, Clone, PartialEq)]
pub enum BExpr {
    /// Literal.
    Lit(Value),
    /// Column `col` of FROM-table number `table`.
    Col(usize, usize),
    /// Binary operator.
    Binary(Box<BExpr>, BinOp, Box<BExpr>),
    /// `NOT`
    Not(Box<BExpr>),
    /// Unary minus.
    Neg(Box<BExpr>),
    /// `IS [NOT] NULL`
    IsNull(Box<BExpr>, bool),
}

impl BExpr {
    /// Bitmask of the FROM tables this expression reads.
    pub fn tables(&self) -> u64 {
        match self {
            BExpr::Lit(_) => 0,
            BExpr::Col(t, _) => 1 << t,
            BExpr::Binary(a, _, b) => a.tables() | b.tables(),
            BExpr::Not(e) | BExpr::Neg(e) | BExpr::IsNull(e, _) => e.tables(),
        }
    }

    /// Split `a AND b AND c` into `[a, b, c]`.
    pub fn conjuncts(self, out: &mut Vec<BExpr>) {
        match self {
            BExpr::Binary(a, BinOp::And, b) => {
                a.conjuncts(out);
                b.conjuncts(out);
            }
            e => out.push(e),
        }
    }

    /// Join a list back with AND.
    pub fn and_all(mut es: Vec<BExpr>) -> Option<BExpr> {
        let first = es.pop()?;
        Some(es.into_iter().rev().fold(first, |acc, e| {
            BExpr::Binary(Box::new(e), BinOp::And, Box::new(acc))
        }))
    }

    /// Render using a column-name lookup.
    pub fn display(&self, name: &dyn Fn(usize, usize) -> String) -> String {
        match self {
            BExpr::Lit(Value::Text(s)) => format!("'{}'", s.replace('\'', "''")),
            BExpr::Lit(v) => v.to_string(),
            BExpr::Col(t, c) => name(*t, *c),
            BExpr::Binary(a, op, b) => {
                format!("({} {} {})", a.display(name), op.as_str(), b.display(name))
            }
            BExpr::Not(e) => format!("NOT {}", e.display(name)),
            BExpr::Neg(e) => format!("-{}", e.display(name)),
            BExpr::IsNull(e, neg) => format!(
                "{} IS {}NULL",
                e.display(name),
                if *neg { "NOT " } else { "" }
            ),
        }
    }

    /// Compile against a row layout: `layout[i] = (table, number of columns)`
    /// in the order tables appear in the row.
    pub fn compile(&self, layout: &[(usize, usize)]) -> CExpr {
        match self {
            BExpr::Lit(v) => CExpr::Lit(v.clone()),
            BExpr::Col(t, c) => {
                let mut off = 0;
                for &(lt, n) in layout {
                    if lt == *t {
                        return CExpr::Col(off + c);
                    }
                    off += n;
                }
                panic!("planner bug: table {t} not in layout {layout:?}")
            }
            BExpr::Binary(a, op, b) => CExpr::Binary(
                Box::new(a.compile(layout)),
                *op,
                Box::new(b.compile(layout)),
            ),
            BExpr::Not(e) => CExpr::Not(Box::new(e.compile(layout))),
            BExpr::Neg(e) => CExpr::Neg(Box::new(e.compile(layout))),
            BExpr::IsNull(e, n) => CExpr::IsNull(Box::new(e.compile(layout)), *n),
        }
    }
}

/// A compiled expression.
#[derive(Debug, Clone)]
pub enum CExpr {
    /// Literal.
    Lit(Value),
    /// Row position.
    Col(usize),
    /// Binary operator.
    Binary(Box<CExpr>, BinOp, Box<CExpr>),
    /// `NOT`
    Not(Box<CExpr>),
    /// Unary minus.
    Neg(Box<CExpr>),
    /// `IS [NOT] NULL`
    IsNull(Box<CExpr>, bool),
}

fn arith(a: Value, op: BinOp, b: Value) -> Result<Value> {
    use Value::*;
    Ok(match (a, b) {
        (Null, _) | (_, Null) => Null,
        (Int(x), Int(y)) => match op {
            BinOp::Add => x.checked_add(y).map(Int).unwrap_or(Null),
            BinOp::Sub => x.checked_sub(y).map(Int).unwrap_or(Null),
            BinOp::Mul => x.checked_mul(y).map(Int).unwrap_or(Null),
            BinOp::Div => {
                if y == 0 {
                    Null
                } else {
                    Int(x / y)
                }
            }
            _ => unreachable!(),
        },
        (x, y) => {
            let f = |v: Value| match v {
                Int(i) => Ok(i as f64),
                Float(f) => Ok(f),
                v => sem(format!("cannot do arithmetic on {v:?}")),
            };
            let (x, y) = (f(x)?, f(y)?);
            Float(match op {
                BinOp::Add => x + y,
                BinOp::Sub => x - y,
                BinOp::Mul => x * y,
                BinOp::Div => {
                    if y == 0.0 {
                        return Ok(Null);
                    }
                    x / y
                }
                _ => unreachable!(),
            })
        }
    })
}

impl CExpr {
    /// Evaluate on a row.
    pub fn eval(&self, row: &[Value]) -> Result<Value> {
        Ok(match self {
            CExpr::Lit(v) => v.clone(),
            CExpr::Col(i) => row[*i].clone(),
            CExpr::Binary(a, BinOp::And, b) => {
                // Three-valued AND: false wins over NULL.
                let l = a.eval(row)?.truth()?;
                if l == Some(false) {
                    return Ok(Value::Bool(false));
                }
                match (l, b.eval(row)?.truth()?) {
                    (_, Some(false)) => Value::Bool(false),
                    (Some(true), Some(true)) => Value::Bool(true),
                    _ => Value::Null,
                }
            }
            CExpr::Binary(a, BinOp::Or, b) => {
                let l = a.eval(row)?.truth()?;
                if l == Some(true) {
                    return Ok(Value::Bool(true));
                }
                match (l, b.eval(row)?.truth()?) {
                    (_, Some(true)) => Value::Bool(true),
                    (Some(false), Some(false)) => Value::Bool(false),
                    _ => Value::Null,
                }
            }
            CExpr::Binary(a, op, b) => {
                let (l, r) = (a.eval(row)?, b.eval(row)?);
                match op {
                    BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div => arith(l, *op, r)?,
                    _ => match l.sql_cmp(&r) {
                        None => Value::Null,
                        Some(o) => Value::Bool(match op {
                            BinOp::Eq => o == Ordering::Equal,
                            BinOp::Ne => o != Ordering::Equal,
                            BinOp::Lt => o == Ordering::Less,
                            BinOp::Le => o != Ordering::Greater,
                            BinOp::Gt => o == Ordering::Greater,
                            BinOp::Ge => o != Ordering::Less,
                            _ => unreachable!(),
                        }),
                    },
                }
            }
            CExpr::Not(e) => match e.eval(row)?.truth()? {
                None => Value::Null,
                Some(b) => Value::Bool(!b),
            },
            CExpr::Neg(e) => match e.eval(row)? {
                Value::Null => Value::Null,
                Value::Int(i) => Value::Int(-i),
                Value::Float(f) => Value::Float(-f),
                v => return sem(format!("cannot negate {v:?}")),
            },
            CExpr::IsNull(e, neg) => Value::Bool((e.eval(row)? == Value::Null) != *neg),
        })
    }

    /// True only if the predicate evaluates to TRUE (NULL counts as false,
    /// as in a WHERE clause).
    pub fn matches(&self, row: &[Value]) -> Result<bool> {
        Ok(self.eval(row)?.truth()? == Some(true))
    }
}
