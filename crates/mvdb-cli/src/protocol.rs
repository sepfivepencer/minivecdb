//! The MiniVecDB wire protocol (see `docs/protocol.md`).
//!
//! Every message is one frame:
//!
//! ```text
//! +----------------+--------+---------------------+
//! | length: u32 BE | op: u8 | payload (length-1)  |
//! +----------------+--------+---------------------+
//! ```
//!
//! `length` counts the opcode and the payload. Integers are big-endian.
//! A string is a `u32` byte length followed by UTF-8 bytes. Requests use
//! opcodes `0x01..=0x7f`, responses `0x80..=0xff`. One request gets
//! exactly one response, in order, on the same connection.

use std::io::{self, Read, Write};

use mvdb_sql::Value;

/// Protocol version sent in `Hello`.
pub const VERSION: u16 = 1;
/// Largest accepted frame (16 MiB), so a bad length cannot make the
/// server allocate gigabytes.
pub const MAX_FRAME: u32 = 16 << 20;

/// Request opcodes.
pub mod op {
    /// `Hello { version: u16, client: str }`
    pub const HELLO: u8 = 0x01;
    /// `Ping` (empty)
    pub const PING: u8 = 0x02;
    /// `Sql { sql: str }`
    pub const SQL: u8 = 0x03;
    /// `Search { k: u32, query: str }`
    pub const SEARCH: u8 = 0x04;
    /// `Ask { k: u32, question: str }`
    pub const ASK: u8 = 0x05;
    /// `Stats` (empty)
    pub const STATS: u8 = 0x06;

    /// `Hello { version: u16, server: str }`
    pub const R_HELLO: u8 = 0x81;
    /// `Pong` (empty)
    pub const R_PONG: u8 = 0x82;
    /// `Rows { ncols: u16, cols: str*, nrows: u32, values* }`
    pub const R_ROWS: u8 = 0x83;
    /// `Affected { n: u64 }`
    pub const R_AFFECTED: u8 = 0x84;
    /// `Hits { n: u32, hit* }`
    pub const R_HITS: u8 = 0x85;
    /// `Answer { text: str, n: u32, hit* }`
    pub const R_ANSWER: u8 = 0x86;
    /// `Stats { documents: u64, passages: u64, vectors: u64, embedder: str }`
    pub const R_STATS: u8 = 0x87;
    /// `Error { code: u16, message: str }`
    pub const R_ERROR: u8 = 0xff;
}

/// Error codes in `Error` responses.
pub mod code {
    /// Malformed or unknown request.
    pub const BAD_REQUEST: u16 = 1;
    /// Unsupported protocol version.
    pub const VERSION: u16 = 2;
    /// SQL parse or execution error.
    pub const SQL: u16 = 3;
    /// Search failed.
    pub const SEARCH: u16 = 4;
    /// `Ask` sent but the server has no LLM configured.
    pub const NO_LLM: u16 = 5;
    /// The LLM call failed.
    pub const LLM: u16 = 6;
}

/// Value type tags inside `Rows`.
mod tag {
    pub const NULL: u8 = 0;
    pub const INT: u8 = 1;
    pub const FLOAT: u8 = 2;
    pub const TEXT: u8 = 3;
    pub const BOOL: u8 = 4;
}

/// A client request.
#[derive(Debug, Clone, PartialEq)]
pub enum Request {
    /// Version handshake (optional).
    Hello {
        /// Protocol version the client speaks.
        version: u16,
        /// Client name.
        client: String,
    },
    /// Liveness check.
    Ping,
    /// Run one SQL statement.
    Sql(String),
    /// Hybrid search.
    Search {
        /// Query text.
        query: String,
        /// Number of hits.
        k: u32,
    },
    /// Retrieve and answer with the server's LLM.
    Ask {
        /// Question.
        question: String,
        /// Number of passages to retrieve.
        k: u32,
    },
    /// Knowledge-base counters.
    Stats,
}

/// A search hit on the wire.
#[derive(Debug, Clone, PartialEq)]
pub struct WireHit {
    /// Passage id.
    pub passage_id: i64,
    /// Fused score.
    pub score: f64,
    /// Document path.
    pub path: String,
    /// Heading path.
    pub heading: String,
    /// Passage text.
    pub body: String,
}

/// A server response.
#[derive(Debug, Clone, PartialEq)]
pub enum Response {
    /// Handshake reply.
    Hello {
        /// Protocol version the server speaks.
        version: u16,
        /// Server name and version.
        server: String,
    },
    /// Reply to `Ping`.
    Pong,
    /// A result set.
    Rows {
        /// Column names.
        columns: Vec<String>,
        /// Rows (each as long as `columns`).
        rows: Vec<Vec<Value>>,
    },
    /// Rows changed by INSERT/UPDATE/DELETE (or 0 for CREATE).
    Affected(u64),
    /// Search hits, best first.
    Hits(Vec<WireHit>),
    /// An answer and its numbered sources.
    Answer {
        /// Answer text.
        text: String,
        /// Sources (`[1]` is the first).
        sources: Vec<WireHit>,
    },
    /// Counters.
    Stats {
        /// Documents.
        documents: u64,
        /// Passages.
        passages: u64,
        /// Passages with vectors.
        vectors: u64,
        /// Embedder name.
        embedder: String,
    },
    /// Request failed.
    Error {
        /// See [`code`].
        code: u16,
        /// Human-readable message.
        message: String,
    },
}

// ---------------------------------------------------------------- encoding

#[derive(Default)]
struct Enc(Vec<u8>);

impl Enc {
    fn u8(&mut self, v: u8) {
        self.0.push(v);
    }
    fn u16(&mut self, v: u16) {
        self.0.extend_from_slice(&v.to_be_bytes());
    }
    fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_be_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.0.extend_from_slice(&v.to_be_bytes());
    }
    fn i64(&mut self, v: i64) {
        self.0.extend_from_slice(&v.to_be_bytes());
    }
    fn f64(&mut self, v: f64) {
        self.0.extend_from_slice(&v.to_bits().to_be_bytes());
    }
    fn str(&mut self, s: &str) {
        self.u32(s.len() as u32);
        self.0.extend_from_slice(s.as_bytes());
    }
    fn value(&mut self, v: &Value) {
        match v {
            Value::Null => self.u8(tag::NULL),
            Value::Int(i) => {
                self.u8(tag::INT);
                self.i64(*i);
            }
            Value::Float(f) => {
                self.u8(tag::FLOAT);
                self.f64(*f);
            }
            Value::Text(s) => {
                self.u8(tag::TEXT);
                self.str(s);
            }
            Value::Bool(b) => {
                self.u8(tag::BOOL);
                self.u8(*b as u8);
            }
        }
    }
    fn hits(&mut self, hits: &[WireHit]) {
        self.u32(hits.len() as u32);
        for h in hits {
            self.i64(h.passage_id);
            self.f64(h.score);
            self.str(&h.path);
            self.str(&h.heading);
            self.str(&h.body);
        }
    }
}

struct Dec<'a> {
    buf: &'a [u8],
}

fn bad(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

impl<'a> Dec<'a> {
    fn take(&mut self, n: usize) -> io::Result<&'a [u8]> {
        if self.buf.len() < n {
            return Err(bad("truncated message"));
        }
        let (a, b) = self.buf.split_at(n);
        self.buf = b;
        Ok(a)
    }
    fn u8(&mut self) -> io::Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> io::Result<u16> {
        Ok(u16::from_be_bytes(self.take(2)?.try_into().unwrap()))
    }
    fn u32(&mut self) -> io::Result<u32> {
        Ok(u32::from_be_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn u64(&mut self) -> io::Result<u64> {
        Ok(u64::from_be_bytes(self.take(8)?.try_into().unwrap()))
    }
    fn i64(&mut self) -> io::Result<i64> {
        Ok(self.u64()? as i64)
    }
    fn f64(&mut self) -> io::Result<f64> {
        Ok(f64::from_bits(self.u64()?))
    }
    fn str(&mut self) -> io::Result<String> {
        let n = self.u32()? as usize;
        let b = self.take(n)?;
        String::from_utf8(b.to_vec()).map_err(|_| bad("string is not UTF-8"))
    }
    fn value(&mut self) -> io::Result<Value> {
        Ok(match self.u8()? {
            tag::NULL => Value::Null,
            tag::INT => Value::Int(self.i64()?),
            tag::FLOAT => Value::Float(self.f64()?),
            tag::TEXT => Value::Text(self.str()?),
            tag::BOOL => Value::Bool(self.u8()? != 0),
            t => return Err(bad(format!("unknown value tag {t}"))),
        })
    }
    /// Element count, checked against the bytes left so a forged count
    /// cannot trigger a huge allocation.
    fn count(&mut self, min_size: usize) -> io::Result<usize> {
        let n = self.u32()? as usize;
        if n.saturating_mul(min_size) > self.buf.len() {
            return Err(bad("element count larger than message"));
        }
        Ok(n)
    }
    fn hits(&mut self) -> io::Result<Vec<WireHit>> {
        let n = self.count(28)?;
        (0..n)
            .map(|_| {
                Ok(WireHit {
                    passage_id: self.i64()?,
                    score: self.f64()?,
                    path: self.str()?,
                    heading: self.str()?,
                    body: self.str()?,
                })
            })
            .collect()
    }
    fn end(&self) -> io::Result<()> {
        if self.buf.is_empty() {
            Ok(())
        } else {
            Err(bad("trailing bytes in message"))
        }
    }
}

impl Request {
    /// Encode as `(opcode, payload)`.
    pub fn encode(&self) -> (u8, Vec<u8>) {
        let mut e = Enc::default();
        let op = match self {
            Request::Hello { version, client } => {
                e.u16(*version);
                e.str(client);
                op::HELLO
            }
            Request::Ping => op::PING,
            Request::Sql(s) => {
                e.str(s);
                op::SQL
            }
            Request::Search { query, k } => {
                e.u32(*k);
                e.str(query);
                op::SEARCH
            }
            Request::Ask { question, k } => {
                e.u32(*k);
                e.str(question);
                op::ASK
            }
            Request::Stats => op::STATS,
        };
        (op, e.0)
    }

    /// Decode from an opcode and payload.
    pub fn decode(op: u8, payload: &[u8]) -> io::Result<Self> {
        let mut d = Dec { buf: payload };
        let r = match op {
            op::HELLO => Request::Hello {
                version: d.u16()?,
                client: d.str()?,
            },
            op::PING => Request::Ping,
            op::SQL => Request::Sql(d.str()?),
            op::SEARCH => {
                let k = d.u32()?;
                Request::Search { k, query: d.str()? }
            }
            op::ASK => {
                let k = d.u32()?;
                Request::Ask {
                    k,
                    question: d.str()?,
                }
            }
            op::STATS => Request::Stats,
            other => return Err(bad(format!("unknown request opcode 0x{other:02x}"))),
        };
        d.end()?;
        Ok(r)
    }
}

impl Response {
    /// Encode as `(opcode, payload)`.
    pub fn encode(&self) -> (u8, Vec<u8>) {
        let mut e = Enc::default();
        let op = match self {
            Response::Hello { version, server } => {
                e.u16(*version);
                e.str(server);
                op::R_HELLO
            }
            Response::Pong => op::R_PONG,
            Response::Rows { columns, rows } => {
                e.u16(columns.len() as u16);
                for c in columns {
                    e.str(c);
                }
                e.u32(rows.len() as u32);
                for row in rows {
                    for v in row {
                        e.value(v);
                    }
                }
                op::R_ROWS
            }
            Response::Affected(n) => {
                e.u64(*n);
                op::R_AFFECTED
            }
            Response::Hits(h) => {
                e.hits(h);
                op::R_HITS
            }
            Response::Answer { text, sources } => {
                e.str(text);
                e.hits(sources);
                op::R_ANSWER
            }
            Response::Stats {
                documents,
                passages,
                vectors,
                embedder,
            } => {
                e.u64(*documents);
                e.u64(*passages);
                e.u64(*vectors);
                e.str(embedder);
                op::R_STATS
            }
            Response::Error { code, message } => {
                e.u16(*code);
                e.str(message);
                op::R_ERROR
            }
        };
        (op, e.0)
    }

    /// Decode from an opcode and payload.
    pub fn decode(op: u8, payload: &[u8]) -> io::Result<Self> {
        let mut d = Dec { buf: payload };
        let r = match op {
            op::R_HELLO => Response::Hello {
                version: d.u16()?,
                server: d.str()?,
            },
            op::R_PONG => Response::Pong,
            op::R_ROWS => {
                let ncols = d.u16()? as usize;
                let columns = (0..ncols)
                    .map(|_| d.str())
                    .collect::<io::Result<Vec<_>>>()?;
                let nrows = d.count(ncols)?;
                if ncols == 0 && nrows > 0 {
                    return Err(bad("rows without columns"));
                }
                let mut rows = Vec::with_capacity(nrows);
                for _ in 0..nrows {
                    rows.push(
                        (0..ncols)
                            .map(|_| d.value())
                            .collect::<io::Result<Vec<_>>>()?,
                    );
                }
                Response::Rows { columns, rows }
            }
            op::R_AFFECTED => Response::Affected(d.u64()?),
            op::R_HITS => Response::Hits(d.hits()?),
            op::R_ANSWER => Response::Answer {
                text: d.str()?,
                sources: d.hits()?,
            },
            op::R_STATS => Response::Stats {
                documents: d.u64()?,
                passages: d.u64()?,
                vectors: d.u64()?,
                embedder: d.str()?,
            },
            op::R_ERROR => Response::Error {
                code: d.u16()?,
                message: d.str()?,
            },
            other => return Err(bad(format!("unknown response opcode 0x{other:02x}"))),
        };
        d.end()?;
        Ok(r)
    }
}

/// Write one frame.
pub fn write_frame(w: &mut impl Write, op: u8, payload: &[u8]) -> io::Result<()> {
    let len = payload.len() as u64 + 1;
    if len > MAX_FRAME as u64 {
        return Err(bad("message too large"));
    }
    let mut buf = Vec::with_capacity(5 + payload.len());
    buf.extend_from_slice(&(len as u32).to_be_bytes());
    buf.push(op);
    buf.extend_from_slice(payload);
    w.write_all(&buf)?;
    w.flush()
}

/// Read one frame. `Ok(None)` on a clean end of stream between frames.
pub fn read_frame(r: &mut impl Read) -> io::Result<Option<(u8, Vec<u8>)>> {
    let mut len = [0u8; 4];
    let mut got = 0;
    while got < 4 {
        match r.read(&mut len[got..])? {
            0 if got == 0 => return Ok(None),
            0 => return Err(io::ErrorKind::UnexpectedEof.into()),
            n => got += n,
        }
    }
    let len = u32::from_be_bytes(len);
    if len == 0 || len > MAX_FRAME {
        return Err(bad(format!("bad frame length {len}")));
    }
    let mut buf = vec![0u8; len as usize];
    r.read_exact(&mut buf)?;
    let op = buf[0];
    buf.remove(0);
    Ok(Some((op, buf)))
}

/// Write a request frame.
pub fn write_request(w: &mut impl Write, req: &Request) -> io::Result<()> {
    let (op, p) = req.encode();
    write_frame(w, op, &p)
}

/// Write a response frame.
pub fn write_response(w: &mut impl Write, resp: &Response) -> io::Result<()> {
    let (op, p) = resp.encode();
    write_frame(w, op, &p)
}
