//! Language models that write the final answer from retrieved passages.
//!
//! Pick one with `--llm` or `MVDB_LLM`:
//!
//! | spec | where it runs |
//! |---|---|
//! | `none` (default) | no model: `ask` prints the retrieved passages and the prompt it would send |
//! | `ollama:<model>` | local Ollama (`OLLAMA_HOST`), e.g. `ollama:llama3.2`. Fully private. |
//! | `openai:<model>` | any OpenAI-compatible `/chat/completions` server (`OPENAI_BASE_URL`, `OPENAI_API_KEY`) |
//! | `anthropic` / `anthropic:<model>` | the Anthropic Messages API (`ANTHROPIC_API_KEY`), default model `claude-opus-5-5` |
//!
//! Only the question and the retrieved passages are sent, never the
//! whole knowledge base. With a remote provider those passages do leave
//! your machine, so use Ollama for notes that must stay local.

use serde_json::{json, Value};

use crate::http::{ollama_base, openai_auth, openai_base, post_json};
use crate::{Error, Result};

/// Default Anthropic model.
pub const DEFAULT_ANTHROPIC_MODEL: &str = "claude-opus-5-5";

/// A chat model.
pub trait Llm: Send + Sync {
    /// Name for display, like `ollama:llama3.2`.
    fn name(&self) -> String;
    /// One system prompt + one user message → the reply text.
    fn complete(&self, system: &str, user: &str) -> Result<String>;
}

/// Build a model client from a spec. `none` gives `Ok(None)`.
pub fn from_spec(spec: &str) -> Result<Option<Box<dyn Llm>>> {
    let (kind, arg) = spec.split_once(':').unwrap_or((spec, ""));
    let model = |default: Option<&str>| -> Result<String> {
        match (arg, default) {
            ("", Some(d)) => Ok(d.to_string()),
            ("", None) => Err(Error::Config(format!(
                "LLM `{kind}` needs a model, like `{kind}:<model>`"
            ))),
            (m, _) => Ok(m.to_string()),
        }
    };
    Ok(Some(match kind {
        "none" | "" => return Ok(None),
        "ollama" => Box::new(Ollama {
            base: ollama_base(),
            model: model(None)?,
        }),
        "openai" => Box::new(OpenAi {
            base: openai_base(),
            model: model(None)?,
            headers: openai_auth(),
        }),
        "anthropic" => Box::new(Anthropic::from_env(model(Some(DEFAULT_ANTHROPIC_MODEL))?)?),
        _ => {
            return Err(Error::Config(format!(
                "unknown LLM `{spec}` (use none, ollama:<model>, openai:<model> or anthropic[:<model>])"
            )))
        }
    }))
}

/// Ollama chat (`POST /api/chat`).
#[derive(Debug, Clone)]
pub struct Ollama {
    /// Base URL.
    pub base: String,
    /// Model name.
    pub model: String,
}

impl Llm for Ollama {
    fn name(&self) -> String {
        format!("ollama:{}", self.model)
    }

    fn complete(&self, system: &str, user: &str) -> Result<String> {
        let url = format!("{}/api/chat", self.base);
        let body = json!({
            "model": self.model,
            "stream": false,
            "messages": [
                {"role": "system", "content": system},
                {"role": "user", "content": user},
            ],
        });
        let reply = post_json(&url, &[], &body)?;
        text_at(&reply, "/message/content", &url)
    }
}

/// OpenAI-compatible chat (`POST /chat/completions`).
#[derive(Debug, Clone)]
pub struct OpenAi {
    /// Base URL.
    pub base: String,
    /// Model name.
    pub model: String,
    /// Extra headers (authorization).
    pub headers: Vec<(&'static str, String)>,
}

impl Llm for OpenAi {
    fn name(&self) -> String {
        format!("openai:{}", self.model)
    }

    fn complete(&self, system: &str, user: &str) -> Result<String> {
        let url = format!("{}/chat/completions", self.base);
        let body = json!({
            "model": self.model,
            "messages": [
                {"role": "system", "content": system},
                {"role": "user", "content": user},
            ],
        });
        let reply = post_json(&url, &self.headers, &body)?;
        text_at(&reply, "/choices/0/message/content", &url)
    }
}

/// The Anthropic Messages API (`POST /v1/messages`), called
/// over plain HTTP because there is no official Rust SDK.
#[derive(Debug, Clone)]
pub struct Anthropic {
    /// Base URL, `https://api.anthropic.com` unless `ANTHROPIC_BASE_URL` is set.
    pub base: String,
    /// Model id.
    pub model: String,
    /// Auth header: `x-api-key` (API key) or `Authorization` (bearer token).
    pub auth: (&'static str, String),
    /// Maximum output tokens (thinking included).
    pub max_tokens: u32,
}

impl Anthropic {
    /// Read credentials from `ANTHROPIC_API_KEY` (or `ANTHROPIC_AUTH_TOKEN`).
    pub fn from_env(model: String) -> Result<Self> {
        let auth = match (
            std::env::var("ANTHROPIC_API_KEY"),
            std::env::var("ANTHROPIC_AUTH_TOKEN"),
        ) {
            (Ok(k), _) if !k.is_empty() => ("x-api-key", k),
            (_, Ok(t)) if !t.is_empty() => ("Authorization", format!("Bearer {t}")),
            _ => return Err(Error::Config(
                "set ANTHROPIC_API_KEY to use the Anthropic API (get a key at https://console.anthropic.com)"
                    .into(),
            )),
        };
        let base = std::env::var("ANTHROPIC_BASE_URL")
            .unwrap_or_else(|_| "https://api.anthropic.com".into())
            .trim_end_matches('/')
            .to_string();
        Ok(Self {
            base,
            model,
            auth,
            max_tokens: 16_000,
        })
    }

    /// Models that accept server-side fallback on refusals.
    fn supports_fallbacks(&self) -> bool {
        [
            "claude-fable-5-2",
            "claude-fable-5-1",
            "claude-opus-5-5",
            "claude-opus-5",
            "claude-sonnet-5-5",
        ]
        .contains(&self.model.as_str())
    }

    /// The request body (public for tests).
    pub fn request_body(&self, system: &str, user: &str) -> Value {
        let mut body = json!({
            "model": self.model,
            "max_tokens": self.max_tokens,
            "system": system,
            "messages": [{"role": "user", "content": user}],
            "thinking": {"type": "adaptive"},
        });
        if self.supports_fallbacks() {
            body["fallbacks"] = json!("default");
        }
        body
    }
}

impl Llm for Anthropic {
    fn name(&self) -> String {
        format!("anthropic:{}", self.model)
    }

    fn complete(&self, system: &str, user: &str) -> Result<String> {
        let url = format!("{}/v1/messages", self.base);
        let mut headers = vec![
            (self.auth.0, self.auth.1.clone()),
            ("anthropic-version", "2023-06-01".to_string()),
        ];
        if self.supports_fallbacks() {
            headers.push(("anthropic-beta", "server-side-fallback-2026-07-01".into()));
        }
        let reply = post_json(&url, &headers, &self.request_body(system, user))?;
        match reply.get("stop_reason").and_then(Value::as_str) {
            Some("refusal") => {
                return Err(Error::Http(format!(
                    "{} declined to answer this request",
                    self.model
                )))
            }
            Some("max_tokens") => {
                eprintln!("warning: answer was cut off at max_tokens");
            }
            _ => {}
        }
        // Thinking blocks come first; the answer is in the text blocks.
        let text: String = reply
            .get("content")
            .and_then(Value::as_array)
            .map(|blocks| {
                blocks
                    .iter()
                    .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
                    .filter_map(|b| b.get("text").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join("")
            })
            .unwrap_or_default();
        if text.is_empty() {
            return Err(Error::Http(format!("{url}: reply has no text")));
        }
        Ok(text)
    }
}

fn text_at(v: &Value, pointer: &str, url: &str) -> Result<String> {
    v.pointer(pointer)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| Error::Http(format!("{url}: reply has no `{pointer}`")))
}
