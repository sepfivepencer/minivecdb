//! Tiny JSON-over-HTTP helper shared by the embedders and LLM clients.

use std::time::Duration;

use serde_json::Value;

use crate::{Error, Result};

/// POST `body` as JSON and parse the JSON reply. Non-2xx replies become
/// [`Error::Http`] with the server's message, so a wrong model name or a
/// missing key is reported clearly.
pub fn post_json(url: &str, headers: &[(&str, String)], body: &Value) -> Result<Value> {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(10))
        .timeout(Duration::from_secs(600))
        .build();
    let mut req = agent.post(url);
    for (k, v) in headers {
        req = req.set(k, v);
    }
    match req.send_json(body) {
        Ok(resp) => resp
            .into_json::<Value>()
            .map_err(|e| Error::Http(format!("{url}: bad JSON reply: {e}"))),
        Err(ureq::Error::Status(code, resp)) => {
            let text = resp.into_string().unwrap_or_default();
            let msg = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|v| {
                    v.pointer("/error/message")
                        .or_else(|| v.get("error"))
                        .map(|m| m.as_str().map_or_else(|| m.to_string(), str::to_string))
                })
                .unwrap_or(text);
            Err(Error::Http(format!("{url}: HTTP {code}: {msg}")))
        }
        Err(e) => Err(Error::Http(format!("{url}: {e}"))),
    }
}

/// `OLLAMA_HOST` may be `host:port` without a scheme.
pub fn ollama_base() -> String {
    let host = std::env::var("OLLAMA_HOST").unwrap_or_else(|_| "http://localhost:11434".into());
    let host = if host.starts_with("http://") || host.starts_with("https://") {
        host
    } else {
        format!("http://{host}")
    };
    host.trim_end_matches('/').to_string()
}

/// Base URL for OpenAI-compatible servers (OpenAI, llama.cpp server,
/// vLLM, LM Studio...).
pub fn openai_base() -> String {
    std::env::var("OPENAI_BASE_URL")
        .unwrap_or_else(|_| "https://api.openai.com/v1".into())
        .trim_end_matches('/')
        .to_string()
}

/// `Authorization` header for OpenAI-compatible servers, if a key is set.
pub fn openai_auth() -> Vec<(&'static str, String)> {
    match std::env::var("OPENAI_API_KEY") {
        Ok(k) if !k.is_empty() => vec![("Authorization", format!("Bearer {k}"))],
        _ => Vec::new(),
    }
}
