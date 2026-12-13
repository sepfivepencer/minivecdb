//! Values, types, comparison and the on-disk row format.

use std::cmp::Ordering;
use std::fmt;

use crate::error::{sem, Error, Result};

/// Column types.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DataType {
    /// 64-bit signed integer.
    Int,
    /// 64-bit float.
    Float,
    /// UTF-8 text.
    Text,
    /// Boolean.
    Bool,
}

impl DataType {
    fn tag(self) -> u8 {
        match self {
            DataType::Int => 1,
            DataType::Float => 2,
            DataType::Text => 3,
            DataType::Bool => 4,
        }
    }

    fn from_tag(t: u8) -> Result<Self> {
        Ok(match t {
            1 => DataType::Int,
            2 => DataType::Float,
            3 => DataType::Text,
            4 => DataType::Bool,
            _ => return sem(format!("corrupt type tag {t}")),
        })
    }
}

impl fmt::Display for DataType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            DataType::Int => "INT",
            DataType::Float => "FLOAT",
            DataType::Text => "TEXT",
            DataType::Bool => "BOOL",
        })
    }
}

/// A SQL value.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    /// SQL NULL.
    Null,
    /// Integer.
    Int(i64),
    /// Float.
    Float(f64),
    /// Text.
    Text(String),
    /// Boolean.
    Bool(bool),
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::Null => f.write_str("NULL"),
            Value::Int(i) => write!(f, "{i}"),
            Value::Float(x) => write!(f, "{x}"),
            Value::Text(s) => f.write_str(s),
            Value::Bool(b) => write!(f, "{b}"),
        }
    }
}

impl Value {
    /// SQL comparison: `None` if either side is NULL or the types cannot be
    /// compared.
    pub fn sql_cmp(&self, other: &Value) -> Option<Ordering> {
        match (self, other) {
            (Value::Int(a), Value::Int(b)) => Some(a.cmp(b)),
            (Value::Int(a), Value::Float(b)) => (*a as f64).partial_cmp(b),
            (Value::Float(a), Value::Int(b)) => a.partial_cmp(&(*b as f64)),
            (Value::Float(a), Value::Float(b)) => a.partial_cmp(b),
            (Value::Text(a), Value::Text(b)) => Some(a.cmp(b)),
            (Value::Bool(a), Value::Bool(b)) => Some(a.cmp(b)),
            _ => None,
        }
    }

    /// Total order for ORDER BY: NULL < numbers < text < bool.
    pub fn sort_cmp(&self, other: &Value) -> Ordering {
        fn rank(v: &Value) -> u8 {
            match v {
                Value::Null => 0,
                Value::Int(_) | Value::Float(_) => 1,
                Value::Text(_) => 2,
                Value::Bool(_) => 3,
            }
        }
        self.sql_cmp(other)
            .unwrap_or_else(|| rank(self).cmp(&rank(other)))
    }

    /// Key for hash joins: equal SQL values give equal keys; NULL gives
    /// `None` (NULL never joins).
    pub fn hash_key(&self) -> Option<HashKey> {
        Some(match self {
            Value::Null => return None,
            Value::Int(i) => HashKey::Int(*i),
            Value::Float(f) if f.fract() == 0.0 && f.abs() < 9.0e15 => HashKey::Int(*f as i64),
            Value::Float(f) => HashKey::Float(f.to_bits()),
            Value::Text(s) => HashKey::Text(s.clone()),
            Value::Bool(b) => HashKey::Int(*b as i64 + (1 << 62)),
        })
    }

    /// Three-valued truth: `Some(true/false)` or `None` for NULL.
    pub fn truth(&self) -> Result<Option<bool>> {
        match self {
            Value::Null => Ok(None),
            Value::Bool(b) => Ok(Some(*b)),
            Value::Int(i) => Ok(Some(*i != 0)),
            v => sem(format!("expected a boolean, got {v}")),
        }
    }

    /// Check (and coerce) a value for a column of type `ty`.
    pub fn coerce(self, ty: DataType) -> Result<Value> {
        Ok(match (self, ty) {
            (Value::Null, _) => Value::Null,
            (Value::Int(i), DataType::Int) => Value::Int(i),
            (Value::Int(i), DataType::Float) => Value::Float(i as f64),
            (Value::Float(f), DataType::Float) => Value::Float(f),
            (Value::Text(s), DataType::Text) => Value::Text(s),
            (Value::Bool(b), DataType::Bool) => Value::Bool(b),
            (v, ty) => return sem(format!("cannot store {v:?} in a {ty} column")),
        })
    }
}

/// Hashable form of a non-NULL value.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum HashKey {
    /// Integers (and integral floats, and bools in a separate range).
    Int(i64),
    /// Non-integral floats, by bit pattern.
    Float(u64),
    /// Text.
    Text(String),
}

/// A row is a vector of values in column order.
pub type Row = Vec<Value>;

/// Encode a row: `u16 n`, then per value a tag byte and payload.
pub fn encode_row(row: &[Value]) -> Vec<u8> {
    let mut out = Vec::with_capacity(2 + row.len() * 9);
    out.extend_from_slice(&(row.len() as u16).to_le_bytes());
    for v in row {
        match v {
            Value::Null => out.push(0),
            Value::Int(i) => {
                out.push(1);
                out.extend_from_slice(&i.to_le_bytes());
            }
            Value::Float(f) => {
                out.push(2);
                out.extend_from_slice(&f.to_le_bytes());
            }
            Value::Text(s) => {
                out.push(3);
                out.extend_from_slice(&(s.len() as u32).to_le_bytes());
                out.extend_from_slice(s.as_bytes());
            }
            Value::Bool(b) => {
                out.push(4);
                out.push(*b as u8);
            }
        }
    }
    out
}

/// Decode a row written by [`encode_row`].
pub fn decode_row(b: &[u8]) -> Result<Row> {
    let bad = || Error::Semantic("corrupt row".into());
    let mut r = Reader { b, at: 0 };
    let n = u16::from_le_bytes(r.take(2).ok_or_else(bad)?.try_into().unwrap()) as usize;
    let mut row = Vec::with_capacity(n);
    for _ in 0..n {
        let tag = r.take(1).ok_or_else(bad)?[0];
        row.push(match tag {
            0 => Value::Null,
            1 => Value::Int(i64::from_le_bytes(
                r.take(8).ok_or_else(bad)?.try_into().unwrap(),
            )),
            2 => Value::Float(f64::from_le_bytes(
                r.take(8).ok_or_else(bad)?.try_into().unwrap(),
            )),
            3 => {
                let len =
                    u32::from_le_bytes(r.take(4).ok_or_else(bad)?.try_into().unwrap()) as usize;
                let s = r.take(len).ok_or_else(bad)?;
                Value::Text(String::from_utf8(s.to_vec()).map_err(|_| bad())?)
            }
            4 => Value::Bool(r.take(1).ok_or_else(bad)?[0] != 0),
            _ => return Err(bad()),
        });
    }
    Ok(row)
}

struct Reader<'a> {
    b: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let s = self.b.get(self.at..self.at + n)?;
        self.at += n;
        Some(s)
    }
}

pub(crate) fn encode_type(t: DataType) -> u8 {
    t.tag()
}

pub(crate) fn decode_type(t: u8) -> Result<DataType> {
    DataType::from_tag(t)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn value() -> impl Strategy<Value = Value> {
        prop_oneof![
            Just(Value::Null),
            any::<i64>().prop_map(Value::Int),
            any::<f64>()
                .prop_filter("no NaN", |f| !f.is_nan())
                .prop_map(Value::Float),
            ".{0,20}".prop_map(Value::Text),
            any::<bool>().prop_map(Value::Bool),
        ]
    }

    proptest! {
        #[test]
        fn row_roundtrip(row in prop::collection::vec(value(), 0..10)) {
            prop_assert_eq!(decode_row(&encode_row(&row)).unwrap(), row);
        }

        #[test]
        fn equal_values_have_equal_hash_keys(a in any::<i32>()) {
            prop_assert_eq!(Value::Int(a as i64).hash_key(), Value::Float(a as f64).hash_key());
        }
    }

    #[test]
    fn null_semantics() {
        assert_eq!(Value::Null.sql_cmp(&Value::Int(1)), None);
        assert_eq!(Value::Null.hash_key(), None);
        assert_eq!(
            Value::Int(2).sql_cmp(&Value::Float(2.5)),
            Some(Ordering::Less)
        );
    }
}
