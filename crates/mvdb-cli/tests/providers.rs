//! Embedder and LLM clients against a mock HTTP server, so request shapes
//! and reply parsing are tested without network access or API keys.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::thread::JoinHandle;

use mvdb_cli::embed::{self, Embedder, HashEmbedder, OllamaEmbedder, OpenAiEmbedder};
use mvdb_cli::llm::{self, Anthropic, Llm, Ollama, OpenAi};
use mvdb_cli::Error;
use serde_json::{json, Value};

struct Captured {
    request_line: String,
    headers: Vec<(String, String)>,
    body: Value,
}

impl Captured {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// Serve one request with `status` and `reply`, returning what was sent.
fn mock(status: u16, reply: Value) -> (String, JoinHandle<Captured>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let h = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut r = BufReader::new(stream.try_clone().unwrap());
        let mut request_line = String::new();
        r.read_line(&mut request_line).unwrap();
        let mut headers = Vec::new();
        loop {
            let mut l = String::new();
            r.read_line(&mut l).unwrap();
            let l = l.trim_end();
            if l.is_empty() {
                break;
            }
            let (k, v) = l.split_once(':').unwrap();
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
        let len: usize = headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
            .map(|(_, v)| v.parse().unwrap())
            .unwrap_or(0);
        let mut body = vec![0; len];
        r.read_exact(&mut body).unwrap();
        let text = reply.to_string();
        let mut w = stream;
        write!(
            w,
            "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
            text.len()
        )
        .unwrap();
        Captured {
            request_line: request_line.trim_end().to_string(),
            headers,
            body: serde_json::from_slice(&body).unwrap_or(Value::Null),
        }
    });
    (base, h)
}

#[test]
fn hash_embedder_is_deterministic_and_lexical() {
    let e = HashEmbedder::new(256);
    let a = e.embed_one("write-ahead log checksum");
    assert_eq!(a, e.embed_one("write-ahead log checksum"));
    assert_eq!(a.len(), 256);
    let norm: f32 = a.iter().map(|x| x * x).sum::<f32>().sqrt();
    assert!((norm - 1.0).abs() < 1e-4);
    let dot = |x: &[f32], y: &[f32]| x.iter().zip(y).map(|(a, b)| a * b).sum::<f32>();
    let near = e.embed_one("checksums in the write ahead log");
    let far = e.embed_one("giraffes eat acacia leaves");
    assert!(dot(&a, &near) > dot(&a, &far) + 0.2);
    // Typos still overlap through character trigrams.
    assert!(dot(&e.embed_one("checksum"), &e.embed_one("chekcsum")) > 0.2);
}

#[test]
fn specs_parse() {
    assert_eq!(
        embed::from_spec("hash").unwrap().unwrap().name(),
        "hash-256"
    );
    assert_eq!(
        embed::from_spec("hash:64").unwrap().unwrap().name(),
        "hash-64"
    );
    assert!(embed::from_spec("none").unwrap().is_none());
    assert!(embed::from_spec("ollama").is_err());
    assert!(embed::from_spec("hash:3").is_err());
    assert!(embed::from_spec("bert").is_err());
    assert!(llm::from_spec("none").unwrap().is_none());
    assert_eq!(
        llm::from_spec("ollama:llama3.2").unwrap().unwrap().name(),
        "ollama:llama3.2"
    );
    assert!(llm::from_spec("openai").is_err());
    assert!(llm::from_spec("gpt").is_err());
}

#[test]
fn ollama_embed() {
    let (base, h) = mock(
        200,
        json!({"model": "m", "embeddings": [[0.1, 0.2], [0.3, 0.4]]}),
    );
    let e = OllamaEmbedder {
        base,
        model: "nomic-embed-text".into(),
    };
    let v = e.embed(&["a", "b"]).unwrap();
    assert_eq!(v, vec![vec![0.1, 0.2], vec![0.3, 0.4]]);
    let c = h.join().unwrap();
    assert_eq!(c.request_line, "POST /api/embed HTTP/1.1");
    assert_eq!(
        c.body,
        json!({"model": "nomic-embed-text", "input": ["a", "b"]})
    );
}

#[test]
fn openai_embed_sorts_by_index_and_sends_key() {
    let (base, h) = mock(
        200,
        json!({"data": [{"index": 1, "embedding": [2.0]}, {"index": 0, "embedding": [1.0]}]}),
    );
    let e = OpenAiEmbedder {
        base: format!("{base}/v1"),
        model: "text-embedding-3-small".into(),
        headers: vec![("Authorization", "Bearer sk-test".into())],
    };
    assert_eq!(e.embed(&["x", "y"]).unwrap(), vec![vec![1.0], vec![2.0]]);
    let c = h.join().unwrap();
    assert_eq!(c.request_line, "POST /v1/embeddings HTTP/1.1");
    assert_eq!(c.header("authorization"), Some("Bearer sk-test"));
}

#[test]
fn embed_count_mismatch_is_an_error() {
    let (base, h) = mock(200, json!({"embeddings": [[1.0]]}));
    let e = OllamaEmbedder {
        base,
        model: "m".into(),
    };
    assert!(matches!(e.embed(&["a", "b"]), Err(Error::Http(_))));
    h.join().unwrap();
}

#[test]
fn http_errors_carry_the_server_message() {
    let (base, h) = mock(
        404,
        json!({"error": "model \"nope\" not found, try pulling it first"}),
    );
    let e = OllamaEmbedder {
        base,
        model: "nope".into(),
    };
    let err = e.embed(&["a"]).unwrap_err().to_string();
    assert!(
        err.contains("404") && err.contains("try pulling it first"),
        "{err}"
    );
    h.join().unwrap();
}

#[test]
fn ollama_chat() {
    let (base, h) = mock(
        200,
        json!({"message": {"role": "assistant", "content": "hi [1]"}, "done": true}),
    );
    let m = Ollama {
        base,
        model: "llama3.2".into(),
    };
    assert_eq!(m.complete("sys", "user").unwrap(), "hi [1]");
    let c = h.join().unwrap();
    assert_eq!(c.request_line, "POST /api/chat HTTP/1.1");
    assert_eq!(c.body["stream"], json!(false));
    assert_eq!(
        c.body["messages"][0],
        json!({"role": "system", "content": "sys"})
    );
    assert_eq!(
        c.body["messages"][1],
        json!({"role": "user", "content": "user"})
    );
}

#[test]
fn openai_chat() {
    let (base, h) = mock(
        200,
        json!({"choices": [{"message": {"role": "assistant", "content": "ok"}}]}),
    );
    let m = OpenAi {
        base,
        model: "local".into(),
        headers: vec![],
    };
    assert_eq!(m.complete("s", "u").unwrap(), "ok");
    let c = h.join().unwrap();
    assert_eq!(c.request_line, "POST /chat/completions HTTP/1.1");
    assert_eq!(c.body["model"], json!("local"));
}

fn claude(base: String) -> Anthropic {
    Anthropic {
        base,
        model: "claude-opus-5-5".into(),
        auth: ("x-api-key", "test-key".into()),
        max_tokens: 16_000,
    }
}

#[test]
fn anthropic_messages_request_and_reply() {
    let (base, h) = mock(
        200,
        json!({
            "type": "message",
            "role": "assistant",
            "stop_reason": "end_turn",
            "content": [
                {"type": "thinking", "thinking": "", "signature": "abc"},
                {"type": "text", "text": "Recovery is redo-only "},
                {"type": "text", "text": "[1]."}
            ]
        }),
    );
    let m = claude(base);
    assert_eq!(
        m.complete("sys", "question").unwrap(),
        "Recovery is redo-only [1]."
    );
    let c = h.join().unwrap();
    assert_eq!(c.request_line, "POST /v1/messages HTTP/1.1");
    assert_eq!(c.header("x-api-key"), Some("test-key"));
    assert_eq!(c.header("anthropic-version"), Some("2023-06-01"));
    assert_eq!(
        c.header("anthropic-beta"),
        Some("server-side-fallback-2026-07-01")
    );
    assert_eq!(c.body["model"], json!("claude-opus-5-5"));
    assert_eq!(c.body["system"], json!("sys"));
    assert_eq!(c.body["thinking"], json!({"type": "adaptive"}));
    assert_eq!(c.body["fallbacks"], json!("default"));
    assert_eq!(
        c.body["messages"],
        json!([{"role": "user", "content": "question"}])
    );
    assert!(c.body.get("temperature").is_none());
}

#[test]
fn anthropic_refusal_is_an_error() {
    let (base, h) = mock(200, json!({"stop_reason": "refusal", "content": []}));
    let err = claude(base).complete("s", "u").unwrap_err().to_string();
    assert!(err.contains("declined"), "{err}");
    h.join().unwrap();
}

#[test]
fn anthropic_api_error_message() {
    let (base, h) = mock(
        401,
        json!({"type": "error", "error": {"type": "authentication_error", "message": "invalid x-api-key"}}),
    );
    let err = claude(base).complete("s", "u").unwrap_err().to_string();
    assert!(
        err.contains("401") && err.contains("invalid x-api-key"),
        "{err}"
    );
    h.join().unwrap();
}

#[test]
fn older_claude_models_get_no_fallback_fields() {
    let mut m = claude("http://unused".into());
    m.model = "claude-haiku-4-5".into();
    let body = m.request_body("s", "u");
    assert!(body.get("fallbacks").is_none());
}

#[cfg(unix)]
#[test]
fn command_embedder() {
    let e = embed::from_spec(r#"cmd:cat > /dev/null; echo '{"embeddings": [[1, 0], [0, 1]]}'"#)
        .unwrap()
        .unwrap();
    assert_eq!(
        e.embed(&["a", "b"]).unwrap(),
        vec![vec![1.0, 0.0], vec![0.0, 1.0]]
    );
    let bare = embed::from_spec("cmd:cat > /dev/null; echo '[[0.5]]'")
        .unwrap()
        .unwrap();
    assert_eq!(bare.embed(&["a"]).unwrap(), vec![vec![0.5]]);
    let failing = embed::from_spec("cmd:exit 3").unwrap().unwrap();
    assert!(failing.embed(&["a"]).is_err());
}
