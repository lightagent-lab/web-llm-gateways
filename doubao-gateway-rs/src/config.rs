use std::time::Duration;
use url::Url;

#[derive(Clone, Debug)]
pub struct Config {
    pub host: String,
    pub port: u16,
    pub cdp_url: String,
    pub model_id: String,
    pub model_strict: bool,
    pub model_aliases: Vec<String>,
    pub request_timeout: Duration,
    pub submit_timeout: Duration,
    pub max_body_bytes: usize,
    pub start_url: String,
    pub gateway_key: Option<String>,
    pub max_concurrency: usize,
    pub queue_capacity: usize,
    pub queue_timeout: Duration,
    pub busy_mode: String,
    pub fresh_conversation: bool,
    pub target_host: String,
    pub target_host_suffix: String,
    pub rate_limit_backoff: Duration,
    pub min_submit_interval: Duration,
    pub debug_sse_dir: Option<String>,
    pub attachment_timeout: Duration,
    pub attachment_fetch_timeout: Duration,
    pub max_attachments: usize,
    pub max_attachment_bytes: usize,
    pub max_image_bytes: usize,
}

fn env_string(key: &str, default: &str) -> String {
    std::env::var(key).ok().filter(|s| !s.is_empty()).unwrap_or_else(|| default.to_string())
}

fn env_u64(key: &str, default: u64) -> u64 {
    std::env::var(key).ok().and_then(|s| s.parse::<u64>().ok()).unwrap_or(default)
}

fn env_usize(key: &str, default: usize) -> usize {
    std::env::var(key).ok().and_then(|s| s.parse::<usize>().ok()).unwrap_or(default)
}

fn env_bool(key: &str, default: bool) -> bool {
    std::env::var(key)
        .ok()
        .map(|v| {
            let t = v.trim().to_ascii_lowercase();
            !matches!(t.as_str(), "0" | "false" | "no" | "off" | "")
        })
        .unwrap_or(default)
}

impl Config {
    pub fn from_env() -> Self {
        let start_url = env_string("DOUBAO_START_URL", "https://www.doubao.com/");
        let host = Url::parse(&start_url)
            .ok()
            .and_then(|u| u.host_str().map(|s| s.to_string()))
            .unwrap_or_else(|| "doubao.com".to_string());
        let is_doubao = host == "doubao.com" || host.ends_with(".doubao.com");
        let suffix = if is_doubao { "doubao.com".to_string() } else { host.clone() };
        let gateway_key = std::env::var("GATEWAY_KEY").ok().filter(|s| !s.is_empty());
        Self {
            host: env_string("DOUBAO_GATEWAY_HOST", "0.0.0.0"),
            port: env_u64("DOUBAO_GATEWAY_PORT", 8787) as u16,
            cdp_url: env_string("DOUBAO_CDP_URL", "http://127.0.0.1:9222").trim_end_matches('/').to_string(),
            model_id: env_string("DOUBAO_MODEL_ID", "doubao-web"),
            model_strict: env_bool("DOUBAO_MODEL_STRICT", false),
            model_aliases: std::env::var("DOUBAO_MODEL_ALIASES")
                .ok()
                .map(|s| {
                    let mut out: Vec<String> = Vec::new();
                    for part in s.split(',').map(str::trim).filter(|p| !p.is_empty()) {
                        if !out.iter().any(|x| x == part) {
                            out.push(part.to_string());
                        }
                    }
                    out
                })
                .unwrap_or_default(),
            request_timeout: Duration::from_millis(env_u64("DOUBAO_REQUEST_TIMEOUT_MS", 180_000)),
            submit_timeout: Duration::from_millis(env_u64("DOUBAO_SUBMIT_TIMEOUT_MS", 15_000)),
            max_body_bytes: env_usize("DOUBAO_MAX_BODY_BYTES", 64 * 1024 * 1024),
            start_url,
            gateway_key,
            max_concurrency: env_usize("DOUBAO_MAX_CONCURRENCY", 2).max(1),
            queue_capacity: env_usize("DOUBAO_QUEUE_CAPACITY", 32),
            queue_timeout: Duration::from_secs(env_u64("DOUBAO_QUEUE_TIMEOUT_SECS", 180)),
            busy_mode: env_string("DOUBAO_BUSY_MODE", "queue"),
            fresh_conversation: std::env::var("DOUBAO_FRESH_CONVERSATION").map(|v| v != "0" && v != "false").unwrap_or(true),
            target_host: host,
            target_host_suffix: suffix,
            rate_limit_backoff: Duration::from_millis(env_u64("DOUBAO_RATE_LIMIT_BACKOFF_MS", 30_000)),
            min_submit_interval: Duration::from_millis(env_u64("DOUBAO_MIN_SUBMIT_INTERVAL_MS", 1_800)),
            debug_sse_dir: std::env::var("DOUBAO_DEBUG_SSE_DIR").ok().filter(|s| !s.trim().is_empty()),
            attachment_timeout: Duration::from_millis(env_u64("DOUBAO_ATTACHMENT_TIMEOUT_MS", 90_000)),
            attachment_fetch_timeout: Duration::from_millis(env_u64("DOUBAO_ATTACHMENT_FETCH_TIMEOUT_MS", 30_000)),
            max_attachments: env_usize("DOUBAO_MAX_ATTACHMENTS", 10),
            max_attachment_bytes: env_usize("DOUBAO_MAX_ATTACHMENT_BYTES", 100 * 1024 * 1024),
            max_image_bytes: env_usize("DOUBAO_MAX_IMAGE_BYTES", 20 * 1024 * 1024),
        }
    }

    pub fn host_matches(&self, candidate: &str) -> bool {
        if self.target_host_suffix == "doubao.com" {
            candidate == "doubao.com" || candidate.ends_with(".doubao.com")
        } else {
            candidate == self.target_host_suffix
        }
    }

    pub fn is_doubao_page_url(&self, raw: &str) -> bool {
        Url::parse(raw)
            .ok()
            .and_then(|u| u.host_str().map(|h| self.host_matches(h)))
            .unwrap_or(false)
    }

    pub fn is_chat_completion_url(&self, raw: &str) -> bool {
        Url::parse(raw)
            .ok()
            .map(|u| {
                u.host_str().map(|h| self.host_matches(h)).unwrap_or(false)
                    && u.path().ends_with("/chat/completion")
            })
            .unwrap_or(false)
    }

    pub fn allowed_models(&self) -> Vec<String> {
        let mut out = vec![self.model_id.clone()];
        for alias in &self.model_aliases {
            if !out.iter().any(|m| m == alias) {
                out.push(alias.clone());
            }
        }
        out
    }

    pub fn model_allowed(&self, candidate: &str) -> bool {
        !self.model_strict || self.allowed_models().iter().any(|m| m == candidate)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_matching_rules() {
        let cfg = Config {
            host: "0.0.0.0".into(),
            port: 8787,
            cdp_url: "http://127.0.0.1:9222".into(),
            model_id: "doubao-web".into(),
            model_strict: false,
            model_aliases: vec!["gpt-4o-mini".into()],
            request_timeout: Duration::from_secs(180),
            submit_timeout: Duration::from_secs(15),
            max_body_bytes: 2_000_000,
            start_url: "https://www.doubao.com/".into(),
            gateway_key: None,
            max_concurrency: 2,
            queue_capacity: 32,
            queue_timeout: Duration::from_secs(180),
            busy_mode: "queue".into(),
            fresh_conversation: true,
            target_host: "www.doubao.com".into(),
            target_host_suffix: "doubao.com".into(),
            rate_limit_backoff: Duration::from_secs(30),
            min_submit_interval: Duration::from_millis(1800),
            debug_sse_dir: None,
            attachment_timeout: Duration::from_secs(90),
            attachment_fetch_timeout: Duration::from_secs(30),
            max_attachments: 10,
            max_attachment_bytes: 100 * 1024 * 1024,
            max_image_bytes: 20 * 1024 * 1024,
        };
        assert!(cfg.is_chat_completion_url("https://www.doubao.com/chat/completion?a_bogus=xyz"));
        assert!(cfg.is_chat_completion_url("https://doubao.com/samantha/chat/completion"));
        assert!(!cfg.is_chat_completion_url("https://evil-doubao.com/chat/completion"));
        assert!(!cfg.is_chat_completion_url("https://doubao.com/im/chain/single"));
        assert!(cfg.is_doubao_page_url("https://www.doubao.com/chat/123"));
        assert!(!cfg.is_doubao_page_url("about:blank"));
        assert!(cfg.model_allowed("any-model"));
        assert!(cfg.model_allowed("gpt-4o-mini"));
        assert_eq!(cfg.allowed_models(), vec!["doubao-web".to_string(), "gpt-4o-mini".to_string()]);
    }
}
