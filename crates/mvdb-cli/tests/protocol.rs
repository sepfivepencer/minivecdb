use std::io::{Cursor, Write};
use std::net::TcpStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use mvdb_cli::client::Client;
use mvdb_cli::embed::HashEmbedder;
use mvdb_cli::protocol::{
    code, read_frame, write_request, write_response, Request, Response, WireHit, MAX_FRAME,
};
use mvdb_cli::server::Server;
use mvdb_cli::{Error, Kb, Llm};
use mvdb_sql::{Database, Value};
use proptest::prelude::*;

fn value() -> impl Strategy<Value = Value> {
    prop_oneof![
        Just(Value::Null),
        any::<i64>().prop_map(Value::Int),
        any::<f64>()
            .prop_filter("NaN != NaN", |f| !f.is_nan())
            .prop_map(Value::Float),
        "\\PC{0,20}".prop_map(Value::Text),
        any::<bool>().prop_map(Value::Bool),
    ]
}

fn hit() -> impl Strategy<Value = WireHit> {
    (
        any::<i64>(),
        0.0f64..1.0,
        "\\PC{0,10}",
        "\\PC{0,10}",
        "\\PC{0,40}",
    )
        .prop_map(|(passage_id, score, path, heading, body)| WireHit {
            passage_id,
            score,
            path,
            heading,
            body,
        })
}

fn request() -> impl Strategy<Value = Request> {
    prop_oneof![
        (any::<u16>(), "\\PC{0,10}")
            .prop_map(|(version, client)| Request::Hello { version, client }),
        Just(Request::Ping),
        "\\PC{0,50}".prop_map(Request::Sql),
        ("\\PC{0,50}", any::<u32>()).prop_map(|(query, k)| Request::Search { query, k }),
        ("\\PC{0,50}", any::<u32>()).prop_map(|(question, k)| Request::Ask { question, k }),
        Just(Request::Stats),
    ]
}

fn response() -> impl Strategy<Value = Response> {
    prop_oneof![
        (any::<u16>(), "\\PC{0,10}")
            .prop_map(|(version, server)| Response::Hello { version, server }),
        Just(Response::Pong),
        (1usize..5)
            .prop_flat_map(|n| (
                prop::collection::vec("[a-z]{1,6}", n),
                prop::collection::vec(prop::collection::vec(value(), n), 0..6)
            ))
            .prop_map(|(columns, rows)| Response::Rows { columns, rows }),
        any::<u64>().prop_map(Response::Affected),
        prop::collection::vec(hit(), 0..4).prop_map(Response::Hits),
        ("\\PC{0,40}", prop::collection::vec(hit(), 0..4))
            .prop_map(|(text, sources)| Response::Answer { text, sources }),
        (any::<u64>(), any::<u64>(), any::<u64>(), "[a-z0-9:-]{0,12}").prop_map(
            |(documents, passages, vectors, embedder)| Response::Stats {
                documents,
                passages,
                vectors,
                embedder
            }
        ),
        (any::<u16>(), "\\PC{0,30}").prop_map(|(code, message)| Response::Error { code, message }),
    ]
}

proptest! {
    #[test]
    fn requests_round_trip(reqs in prop::collection::vec(request(), 1..8)) {
        let mut buf = Vec::new();
        for r in &reqs {
            write_request(&mut buf, r).unwrap();
        }
        let mut cur = Cursor::new(buf);
        for r in &reqs {
            let (op, p) = read_frame(&mut cur).unwrap().unwrap();
            prop_assert_eq!(&Request::decode(op, &p).unwrap(), r);
        }
        prop_assert!(read_frame(&mut cur).unwrap().is_none());
    }

    #[test]
    fn responses_round_trip(resp in response()) {
        let mut buf = Vec::new();
        write_response(&mut buf, &resp).unwrap();
        let (op, p) = read_frame(&mut Cursor::new(buf)).unwrap().unwrap();
        prop_assert_eq!(Response::decode(op, &p).unwrap(), resp);
    }

    /// Garbage must give errors, never panics or huge allocations.
    #[test]
    fn garbage_never_panics(op in any::<u8>(), payload in prop::collection::vec(any::<u8>(), 0..64)) {
        let _ = Request::decode(op, &payload);
        let _ = Response::decode(op, &payload);
    }
}

#[test]
fn frame_limits() {
    // Length 0 and lengths over the cap are rejected before allocating.
    assert!(read_frame(&mut Cursor::new(vec![0, 0, 0, 0])).is_err());
    let mut big = (MAX_FRAME + 1).to_be_bytes().to_vec();
    big.push(1);
    assert!(read_frame(&mut Cursor::new(big)).is_err());
    // Truncated frame.
    assert!(read_frame(&mut Cursor::new(vec![0, 0, 0, 9, 3, 0])).is_err());
    // A forged row count larger than the message.
    let mut p = vec![0, 1, 0, 0, 0, 1, b'a'];
    p.extend_from_slice(&u32::MAX.to_be_bytes());
    assert!(Response::decode(0x83, &p).is_err());
}

#[test]
fn wire_layout_is_stable() {
    // Pin the exact bytes so docs/protocol.md stays true.
    let mut buf = Vec::new();
    write_request(
        &mut buf,
        &Request::Search {
            query: "wal".into(),
            k: 5,
        },
    )
    .unwrap();
    assert_eq!(
        buf,
        [0, 0, 0, 12, 0x04, 0, 0, 0, 5, 0, 0, 0, 3, b'w', b'a', b'l']
    );
    let mut buf = Vec::new();
    write_response(
        &mut buf,
        &Response::Error {
            code: 3,
            message: "no".into(),
        },
    )
    .unwrap();
    assert_eq!(buf, [0, 0, 0, 9, 0xff, 0, 3, 0, 0, 0, 2, b'n', b'o']);
}

struct EchoLlm;

impl Llm for EchoLlm {
    fn name(&self) -> String {
        "echo".into()
    }
    fn complete(&self, _system: &str, user: &str) -> mvdb_cli::Result<String> {
        Ok(format!("answer from {} bytes of context [1]", user.len()))
    }
}

#[test]
fn server_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(dir.path().join("kb.mvdb")).unwrap();
    let kb = Kb::open(&db, Some(Box::new(HashEmbedder::new(64)))).unwrap();
    let notes = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/notes");
    kb.import_path(&notes, &mut |_, _| {}).unwrap();

    let server = Server::bind("127.0.0.1:0").unwrap();
    let addr = server.local_addr().unwrap();
    let stop = AtomicBool::new(false);
    let llm = EchoLlm;
    std::thread::scope(|s| {
        s.spawn(|| server.serve(&kb, Some(&llm), &stop).unwrap());

        let mut c = Client::connect(addr).unwrap();
        assert!(c.server.starts_with("mvdb "));
        assert_eq!(c.call(&Request::Ping).unwrap(), Response::Pong);

        match c
            .call(&Request::Sql(
                "SELECT title FROM documents WHERE kind = 'text'".into(),
            ))
            .unwrap()
        {
            Response::Rows { columns, rows } => {
                assert_eq!(columns, vec!["title"]);
                assert_eq!(rows, vec![vec![Value::Text("bm25".into())]]);
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(
            c.call(&Request::Sql("CREATE TABLE t (a INT)".into()))
                .unwrap(),
            Response::Affected(0)
        );
        assert_eq!(
            c.call(&Request::Sql("INSERT INTO t VALUES (1), (2)".into()))
                .unwrap(),
            Response::Affected(2)
        );
        match c.call(&Request::Sql("SELEC nope".into())) {
            Err(Error::Remote { code, .. }) => assert_eq!(code, code::SQL),
            other => panic!("{other:?}"),
        }
        // The connection still works after an error.
        match c
            .call(&Request::Search {
                query: "torn write checksum".into(),
                k: 2,
            })
            .unwrap()
        {
            Response::Hits(h) => {
                assert_eq!(h.len(), 2);
                assert!(h[0].path.ends_with("wal.md"));
            }
            other => panic!("{other:?}"),
        }
        match c
            .call(&Request::Ask {
                question: "what is efConstruction?".into(),
                k: 2,
            })
            .unwrap()
        {
            Response::Answer { text, sources } => {
                assert!(text.starts_with("answer from"));
                assert!(sources[0].path.ends_with("hnsw.md"));
            }
            other => panic!("{other:?}"),
        }
        match c.call(&Request::Stats).unwrap() {
            Response::Stats {
                documents,
                embedder,
                ..
            } => {
                assert_eq!(documents, 4);
                assert_eq!(embedder, "hash-64");
            }
            other => panic!("{other:?}"),
        }
        match c.call(&Request::Hello {
            version: 99,
            client: "x".into(),
        }) {
            Err(Error::Remote { code, .. }) => assert_eq!(code, code::VERSION),
            other => panic!("{other:?}"),
        }

        // Concurrent clients.
        std::thread::scope(|s2| {
            for i in 0..8 {
                s2.spawn(move || {
                    let mut c = Client::connect(addr).unwrap();
                    for _ in 0..20 {
                        let q = if i % 2 == 0 {
                            "page split"
                        } else {
                            "recall ef"
                        };
                        match c
                            .call(&Request::Search {
                                query: q.into(),
                                k: 3,
                            })
                            .unwrap()
                        {
                            Response::Hits(h) => assert_eq!(h.len(), 3),
                            other => panic!("{other:?}"),
                        }
                    }
                });
            }
        });

        // A malformed frame gets an error reply, then the server hangs up.
        let mut raw = TcpStream::connect(addr).unwrap();
        raw.write_all(&[0, 0, 0, 1, 0x7f]).unwrap();
        let (op, p) = read_frame(&mut raw).unwrap().unwrap();
        assert!(matches!(
            Response::decode(op, &p).unwrap(),
            Response::Error {
                code: code::BAD_REQUEST,
                ..
            }
        ));
        assert!(read_frame(&mut raw).unwrap().is_none());

        drop(c);
        stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(addr);
    });
}

#[test]
fn ask_without_llm_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(dir.path().join("kb.mvdb")).unwrap();
    let kb = Kb::open(&db, None).unwrap();
    let r = mvdb_cli::server::respond(
        Request::Ask {
            question: "q".into(),
            k: 1,
        },
        &kb,
        None,
    );
    assert!(matches!(
        r,
        Response::Error {
            code: code::NO_LLM,
            ..
        }
    ));
}
