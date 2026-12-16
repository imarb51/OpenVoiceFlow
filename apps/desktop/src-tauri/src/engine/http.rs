//! One shared HTTP client for every AI request (docs/SPEED_ARCHITECTURE.md §3.7).
//!
//! A new `reqwest::Client` per call meant a new TCP + TLS handshake for every
//! model decision (0.1–0.3 s each). The shared client keeps connections alive
//! in its pool, and `preconnect` opens one while the user is still talking.
use crate::ai_config::{self, AiProvider};
use std::{sync::OnceLock, time::Duration};

static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();

/// The process-wide client. Timeouts are set per request.
pub fn client() -> &'static reqwest::Client {
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .pool_idle_timeout(Duration::from_secs(90))
            .pool_max_idle_per_host(4)
            .tcp_keepalive(Duration::from_secs(30))
            .tcp_nodelay(true)
            .build()
            .unwrap_or_else(|e| {
                log::error!("could not build shared HTTP client, using defaults: {e}");
                reqwest::Client::new()
            })
    })
}

/// Origin of the provider's API, used to warm a pooled connection.
pub fn origin(provider: AiProvider) -> Option<String> {
    Some(match provider {
        AiProvider::Jev => "https://api.typesafe.ai".into(),
        AiProvider::Ollama => ai_config::OLLAMA_BASE_URL.into(),
        AiProvider::OpenAi => "https://api.openai.com".into(),
        AiProvider::Gemini => "https://generativelanguage.googleapis.com".into(),
        AiProvider::Anthropic => "https://api.anthropic.com".into(),
        AiProvider::Xai => "https://api.x.ai".into(),
        AiProvider::Groq => "https://api.groq.com".into(),
        AiProvider::OpenRouter => "https://openrouter.ai".into(),
    })
}

/// Opens (or refreshes) a pooled connection to the provider without sending
/// any credentials, so the real request skips DNS, TCP and TLS setup.
/// Fire-and-forget; failures only mean the real request connects itself.
pub fn preconnect(provider: AiProvider) {
    if provider == AiProvider::Ollama {
        return; // local; nothing to warm
    }
    let Some(url) = origin(provider) else { return };
    tauri::async_runtime::spawn(async move {
        let started = std::time::Instant::now();
        match client()
            .head(&url)
            .timeout(Duration::from_secs(5))
            .send()
            .await
        {
            Ok(r) => log::debug!(
                "pre-connected to {url} (HTTP {}) in {} ms",
                r.status().as_u16(),
                started.elapsed().as_millis()
            ),
            Err(e) => log::debug!("pre-connect to {url} failed: {e}"),
        }
    });
}

/// Request timeout per provider: local models can be slow on CPU.
pub fn timeout(provider: AiProvider) -> Duration {
    if provider == AiProvider::Ollama {
        Duration::from_secs(120)
    } else {
        Duration::from_secs(30)
    }
}

/// Adds the provider's authentication headers.
pub fn authorize(
    request: reqwest::RequestBuilder,
    provider: AiProvider,
    key: &str,
) -> reqwest::RequestBuilder {
    match provider {
        AiProvider::Anthropic => request
            .header("x-api-key", key)
            .header("anthropic-version", "2023-06-01"),
        AiProvider::Ollama => request,
        _ => request.bearer_auth(key),
    }
}
