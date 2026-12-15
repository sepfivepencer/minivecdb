//! TCP server: one thread per connection, all sharing one [`Kb`].
//!
//! The storage engine already serializes writers and lets readers run
//! with strict two-phase locking, so connection threads simply call into
//! the shared knowledge base.

use std::io::{self, BufReader, BufWriter};
use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::kb::{Kb, SearchHit};
use crate::llm::Llm;
use crate::protocol::{self, code, read_frame, write_response, Request, Response, WireHit};

/// Close a connection after this long without a request.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(300);
/// Largest `k` a client may ask for.
pub const MAX_K: u32 = 100;

/// A bound listener.
#[derive(Debug)]
pub struct Server {
    listener: TcpListener,
}

impl Server {
    /// Bind to an address like `127.0.0.1:7878` (port 0 picks a free port).
    pub fn bind(addr: impl ToSocketAddrs) -> io::Result<Self> {
        Ok(Self {
            listener: TcpListener::bind(addr)?,
        })
    }

    /// The bound address.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    /// Accept connections until `stop` is set. After setting `stop`,
    /// connect once to the server address to wake the accept loop. Returns
    /// when all connections have closed.
    pub fn serve(&self, kb: &Kb<'_>, llm: Option<&dyn Llm>, stop: &AtomicBool) -> io::Result<()> {
        std::thread::scope(|s| {
            for stream in self.listener.incoming() {
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                match stream {
                    Ok(stream) => {
                        s.spawn(move || {
                            let peer = stream.peer_addr().ok();
                            if let Err(e) = handle(stream, kb, llm) {
                                if e.kind() != io::ErrorKind::WouldBlock
                                    && e.kind() != io::ErrorKind::TimedOut
                                {
                                    eprintln!("connection {peer:?}: {e}");
                                }
                            }
                        });
                    }
                    Err(e) => eprintln!("accept: {e}"),
                }
            }
        });
        Ok(())
    }
}

fn handle(stream: TcpStream, kb: &Kb<'_>, llm: Option<&dyn Llm>) -> io::Result<()> {
    stream.set_read_timeout(Some(IDLE_TIMEOUT))?;
    stream.set_nodelay(true)?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut writer = BufWriter::new(stream);
    while let Some((op, payload)) = read_frame(&mut reader)? {
        let resp = match Request::decode(op, &payload) {
            Ok(req) => respond(req, kb, llm),
            Err(e) => {
                // We cannot trust the rest of the stream after a bad frame.
                let resp = err(code::BAD_REQUEST, e.to_string());
                write_response(&mut writer, &resp)?;
                return Ok(());
            }
        };
        let (op, body) = resp.encode();
        if body.len() as u64 + 1 > protocol::MAX_FRAME as u64 {
            let too_big = err(
                code::SQL,
                "result is larger than 16 MiB; add a LIMIT or select fewer columns",
            );
            write_response(&mut writer, &too_big)?;
        } else {
            protocol::write_frame(&mut writer, op, &body)?;
        }
    }
    Ok(())
}

fn err(code: u16, message: impl Into<String>) -> Response {
    Response::Error {
        code,
        message: message.into(),
    }
}

fn wire(h: SearchHit) -> WireHit {
    WireHit {
        passage_id: h.passage_id,
        score: h.score,
        path: h.path,
        heading: h.heading,
        body: h.body,
    }
}

/// Handle one request (public so it can be tested without sockets).
pub fn respond(req: Request, kb: &Kb<'_>, llm: Option<&dyn Llm>) -> Response {
    match req {
        Request::Hello { version, .. } if version != protocol::VERSION => err(
            code::VERSION,
            format!(
                "server speaks protocol version {}, client sent {version}",
                protocol::VERSION
            ),
        ),
        Request::Hello { .. } => Response::Hello {
            version: protocol::VERSION,
            server: format!("mvdb {}", env!("CARGO_PKG_VERSION")),
        },
        Request::Ping => Response::Pong,
        Request::Sql(sql) => match kb.db().execute(&sql) {
            Ok(r) if r.columns.is_empty() => Response::Affected(r.affected),
            Ok(r) => Response::Rows {
                columns: r.columns,
                rows: r.rows,
            },
            Err(e) => err(code::SQL, e.to_string()),
        },
        Request::Search { query, k } => match kb.search(&query, k.clamp(1, MAX_K) as usize) {
            Ok(hits) => Response::Hits(hits.into_iter().map(wire).collect()),
            Err(e) => err(code::SEARCH, e.to_string()),
        },
        Request::Ask { question, k } => {
            let Some(llm) = llm else {
                return err(
                    code::NO_LLM,
                    "this server has no LLM configured (start it with --llm)",
                );
            };
            match kb.ask(llm, &question, k.clamp(1, MAX_K) as usize) {
                Ok(a) => Response::Answer {
                    text: a.text,
                    sources: a.sources.into_iter().map(wire).collect(),
                },
                Err(e) => err(code::LLM, e.to_string()),
            }
        }
        Request::Stats => match kb.stats() {
            Ok(s) => Response::Stats {
                documents: s.documents,
                passages: s.passages,
                vectors: s.vectors,
                embedder: s.embedder,
            },
            Err(e) => err(code::SEARCH, e.to_string()),
        },
    }
}
