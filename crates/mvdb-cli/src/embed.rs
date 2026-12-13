//! Embedders turn text into vectors for the HNSW index.
//!
//! Pick one with a spec string (`--embedder` or `MVDB_EMBEDDER`):
//!
//! | spec | what it is |
//! |---|---|
//! | `hash` / `hash:<dim>` | built-in, offline, deterministic. Hashes words and character trigrams into a fixed-size vector. It measures *lexical* overlap (it handles typos and word parts) but it does **not** know that "car" and "automobile" are related. Good for tests and for trying the tool with no model installed. |
//! | `ollama:<model>` | a local model served by Ollama, e.g. `ollama:nomic-embed-text`. Private: nothing leaves your machine. |
//! | `openai:<model>` | any OpenAI-compatible `/embeddings` endpoint (`OPENAI_BASE_URL`, `OPENAI_API_KEY`), e.g. llama.cpp server, vLLM, LM Studio. |
//! | `cmd:<command>` | runs a program of yours: it gets `{"texts": [...]}` on stdin and prints `{"embeddings": [[...], ...]}` (or a bare array). Plug in your own model this way. |
//! | `none` | no vectors: keyword (BM25) search only. |
//!
//! A knowledge base remembers which embedder built it, because vectors
//! from different models live in different spaces and cannot be compared.

use std::io::Write;
use std::process::{Command, Stdio};

use serde_json::{json, Value};

use crate::http::{ollama_base, openai_auth, openai_base, post_json};
use crate::{Error, Result};

/// Something that turns text into vectors.
pub trait Embedder: Send + Sync {
    /// Stable name stored in the knowledge base, like `hash-256` or
    /// `ollama:nomic-embed-text`.
    fn name(&self) -> String;
    /// Embed a batch of texts (one vector per text, all the same length).
    fn embed(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>>;
}

/// Build an embedder from a spec string. `none` gives `Ok(None)`.
pub fn from_spec(spec: &str) -> Result<Option<Box<dyn Embedder>>> {
    let (kind, arg) = spec.split_once(':').unwrap_or((spec, ""));
    let need = |what: &str| -> Result<String> {
        if arg.is_empty() {
            Err(Error::Config(format!(
                "embedder `{kind}` needs a {what}, like `{kind}:<{what}>`"
            )))
        } else {
            Ok(arg.to_string())
        }
    };
    Ok(Some(match kind {
        "none" => return Ok(None),
        "hash" => {
            let dim = if arg.is_empty() {
                HashEmbedder::DEFAULT_DIM
            } else {
                arg.parse()
                    .ok()
                    .filter(|d| (16..=4096).contains(d))
                    .ok_or_else(|| Error::Config(format!("bad hash dimension `{arg}` (16..=4096)")))?
            };
            Box::new(HashEmbedder::new(dim))
        }
        "ollama" => Box::new(OllamaEmbedder {
            base: ollama_base(),
            model: need("model")?,
        }),
        "openai" => Box::new(OpenAiEmbedder {
            base: openai_base(),
            model: need("model")?,
            headers: openai_auth(),
        }),
        "cmd" => Box::new(CommandEmbedder {
            command: need("command")?,
        }),
        _ => {
            return Err(Error::Config(format!(
                "unknown embedder `{spec}` (use hash, ollama:<model>, openai:<model>, cmd:<command> or none)"
            )))
        }
    }))
}

/// Offline feature-hashing embedder (see the module docs for what it can
/// and cannot do).
#[derive(Debug, Clone)]
pub struct HashEmbedder {
    dim: usize,
}

impl HashEmbedder {
    /// Default number of dimensions.
    pub const DEFAULT_DIM: usize = 256;

    /// New embedder producing `dim`-dimensional unit vectors.
    pub fn new(dim: usize) -> Self {
        Self { dim }
    }

    /// Embed one text.
    pub fn embed_one(&self, text: &str) -> Vec<f32> {
        let mut v = vec![0f32; self.dim];
        let mut add = |feature: &[u8], weight: f32| {
            let h = fnv1a(feature);
            let idx = (h % self.dim as u64) as usize;
            let sign = if h >> 63 == 1 { -1.0 } else { 1.0 };
            v[idx] += sign * weight;
        };
        for word in mvdb_search::tokenize(text) {
            add(word.as_bytes(), 1.0);
            let padded: Vec<char> = format!(" {word} ").chars().collect();
            for w in padded.windows(3) {
                let tri: String = w.iter().collect();
                add(tri.as_bytes(), 0.5);
            }
        }
        mvdb_search::hnsw::normalize(&v)
    }
}

impl Embedder for HashEmbedder {
    fn name(&self) -> String {
        format!("hash-{}", self.dim)
    }

    fn embed(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>> {
        Ok(texts.iter().map(|t| self.embed_one(t)).collect())
    }
}

/// 64-bit FNV-1a.
pub fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// Embeddings from a local Ollama server (`POST /api/embed`).
#[derive(Debug, Clone)]
pub struct OllamaEmbedder {
    /// Base URL, like `http://localhost:11434`.
    pub base: String,
    /// Model name, like `nomic-embed-text`.
    pub model: String,
}

impl Embedder for OllamaEmbedder {
    fn name(&self) -> String {
        format!("ollama:{}", self.model)
    }

    fn embed(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>> {
        let url = format!("{}/api/embed", self.base);
        let reply = post_json(&url, &[], &json!({"model": self.model, "input": texts}))?;
        parse_vectors(reply.get("embeddings"), texts.len(), &url)
    }
}

/// Embeddings from an OpenAI-compatible server (`POST /embeddings`).
#[derive(Debug, Clone)]
pub struct OpenAiEmbedder {
    /// Base URL, like `https://api.openai.com/v1`.
    pub base: String,
    /// Model name.
    pub model: String,
    /// Extra headers (authorization).
    pub headers: Vec<(&'static str, String)>,
}

impl Embedder for OpenAiEmbedder {
    fn name(&self) -> String {
        format!("openai:{}", self.model)
    }

    fn embed(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>> {
        let url = format!("{}/embeddings", self.base);
        let reply = post_json(
            &url,
            &self.headers,
            &json!({"model": self.model, "input": texts}),
        )?;
        let mut data: Vec<Value> = reply
            .get("data")
            .and_then(Value::as_array)
            .cloned()
            .ok_or_else(|| Error::Http(format!("{url}: reply has no `data` array")))?;
        data.sort_by_key(|d| d.get("index").and_then(Value::as_u64).unwrap_or(0));
        let vecs: Vec<Value> = data
            .into_iter()
            .map(|d| d.get("embedding").cloned().unwrap_or(Value::Null))
            .collect();
        parse_vectors(Some(&Value::Array(vecs)), texts.len(), &url)
    }
}

/// Embeddings from a user program (see the module docs).
#[derive(Debug, Clone)]
pub struct CommandEmbedder {
    /// Shell command line.
    pub command: String,
}

impl Embedder for CommandEmbedder {
    fn name(&self) -> String {
        format!("cmd:{}", self.command)
    }

    fn embed(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>> {
        let (shell, flag) = if cfg!(windows) {
            ("cmd", "/C")
        } else {
            ("sh", "-c")
        };
        let mut child = Command::new(shell)
            .arg(flag)
            .arg(&self.command)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()?;
        let input = json!({ "texts": texts }).to_string();
        {
            let mut stdin = child.stdin.take().expect("piped stdin");
            // A program that does not read its input closes the pipe
            // early; that is fine as long as it prints vectors.
            if let Err(e) = stdin.write_all(input.as_bytes()) {
                if e.kind() != std::io::ErrorKind::BrokenPipe {
                    return Err(e.into());
                }
            }
        }
        let out = child.wait_with_output()?;
        if !out.status.success() {
            return Err(Error::Config(format!(
                "embedder command `{}` failed: {}",
                self.command, out.status
            )));
        }
        let v: Value = serde_json::from_slice(&out.stdout)
            .map_err(|e| Error::Config(format!("embedder command printed invalid JSON: {e}")))?;
        let arr = if v.is_array() {
            Some(&v)
        } else {
            v.get("embeddings")
        };
        parse_vectors(arr, texts.len(), &self.command)
    }
}

fn parse_vectors(v: Option<&Value>, expected: usize, from: &str) -> Result<Vec<Vec<f32>>> {
    let bad = |why: &str| Error::Http(format!("{from}: {why}"));
    let rows = v
        .and_then(Value::as_array)
        .ok_or_else(|| bad("reply has no embeddings array"))?;
    if rows.len() != expected {
        return Err(bad(&format!(
            "asked for {expected} embeddings, got {}",
            rows.len()
        )));
    }
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let nums = row
            .as_array()
            .ok_or_else(|| bad("embedding is not an array"))?;
        let v: Option<Vec<f32>> = nums.iter().map(|x| x.as_f64().map(|f| f as f32)).collect();
        let v = v.ok_or_else(|| bad("embedding has a non-number"))?;
        if v.is_empty() {
            return Err(bad("empty embedding"));
        }
        out.push(v);
    }
    if out.windows(2).any(|w| w[0].len() != w[1].len()) {
        return Err(bad("embeddings have different lengths"));
    }
    Ok(out)
}
