use std::time::Duration;

use serde::Deserialize;

use crate::error::GatewayError;

#[derive(Debug, Clone, Deserialize)]
pub struct TargetInfo {
    pub id: String,
    #[serde(default)]
    pub url: String,
    #[serde(default, rename = "webSocketDebuggerUrl")]
    pub ws_url: Option<String>,
    #[serde(default, rename = "type")]
    pub kind: String,
}

pub struct BrowserHttp {
    base_url: String,
    client: reqwest::Client,
}

impl BrowserHttp {
    pub fn new(cdp_url: &str) -> Result<Self, GatewayError> {
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .map_err(|e| GatewayError::upstream(format!("HTTP client init failed: {}", e)))?;
        Ok(Self { base_url: cdp_url.trim_end_matches('/').to_string(), client })
    }

    pub async fn version_ok(&self) -> bool {
        match tokio::time::timeout(
            Duration::from_secs(2),
            self.client.get(format!("{}/json/version", self.base_url)).send(),
        )
        .await
        {
            Ok(Ok(resp)) => resp.status().is_success(),
            _ => false,
        }
    }

    pub async fn list_pages(&self) -> Result<Vec<TargetInfo>, GatewayError> {
        let resp = self
            .client
            .get(format!("{}/json/list", self.base_url))
            .send()
            .await
            .map_err(|e| GatewayError::upstream(format!("cannot reach CDP endpoint: {}", e)))?;
        if !resp.status().is_success() {
            return Err(GatewayError::upstream(format!("CDP /json/list returned HTTP {}", resp.status())));
        }
        let all: Vec<TargetInfo> = resp
            .json()
            .await
            .map_err(|e| GatewayError::upstream(format!("CDP /json/list invalid JSON: {}", e)))?;
        Ok(all.into_iter().filter(|t| t.kind == "page").collect())
    }

    pub async fn create_page(&self, initial_url: &str) -> Result<TargetInfo, GatewayError> {
        let encoded: String = initial_url
            .as_bytes()
            .iter()
            .map(|b| {
                if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b':' | b'/') {
                    (*b as char).to_string()
                } else {
                    format!("%{:02X}", b)
                }
            })
            .collect();
        let url = format!("{}/json/new?{}", self.base_url, encoded);
        let mut resp = self
            .client
            .put(&url)
            .send()
            .await
            .map_err(|e| GatewayError::upstream(format!("CDP /json/new failed: {}", e)))?;
        if resp.status() == reqwest::StatusCode::METHOD_NOT_ALLOWED {
            resp = self
                .client
                .get(&url)
                .send()
                .await
                .map_err(|e| GatewayError::upstream(format!("CDP /json/new GET fallback failed: {}", e)))?;
        }
        if !resp.status().is_success() {
            return Err(GatewayError::upstream(format!("CDP /json/new returned HTTP {}", resp.status())));
        }
        let info: TargetInfo = resp
            .json()
            .await
            .map_err(|e| GatewayError::upstream(format!("CDP /json/new invalid JSON: {}", e)))?;
        Ok(info)
    }

    pub async fn close_target(&self, target_id: &str) {
        let fut = self.client.get(format!("{}/json/close/{}", self.base_url, target_id)).send();
        let _ = tokio::time::timeout(Duration::from_secs(3), fut).await;
    }
}
