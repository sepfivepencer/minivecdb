//! Abstract syntax tree.

use crate::value::{DataType, Value};

/// A parsed statement.
#[derive(Debug, Clone, PartialEq)]
pub enum Statement {
    /// `CREATE TABLE name (col type [PRIMARY KEY] [NOT NULL], ...)`
    CreateTable {
        /// Table name.
        name: String,
        /// Column definitions.
        columns: Vec<ColumnDef>,
    },
    /// `INSERT INTO name [(cols)] VALUES (...), (...)`
    Insert {
        /// Table name.
        table: String,
        /// Explicit column list, if given.
        columns: Option<Vec<String>>,
        /// One expression list per row.
        rows: Vec<Vec<Expr>>,
    },
    /// `SELECT ...`
    Select(Select),
    /// `EXPLAIN SELECT ...`
    Explain(Select),
    /// `DELETE FROM name [WHERE expr]`
    Delete {
        /// Table name.
        table: String,
        /// Filter.
        filter: Option<Expr>,
    },
    /// `UPDATE name SET col = expr, ... [WHERE expr]`
    Update {
        /// Table name.
        table: String,
        /// Assignments.
        set: Vec<(String, Expr)>,
        /// Filter.
        filter: Option<Expr>,
    },
}

/// A column in `CREATE TABLE`.
#[derive(Debug, Clone, PartialEq)]
pub struct ColumnDef {
    /// Name.
    pub name: String,
    /// Declared type.
    pub ty: DataType,
    /// `PRIMARY KEY` (only allowed on one INTEGER column).
    pub primary_key: bool,
    /// `NOT NULL`.
    pub not_null: bool,
}

/// `SELECT items FROM from [JOIN ...] [WHERE] [ORDER BY] [LIMIT]`.
#[derive(Debug, Clone, PartialEq)]
pub struct Select {
    /// Projection list; empty means `*`.
    pub items: Vec<SelectItem>,
    /// Tables in FROM order (first one, then each join).
    pub from: Vec<TableRef>,
    /// `ON` conditions of the joins, in order (inner joins only).
    pub join_on: Vec<Expr>,
    /// `WHERE`.
    pub filter: Option<Expr>,
    /// `ORDER BY expr [DESC]`.
    pub order_by: Vec<(Expr, bool)>,
    /// `LIMIT n`.
    pub limit: Option<u64>,
}

/// One projection.
#[derive(Debug, Clone, PartialEq)]
pub enum SelectItem {
    /// `*`
    Star,
    /// `expr [AS alias]`
    Expr(Expr, Option<String>),
}

/// `name [AS alias]`.
#[derive(Debug, Clone, PartialEq)]
pub struct TableRef {
    /// Table name.
    pub name: String,
    /// Alias (defaults to the name).
    pub alias: String,
}

/// Expressions.
#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    /// Literal.
    Lit(Value),
    /// `[table.]column`
    Column(Option<String>, String),
    /// Binary operator.
    Binary(Box<Expr>, BinOp, Box<Expr>),
    /// `NOT e`
    Not(Box<Expr>),
    /// `-e`
    Neg(Box<Expr>),
    /// `e IS [NOT] NULL` (bool = negated)
    IsNull(Box<Expr>, bool),
}

/// Binary operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BinOp {
    /// `=`
    Eq,
    /// `<>` / `!=`
    Ne,
    /// `<`
    Lt,
    /// `<=`
    Le,
    /// `>`
    Gt,
    /// `>=`
    Ge,
    /// `AND`
    And,
    /// `OR`
    Or,
    /// `+`
    Add,
    /// `-`
    Sub,
    /// `*`
    Mul,
    /// `/`
    Div,
}

impl BinOp {
    /// SQL spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            BinOp::Eq => "=",
            BinOp::Ne => "<>",
            BinOp::Lt => "<",
            BinOp::Le => "<=",
            BinOp::Gt => ">",
            BinOp::Ge => ">=",
            BinOp::And => "AND",
            BinOp::Or => "OR",
            BinOp::Add => "+",
            BinOp::Sub => "-",
            BinOp::Mul => "*",
            BinOp::Div => "/",
        }
    }

    /// `a op b` == `b flip(op) a` for comparisons.
    pub fn flip(self) -> BinOp {
        match self {
            BinOp::Lt => BinOp::Gt,
            BinOp::Le => BinOp::Ge,
            BinOp::Gt => BinOp::Lt,
            BinOp::Ge => BinOp::Le,
            o => o,
        }
    }
}
