//! Recursive-descent parser.
//!
//! Expression precedence, lowest first:
//! `OR` < `AND` < `NOT` < comparison / `IS NULL` < `+ -` < `* /` < unary `-`.

use crate::ast::*;
use crate::error::{Error, Result};
use crate::lexer::{lex, Token};
use crate::value::{DataType, Value};

/// Parse one statement (a trailing `;` is allowed).
pub fn parse(sql: &str) -> Result<Statement> {
    let mut p = Parser {
        toks: lex(sql)?,
        pos: 0,
    };
    let stmt = p.statement()?;
    p.eat_sym(";");
    if p.pos != p.toks.len() {
        return Err(p.err("end of statement"));
    }
    Ok(stmt)
}

/// Words that cannot be used as bare aliases.
const RESERVED: [&str; 20] = [
    "SELECT", "FROM", "WHERE", "JOIN", "INNER", "ON", "AND", "OR", "NOT", "ORDER", "BY", "LIMIT",
    "AS", "IS", "NULL", "INSERT", "VALUES", "SET", "ASC", "DESC",
];

struct Parser {
    toks: Vec<Token>,
    pos: usize,
}

impl Parser {
    fn peek(&self) -> Option<&Token> {
        self.toks.get(self.pos)
    }

    fn err(&self, expected: &str) -> Error {
        match self.peek() {
            Some(t) => Error::Parse(format!("expected {expected}, found {t:?}")),
            None => Error::Parse(format!("expected {expected}, found end of input")),
        }
    }

    fn is_kw(&self, kw: &str) -> bool {
        matches!(self.peek(), Some(Token::Ident(s)) if s.eq_ignore_ascii_case(kw))
    }

    fn eat_kw(&mut self, kw: &str) -> bool {
        if self.is_kw(kw) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn kw(&mut self, kw: &str) -> Result<()> {
        if self.eat_kw(kw) {
            Ok(())
        } else {
            Err(self.err(kw))
        }
    }

    fn eat_sym(&mut self, s: &str) -> bool {
        if matches!(self.peek(), Some(Token::Sym(x)) if *x == s) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn sym(&mut self, s: &str) -> Result<()> {
        if self.eat_sym(s) {
            Ok(())
        } else {
            Err(self.err(&format!("'{s}'")))
        }
    }

    fn ident(&mut self) -> Result<String> {
        match self.peek() {
            Some(Token::Ident(s)) if !RESERVED.iter().any(|r| s.eq_ignore_ascii_case(r)) => {
                let s = s.clone();
                self.pos += 1;
                Ok(s)
            }
            _ => Err(self.err("identifier")),
        }
    }

    fn statement(&mut self) -> Result<Statement> {
        if self.eat_kw("CREATE") {
            self.kw("TABLE")?;
            return self.create_table();
        }
        if self.eat_kw("INSERT") {
            self.kw("INTO")?;
            return self.insert();
        }
        if self.eat_kw("EXPLAIN") {
            self.kw("SELECT")?;
            return Ok(Statement::Explain(self.select()?));
        }
        if self.eat_kw("SELECT") {
            return Ok(Statement::Select(self.select()?));
        }
        if self.eat_kw("DELETE") {
            self.kw("FROM")?;
            let table = self.ident()?;
            let filter = if self.eat_kw("WHERE") {
                Some(self.expr()?)
            } else {
                None
            };
            return Ok(Statement::Delete { table, filter });
        }
        if self.eat_kw("UPDATE") {
            let table = self.ident()?;
            self.kw("SET")?;
            let mut set = Vec::new();
            loop {
                let c = self.ident()?;
                self.sym("=")?;
                set.push((c, self.expr()?));
                if !self.eat_sym(",") {
                    break;
                }
            }
            let filter = if self.eat_kw("WHERE") {
                Some(self.expr()?)
            } else {
                None
            };
            return Ok(Statement::Update { table, set, filter });
        }
        Err(self.err("CREATE, INSERT, SELECT, UPDATE, DELETE or EXPLAIN"))
    }

    fn create_table(&mut self) -> Result<Statement> {
        let name = self.ident()?;
        self.sym("(")?;
        let mut columns = Vec::new();
        loop {
            let cname = self.ident()?;
            let tname = self.ident()?;
            let ty = match tname.to_ascii_uppercase().as_str() {
                "INT" | "INTEGER" | "BIGINT" => DataType::Int,
                "FLOAT" | "REAL" | "DOUBLE" => DataType::Float,
                "TEXT" | "VARCHAR" | "STRING" => DataType::Text,
                "BOOL" | "BOOLEAN" => DataType::Bool,
                other => return Err(Error::Parse(format!("unknown type {other}"))),
            };
            if self.eat_sym("(") {
                // VARCHAR(n): accept and ignore the length.
                while !self.eat_sym(")") {
                    if self.peek().is_none() {
                        return Err(self.err("')'"));
                    }
                    self.pos += 1;
                }
            }
            let mut col = ColumnDef {
                name: cname,
                ty,
                primary_key: false,
                not_null: false,
            };
            loop {
                if self.eat_kw("PRIMARY") {
                    self.kw("KEY")?;
                    col.primary_key = true;
                    col.not_null = true;
                } else if self.eat_kw("NOT") {
                    self.kw("NULL")?;
                    col.not_null = true;
                } else {
                    break;
                }
            }
            columns.push(col);
            if !self.eat_sym(",") {
                break;
            }
        }
        self.sym(")")?;
        Ok(Statement::CreateTable { name, columns })
    }

    fn insert(&mut self) -> Result<Statement> {
        let table = self.ident()?;
        let columns = if self.eat_sym("(") {
            let mut cols = vec![self.ident()?];
            while self.eat_sym(",") {
                cols.push(self.ident()?);
            }
            self.sym(")")?;
            Some(cols)
        } else {
            None
        };
        self.kw("VALUES")?;
        let mut rows = Vec::new();
        loop {
            self.sym("(")?;
            let mut row = vec![self.expr()?];
            while self.eat_sym(",") {
                row.push(self.expr()?);
            }
            self.sym(")")?;
            rows.push(row);
            if !self.eat_sym(",") {
                break;
            }
        }
        Ok(Statement::Insert {
            table,
            columns,
            rows,
        })
    }

    fn table_ref(&mut self) -> Result<TableRef> {
        let name = self.ident()?;
        let alias = if self.eat_kw("AS") {
            self.ident()?
        } else if matches!(self.peek(), Some(Token::Ident(_))) {
            self.ident().unwrap_or_else(|_| name.clone())
        } else {
            name.clone()
        };
        Ok(TableRef { name, alias })
    }

    fn select(&mut self) -> Result<Select> {
        let mut items = Vec::new();
        loop {
            if self.eat_sym("*") {
                items.push(SelectItem::Star);
            } else {
                let e = self.expr()?;
                let has_alias = self.eat_kw("AS")
                    || matches!(self.peek(), Some(Token::Ident(s)) if !RESERVED.iter().any(|r| s.eq_ignore_ascii_case(r)));
                let alias = if has_alias { Some(self.ident()?) } else { None };
                items.push(SelectItem::Expr(e, alias));
            }
            if !self.eat_sym(",") {
                break;
            }
        }
        self.kw("FROM")?;
        let mut from = vec![self.table_ref()?];
        let mut join_on = Vec::new();
        loop {
            if self.eat_sym(",") {
                from.push(self.table_ref()?);
            } else if self.is_kw("JOIN") || self.is_kw("INNER") {
                self.eat_kw("INNER");
                self.kw("JOIN")?;
                from.push(self.table_ref()?);
                self.kw("ON")?;
                join_on.push(self.expr()?);
            } else {
                break;
            }
        }
        let filter = if self.eat_kw("WHERE") {
            Some(self.expr()?)
        } else {
            None
        };
        let mut order_by = Vec::new();
        if self.eat_kw("ORDER") {
            self.kw("BY")?;
            loop {
                let e = self.expr()?;
                let desc = if self.eat_kw("DESC") {
                    true
                } else {
                    self.eat_kw("ASC");
                    false
                };
                order_by.push((e, desc));
                if !self.eat_sym(",") {
                    break;
                }
            }
        }
        let limit = if self.eat_kw("LIMIT") {
            match self.peek() {
                Some(Token::Int(n)) if *n >= 0 => {
                    let n = *n as u64;
                    self.pos += 1;
                    Some(n)
                }
                _ => return Err(self.err("non-negative integer")),
            }
        } else {
            None
        };
        if items == vec![SelectItem::Star] {
            items.clear();
        }
        Ok(Select {
            items,
            from,
            join_on,
            filter,
            order_by,
            limit,
        })
    }

    fn expr(&mut self) -> Result<Expr> {
        let mut l = self.and()?;
        while self.eat_kw("OR") {
            l = Expr::Binary(Box::new(l), BinOp::Or, Box::new(self.and()?));
        }
        Ok(l)
    }

    fn and(&mut self) -> Result<Expr> {
        let mut l = self.not()?;
        while self.eat_kw("AND") {
            l = Expr::Binary(Box::new(l), BinOp::And, Box::new(self.not()?));
        }
        Ok(l)
    }

    fn not(&mut self) -> Result<Expr> {
        if self.eat_kw("NOT") {
            return Ok(Expr::Not(Box::new(self.not()?)));
        }
        self.comparison()
    }

    fn comparison(&mut self) -> Result<Expr> {
        let l = self.additive()?;
        if self.eat_kw("IS") {
            let neg = self.eat_kw("NOT");
            self.kw("NULL")?;
            return Ok(Expr::IsNull(Box::new(l), neg));
        }
        let op = match self.peek() {
            Some(Token::Sym("=")) => BinOp::Eq,
            Some(Token::Sym("<>")) | Some(Token::Sym("!=")) => BinOp::Ne,
            Some(Token::Sym("<")) => BinOp::Lt,
            Some(Token::Sym("<=")) => BinOp::Le,
            Some(Token::Sym(">")) => BinOp::Gt,
            Some(Token::Sym(">=")) => BinOp::Ge,
            _ => return Ok(l),
        };
        self.pos += 1;
        Ok(Expr::Binary(Box::new(l), op, Box::new(self.additive()?)))
    }

    fn additive(&mut self) -> Result<Expr> {
        let mut l = self.multiplicative()?;
        loop {
            let op = if self.eat_sym("+") {
                BinOp::Add
            } else if self.eat_sym("-") {
                BinOp::Sub
            } else {
                return Ok(l);
            };
            l = Expr::Binary(Box::new(l), op, Box::new(self.multiplicative()?));
        }
    }

    fn multiplicative(&mut self) -> Result<Expr> {
        let mut l = self.unary()?;
        loop {
            let op = if self.eat_sym("*") {
                BinOp::Mul
            } else if self.eat_sym("/") {
                BinOp::Div
            } else {
                return Ok(l);
            };
            l = Expr::Binary(Box::new(l), op, Box::new(self.unary()?));
        }
    }

    fn unary(&mut self) -> Result<Expr> {
        if self.eat_sym("-") {
            return Ok(match self.unary()? {
                Expr::Lit(Value::Int(i)) => Expr::Lit(Value::Int(-i)),
                Expr::Lit(Value::Float(f)) => Expr::Lit(Value::Float(-f)),
                e => Expr::Neg(Box::new(e)),
            });
        }
        self.primary()
    }

    fn primary(&mut self) -> Result<Expr> {
        let tok = self.peek().cloned().ok_or_else(|| self.err("expression"))?;
        self.pos += 1;
        Ok(match tok {
            Token::Int(i) => Expr::Lit(Value::Int(i)),
            Token::Float(f) => Expr::Lit(Value::Float(f)),
            Token::Str(s) => Expr::Lit(Value::Text(s)),
            Token::Sym("(") => {
                let e = self.expr()?;
                self.sym(")")?;
                e
            }
            Token::Ident(s) if s.eq_ignore_ascii_case("NULL") => Expr::Lit(Value::Null),
            Token::Ident(s) if s.eq_ignore_ascii_case("TRUE") => Expr::Lit(Value::Bool(true)),
            Token::Ident(s) if s.eq_ignore_ascii_case("FALSE") => Expr::Lit(Value::Bool(false)),
            Token::Ident(s) if !RESERVED.iter().any(|r| s.eq_ignore_ascii_case(r)) => {
                if self.eat_sym(".") {
                    let c = self.ident()?;
                    Expr::Column(Some(s), c)
                } else {
                    Expr::Column(None, s)
                }
            }
            _ => {
                self.pos -= 1;
                return Err(self.err("expression"));
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn precedence() {
        let Statement::Select(s) =
            parse("SELECT a FROM t WHERE x = 1 OR y = 2 AND NOT z < 3 + 4 * 5").unwrap()
        else {
            panic!()
        };
        // OR at the top, AND below it, arithmetic innermost.
        let Some(Expr::Binary(_, BinOp::Or, rhs)) = s.filter else {
            panic!("expected OR at the root")
        };
        let Expr::Binary(_, BinOp::And, not) = *rhs else {
            panic!("expected AND")
        };
        let Expr::Not(cmp) = *not else {
            panic!("expected NOT")
        };
        let Expr::Binary(_, BinOp::Lt, sum) = *cmp else {
            panic!("expected <")
        };
        assert!(matches!(*sum, Expr::Binary(_, BinOp::Add, _)));
    }

    #[test]
    fn joins_aliases_order_limit() {
        let Statement::Select(s) = parse(
            "SELECT u.name AS n, o.total FROM users u JOIN orders AS o ON o.uid = u.id, x \
             WHERE o.total > 1 ORDER BY n DESC, o.total LIMIT 5;",
        )
        .unwrap() else {
            panic!()
        };
        assert_eq!(s.from.len(), 3);
        assert_eq!(s.from[0].alias, "u");
        assert_eq!(s.from[1].alias, "o");
        assert_eq!(s.from[2].alias, "x");
        assert_eq!(s.join_on.len(), 1);
        assert_eq!(s.order_by.len(), 2);
        assert!(s.order_by[0].1);
        assert_eq!(s.limit, Some(5));
        assert_eq!(s.items.len(), 2);
    }

    #[test]
    fn create_insert_update_delete() {
        assert!(matches!(
            parse("CREATE TABLE t (id INTEGER PRIMARY KEY, name VARCHAR(20) NOT NULL, w REAL)"),
            Ok(Statement::CreateTable { columns, .. }) if columns.len() == 3 && columns[0].primary_key && columns[1].not_null
        ));
        assert!(matches!(
            parse("INSERT INTO t (a, b) VALUES (1, 'x'), (-2, NULL)"),
            Ok(Statement::Insert { rows, .. }) if rows.len() == 2
        ));
        assert!(matches!(
            parse("UPDATE t SET a = a + 1 WHERE b IS NOT NULL"),
            Ok(Statement::Update { .. })
        ));
        assert!(matches!(
            parse("DELETE FROM t"),
            Ok(Statement::Delete { filter: None, .. })
        ));
        assert!(matches!(
            parse("EXPLAIN SELECT * FROM t"),
            Ok(Statement::Explain(_))
        ));
    }

    #[test]
    fn syntax_errors() {
        for bad in [
            "SELECT FROM t",
            "SELECT * FROM",
            "INSERT INTO t VALUES (1,",
            "CREATE TABLE t (a BLOB)",
            "SELECT * FROM t LIMIT -1",
            "SELECT * FROM t extra garbage here",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }
}
