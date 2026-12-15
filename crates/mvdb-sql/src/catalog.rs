//! System catalog: table schemas and statistics, stored in a B+ tree.
//!
//! The catalog tree lives in storage root slot [`CATALOG_SLOT`]. Key:
//! `b"t:" + lowercase table name`. Value: the encoded [`TableMeta`].
//! Each table's rows live in their own tree, keyed by the row id encoded
//! with [`rowid_key`] so byte order equals numeric order.

use mvdb_storage::{TreeId, Txn};

use crate::error::{sem, Error, Result};
use crate::value::{decode_type, encode_type, DataType};

/// Storage root slot of the catalog tree.
pub const CATALOG_SLOT: usize = 8;

/// A column.
#[derive(Debug, Clone, PartialEq)]
pub struct Column {
    /// Name as declared.
    pub name: String,
    /// Type.
    pub ty: DataType,
    /// `NOT NULL` constraint.
    pub not_null: bool,
}

/// Everything the planner and executor need to know about a table.
#[derive(Debug, Clone, PartialEq)]
pub struct TableMeta {
    /// Name as declared.
    pub name: String,
    /// Tree holding the rows.
    pub tree: TreeId,
    /// Columns in order.
    pub columns: Vec<Column>,
    /// Index of the `INTEGER PRIMARY KEY` column, which is the row id.
    pub pk: Option<usize>,
    /// Next row id for tables without a primary key (or after the largest).
    pub next_rowid: i64,
    /// Row count, maintained by INSERT and DELETE (used by the optimizer).
    pub row_count: u64,
}

impl TableMeta {
    /// Find a column by name (case-insensitive).
    pub fn column(&self, name: &str) -> Option<usize> {
        self.columns
            .iter()
            .position(|c| c.name.eq_ignore_ascii_case(name))
    }

    fn encode(&self) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(&self.tree.to_le_bytes());
        b.extend_from_slice(&self.next_rowid.to_le_bytes());
        b.extend_from_slice(&self.row_count.to_le_bytes());
        b.extend_from_slice(&self.pk.map_or(-1i32, |p| p as i32).to_le_bytes());
        b.extend_from_slice(&(self.name.len() as u16).to_le_bytes());
        b.extend_from_slice(self.name.as_bytes());
        b.extend_from_slice(&(self.columns.len() as u16).to_le_bytes());
        for c in &self.columns {
            b.extend_from_slice(&(c.name.len() as u16).to_le_bytes());
            b.extend_from_slice(c.name.as_bytes());
            b.push(encode_type(c.ty));
            b.push(c.not_null as u8);
        }
        b
    }

    fn decode(b: &[u8]) -> Result<Self> {
        let bad = || Error::Semantic("corrupt catalog entry".into());
        let mut at = 0usize;
        let mut take = |n: usize| -> Result<&[u8]> {
            let s = b.get(at..at + n).ok_or_else(bad)?;
            at += n;
            Ok(s)
        };
        let tree = u32::from_le_bytes(take(4)?.try_into().unwrap());
        let next_rowid = i64::from_le_bytes(take(8)?.try_into().unwrap());
        let row_count = u64::from_le_bytes(take(8)?.try_into().unwrap());
        let pk = i32::from_le_bytes(take(4)?.try_into().unwrap());
        let nl = u16::from_le_bytes(take(2)?.try_into().unwrap()) as usize;
        let name = String::from_utf8(take(nl)?.to_vec()).map_err(|_| bad())?;
        let n = u16::from_le_bytes(take(2)?.try_into().unwrap()) as usize;
        let mut columns = Vec::with_capacity(n);
        for _ in 0..n {
            let l = u16::from_le_bytes(take(2)?.try_into().unwrap()) as usize;
            let cname = String::from_utf8(take(l)?.to_vec()).map_err(|_| bad())?;
            let ty = decode_type(take(1)?[0])?;
            let not_null = take(1)?[0] != 0;
            columns.push(Column {
                name: cname,
                ty,
                not_null,
            });
        }
        Ok(TableMeta {
            name,
            tree,
            columns,
            pk: (pk >= 0).then_some(pk as usize),
            next_rowid,
            row_count,
        })
    }
}

fn key(name: &str) -> Vec<u8> {
    let mut k = b"t:".to_vec();
    k.extend_from_slice(name.to_ascii_lowercase().as_bytes());
    k
}

/// Order-preserving key for a row id.
pub fn rowid_key(id: i64) -> [u8; 8] {
    ((id as u64) ^ (1 << 63)).to_be_bytes()
}

/// Inverse of [`rowid_key`].
pub fn rowid_from_key(k: &[u8]) -> i64 {
    (u64::from_be_bytes(k.try_into().expect("8-byte row key")) ^ (1 << 63)) as i64
}

/// Look up a table.
pub fn get(txn: &mut Txn, catalog: TreeId, name: &str) -> Result<Option<TableMeta>> {
    match txn.get(catalog, &key(name))? {
        Some(v) => Ok(Some(TableMeta::decode(&v)?)),
        None => Ok(None),
    }
}

/// Look up a table or fail with "no such table".
pub fn require(txn: &mut Txn, catalog: TreeId, name: &str) -> Result<TableMeta> {
    match get(txn, catalog, name)? {
        Some(t) => Ok(t),
        None => sem(format!("no such table: {name}")),
    }
}

/// Insert or replace a table's catalog entry.
pub fn put(txn: &mut Txn, catalog: TreeId, meta: &TableMeta) -> Result<()> {
    txn.put(catalog, &key(&meta.name), &meta.encode())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meta_roundtrip_and_rowid_order() {
        let m = TableMeta {
            name: "Users".into(),
            tree: 7,
            columns: vec![
                Column {
                    name: "id".into(),
                    ty: DataType::Int,
                    not_null: true,
                },
                Column {
                    name: "bio".into(),
                    ty: DataType::Text,
                    not_null: false,
                },
            ],
            pk: Some(0),
            next_rowid: 42,
            row_count: 3,
        };
        assert_eq!(TableMeta::decode(&m.encode()).unwrap(), m);
        let ids = [-5i64, -1, 0, 1, 1000, i64::MAX, i64::MIN];
        let mut sorted = ids;
        sorted.sort();
        let mut by_key = ids;
        by_key.sort_by_key(|&i| rowid_key(i));
        assert_eq!(by_key, sorted);
        assert_eq!(rowid_from_key(&rowid_key(-77)), -77);
    }
}
