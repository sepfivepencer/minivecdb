//! Blocking client for the MiniVecDB protocol.

use std::io::{BufReader, BufWriter};
use std::net::{TcpStream, ToSocketAddrs};

use crate::protocol::{read_frame, write_request, Request, Response, VERSION};
use crate::{Error, Result};

/// A connection to an `mvdb serve` server.
#[derive(Debug)]
pub struct Client {
    reader: BufReader<TcpStream>,
    writer: BufWriter<TcpStream>,
    /// Server name from the handshake.
    pub server: String,
}

impl Client {
    /// Connect and do the version handshake.
    pub fn connect(addr: impl ToSocketAddrs) -> Result<Self> {
        let stream = TcpStream::connect(addr)?;
        stream.set_nodelay(true)?;
        let mut c = Client {
            reader: BufReader::new(stream.try_clone()?),
            writer: BufWriter::new(stream),
            server: String::new(),
        };
        match c.call(&Request::Hello {
            version: VERSION,
            client: format!("mvdb-client {}", env!("CARGO_PKG_VERSION")),
        })? {
            Response::Hello { server, .. } => c.server = server,
            other => return Err(Error::Protocol(format!("expected Hello, got {other:?}"))),
        }
        Ok(c)
    }

    /// Send a request and wait for its response. `Error` responses are
    /// returned as [`Error::Remote`].
    pub fn call(&mut self, req: &Request) -> Result<Response> {
        write_request(&mut self.writer, req)?;
        let (op, payload) = read_frame(&mut self.reader)?
            .ok_or_else(|| Error::Protocol("server closed the connection".into()))?;
        match Response::decode(op, &payload)? {
            Response::Error { code, message } => Err(Error::Remote { code, message }),
            r => Ok(r),
        }
    }
}
