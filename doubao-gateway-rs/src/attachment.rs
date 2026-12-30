use std::path::PathBuf;
use std::time::Duration;

use base64::Engine;
use futures_util::StreamExt;
use serde_json::Value;

use crate::config::Config;
use crate::error::GatewayError;
use crate::ids;

const SUPPORTED_DOC_EXTS: &[&str] = &[
    "pdf", "txt", "csv", "docx", "doc", "xlsx", "xls", "pptx", "ppt", "md", "markdown", "mobi", "epub",
];
const SUPPORTED_IMAGE_EXTS: &[&str] = &["png", "jpeg", "jpg", "webp"];
const SUPPORTED_AUDIO_EXTS: &[&str] = &[
    "mp3", "wav", "m4a", "wma", "aac", "ogg", "amr", "flac", "aiff", "aif", "ac3",
];
const SUPPORTED_CODE_EXTS: &[&str] = &[
    "json", "yaml", "yml", "xml", "py", "java", "js", "ts", "jsx", "tsx", "c", "cpp", "cc", "cxx", "h",
    "hpp", "html", "css", "php", "rb", "pl", "sh", "bash", "swift", "kt", "kts", "go", "dart", "scala",
    "cs", "rs", "sql", "vue", "ini", "toml", "properties", "cfg", "conf", "log", "env", "bat", "ps1",
    "lua",
];

#[derive(Debug, Clone)]
pub enum AttachmentSource {
    Data(String),
    Url(String),
}

#[derive(Debug, Clone)]
pub struct AttachmentSpec {
    pub filename: String,
    pub mime: Option<String>,
    pub is_image: bool,
    pub source: AttachmentSource,
}

#[derive(Debug)]
pub struct PreparedUploads {
    dir: PathBuf,
    pub files: Vec<String>,
}

impl PreparedUploads {
    pub fn len(&self) -> usize {
        self.files.len()
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    pub async fn cleanup(&mut self) {
        if self.dir.as_os_str().is_empty() {
            return;
        }
        let dir = std::mem::take(&mut self.dir);
        let _ = tokio::fs::remove_dir_all(dir).await;
    }
}

impl Drop for PreparedUploads {
    fn drop(&mut self) {
        if !self.dir.as_os_str().is_empty() {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

fn mime_to_ext(mime: &str) -> Option<&'static str> {
    let m = mime.split(';').next().unwrap_or(mime).trim().to_ascii_lowercase();
    match m.as_str() {
        "image/png" => Some("png"),
        "image/jpeg" | "image/jpg" => Some("jpg"),
        "image/webp" => Some("webp"),
        "image/gif" => Some("gif"),
        "application/pdf" => Some("pdf"),
        "text/plain" | "text/x-python" | "application/x-python" => Some("txt"),
        "text/csv" => Some("csv"),
        "text/markdown" | "text/x-markdown" => Some("md"),
        "application/json" | "text/json" => Some("json"),
        "application/xml" | "text/xml" => Some("xml"),
        "application/msword" => Some("doc"),
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => Some("docx"),
        "application/vnd.ms-excel" => Some("xls"),
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => Some("xlsx"),
        "application/vnd.ms-powerpoint" => Some("ppt"),
        "application/vnd.openxmlformats-officedocument.presentationml.presentation" => Some("pptx"),
        "application/epub+zip" => Some("epub"),
        "application/x-mobipocket-ebook" => Some("mobi"),
        "audio/mpeg" | "audio/mp3" => Some("mp3"),
        "audio/wav" | "audio/x-wav" | "audio/wave" => Some("wav"),
        "audio/mp4" | "audio/x-m4a" | "audio/m4a" => Some("m4a"),
        "audio/ogg" => Some("ogg"),
        "audio/flac" | "audio/x-flac" => Some("flac"),
        "audio/aac" => Some("aac"),
        "text/html" => Some("html"),
        "text/css" => Some("css"),
        "text/javascript" | "application/javascript" => Some("js"),
        _ => None,
    }
}

fn ext_supported(ext: &str) -> bool {
    let e = ext.trim_start_matches('.').to_ascii_lowercase();
    SUPPORTED_DOC_EXTS.contains(&e.as_str())
        || SUPPORTED_IMAGE_EXTS.contains(&e.as_str())
        || SUPPORTED_AUDIO_EXTS.contains(&e.as_str())
        || SUPPORTED_CODE_EXTS.contains(&e.as_str())
}

fn is_image_ext(ext: &str) -> bool {
    SUPPORTED_IMAGE_EXTS.contains(&ext.trim_start_matches('.').to_ascii_lowercase().as_str())
}

fn sniff_magic_ext(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 8 && bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("png");
    }
    if bytes.len() >= 3 && bytes.starts_with(b"\xFF\xD8\xFF") {
        return Some("jpg");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("webp");
    }
    if bytes.len() >= 6 && (&bytes[0..6] == b"GIF87a" || &bytes[0..6] == b"GIF89a") {
        return Some("gif");
    }
    if bytes.len() >= 4 && bytes.starts_with(b"%PDF") {
        return Some("pdf");
    }
    None
}

fn filename_ext(filename: &str) -> Option<String> {
    let base = filename.rsplit(['/', '\\']).next().unwrap_or(filename).trim();
    if base.is_empty() || base.eq_ignore_ascii_case("blob") {
        return None;
    }
    let idx = base.rfind('.')?;
    if idx == 0 || idx + 1 >= base.len() {
        return None;
    }
    let ext = &base[idx + 1..];
    if ext.len() > 10 || !ext.chars().all(|c| c.is_ascii_alphanumeric()) {
        return None;
    }
    Some(ext.to_ascii_lowercase())
}

fn url_filename(raw: &str) -> Option<String> {
    let u = url::Url::parse(raw).ok()?;
    let seg = u.path_segments()?.next_back()?;
    if seg.trim().is_empty() { None } else { Some(seg.to_string()) }
}

fn data_url_mime(input: &str) -> Option<String> {
    if !input.get(..5).map(|s| s.eq_ignore_ascii_case("data:")).unwrap_or(false) {
        return None;
    }
    let comma = input.find(',')?;
    let header = &input[5..comma];
    if !header.split(';').any(|p| p.trim().eq_ignore_ascii_case("base64")) {
        return None;
    }
    let mime = header.split(';').next().unwrap_or("").trim();
    if mime.is_empty() { None } else { Some(mime.to_string()) }
}

fn sanitize_stem(name: &str, max_chars: usize) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| if c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') { '_' } else { c })
        .collect();
    let trimmed = cleaned.trim().trim_start_matches('.').trim();
    let out: String = trimmed.chars().take(max_chars).collect();
    if out.is_empty() { "attachment".to_string() } else { out }
}

fn clean_filename_hint(raw: Option<&str>) -> String {
    raw.unwrap_or("").rsplit(['/', '\\']).next().unwrap_or("").trim().to_string()
}

fn url_or_data_source(raw: &str) -> AttachmentSource {
    let s = raw.trim();
    if s.starts_with("http://") || s.starts_with("https://") {
        AttachmentSource::Url(s.to_string())
    } else {
        AttachmentSource::Data(s.to_string())
    }
}

fn spec_from_raw(
    raw: &str,
    filename_hint: Option<&str>,
    mime_hint: Option<String>,
    is_image: bool,
) -> Result<AttachmentSpec, String> {
    let s = raw.trim();
    if s.is_empty() {
        return Err("attachment data/url must not be empty".to_string());
    }
    let source = url_or_data_source(s);
    let filename = match clean_filename_hint(filename_hint) {
        given if !given.is_empty() && !given.eq_ignore_ascii_case("blob") => given,
        _ => match &source {
            AttachmentSource::Url(u) => url_filename(u).unwrap_or_default(),
            AttachmentSource::Data(_) => String::new(),
        },
    };
    let mime = mime_hint
        .filter(|m| !m.trim().is_empty())
        .or_else(|| match &source {
            AttachmentSource::Data(d) => data_url_mime(d),
            AttachmentSource::Url(_) => None,
        });
    Ok(AttachmentSpec { filename, mime, is_image, source })
}

pub fn anthropic_text_document(part: &Value) -> Option<String> {
    if part.get("type").and_then(Value::as_str) != Some("document") {
        return None;
    }
    let source = part.get("source")?;
    if source.get("type").and_then(Value::as_str) != Some("text") {
        return None;
    }
    source.get("data").and_then(Value::as_str).map(str::to_string)
}

pub fn part_attachment_spec(part: &Value) -> Result<Option<AttachmentSpec>, String> {
    let kind = part.get("type").and_then(Value::as_str).unwrap_or("");
    match kind {
        "image_url" => {
            let iu = part.get("image_url");
            let raw = iu
                .and_then(Value::as_str)
                .or_else(|| iu.and_then(|v| v.get("url")).and_then(Value::as_str))
                .or_else(|| part.get("url").and_then(Value::as_str))
                .unwrap_or("");
            if raw.trim().is_empty() {
                return Err("image_url content requires a non-empty image_url.url".to_string());
            }
            let name = part.get("filename").and_then(Value::as_str).or_else(|| part.get("name").and_then(Value::as_str));
            spec_from_raw(raw, name, None, true).map(Some)
        }
        "input_image" => {
            let iu = part.get("image_url").or_else(|| part.get("url"));
            let raw = iu
                .and_then(Value::as_str)
                .or_else(|| iu.and_then(|v| v.get("url")).and_then(Value::as_str))
                .unwrap_or("");
            if raw.trim().is_empty() {
                return Err("input_image content requires a non-empty image_url".to_string());
            }
            spec_from_raw(raw, part.get("filename").and_then(Value::as_str), None, true).map(Some)
        }
        "image" => {
            if let Some(source) = part.get("source") {
                let stype = source.get("type").and_then(Value::as_str).unwrap_or("");
                let mime = source.get("media_type").and_then(Value::as_str).map(str::to_string);
                let name = part.get("name").and_then(Value::as_str).or_else(|| part.get("title").and_then(Value::as_str));
                match stype {
                    "base64" => {
                        let data = source.get("data").and_then(Value::as_str).unwrap_or("");
                        if data.trim().is_empty() {
                            return Err("image base64 source requires non-empty data".to_string());
                        }
                        spec_from_raw(data, name, mime, true).map(Some)
                    }
                    "url" => {
                        let url = source.get("url").and_then(Value::as_str).unwrap_or("");
                        if url.trim().is_empty() {
                            return Err("image url source requires non-empty url".to_string());
                        }
                        spec_from_raw(url, name, mime, true).map(Some)
                    }
                    _ => Err("image content requires source.type 'base64' or 'url'".to_string()),
                }
            } else {
                let raw = part
                    .get("image_url")
                    .and_then(|v| v.as_str().or_else(|| v.get("url").and_then(Value::as_str)))
                    .or_else(|| part.get("url").and_then(Value::as_str))
                    .or_else(|| part.get("data").and_then(Value::as_str));
                let Some(raw) = raw.filter(|s| !s.trim().is_empty()) else {
                    return Err("image content requires source (base64 data or url)".to_string());
                };
                let mime = part.get("media_type").and_then(Value::as_str).map(str::to_string);
                spec_from_raw(raw, part.get("name").and_then(Value::as_str), mime, true).map(Some)
            }
        }
        "file" => {
            let f = part.get("file").and_then(Value::as_object).ok_or_else(|| "file content requires a file object with file_data".to_string())?;
            let data = f.get("file_data").and_then(Value::as_str);
            let file_url = f.get("file_url").and_then(Value::as_str).or_else(|| f.get("url").and_then(Value::as_str));
            let raw = data.or(file_url).unwrap_or("");
            if raw.trim().is_empty() {
                return Err("file content requires file.file_data (base64 data URL) or file.file_url".to_string());
            }
            let name = f.get("filename").and_then(Value::as_str).or_else(|| part.get("filename").and_then(Value::as_str));
            spec_from_raw(raw, name, None, false).map(Some)
        }
        "input_file" => {
            let raw = part
                .get("file_data")
                .and_then(Value::as_str)
                .or_else(|| part.get("file_url").and_then(Value::as_str));
            let Some(raw) = raw.filter(|s| !s.trim().is_empty()) else {
                return Err("input_file content requires file_data or file_url".to_string());
            };
            spec_from_raw(raw, part.get("filename").and_then(Value::as_str), None, false).map(Some)
        }
        "document" => {
            let source = part.get("source").and_then(Value::as_object).ok_or_else(|| "document content requires a source object".to_string())?;
            let stype = source.get("type").and_then(Value::as_str).unwrap_or("");
            let mime = source.get("media_type").and_then(Value::as_str).map(str::to_string);
            let name = part.get("title").and_then(Value::as_str).or_else(|| part.get("name").and_then(Value::as_str));
            match stype {
                "base64" => {
                    let data = source.get("data").and_then(Value::as_str).unwrap_or("");
                    if data.trim().is_empty() {
                        return Err("document base64 source requires non-empty data".to_string());
                    }
                    spec_from_raw(data, name, mime, false).map(Some)
                }
                "url" => {
                    let url = source.get("url").and_then(Value::as_str).unwrap_or("");
                    if url.trim().is_empty() {
                        return Err("document url source requires non-empty url".to_string());
                    }
                    spec_from_raw(url, name, mime, false).map(Some)
                }
                "text" => Err("internal: text document handled inline".to_string()),
                _ => Err("document source.type must be 'base64', 'url' or 'text'".to_string()),
            }
        }
        _ => Ok(None),
    }
}

fn parse_data_url_body(input: &str) -> Result<String, String> {
    if !input.get(..5).map(|s| s.eq_ignore_ascii_case("data:")).unwrap_or(false) {
        return Ok(input.to_string());
    }
    let comma = input.find(',').ok_or_else(|| "invalid data URL: missing comma".to_string())?;
    let header = &input[5..comma];
    if !header.split(';').any(|p| p.trim().eq_ignore_ascii_case("base64")) {
        return Err("data URL must be base64-encoded (;base64,)".to_string());
    }
    Ok(input[comma + 1..].to_string())
}

fn decode_base64_loose(input: &str) -> Result<Vec<u8>, String> {
    let clean: String = input.chars().filter(|c| !c.is_whitespace()).collect();
    if clean.is_empty() {
        return Err("attachment base64 payload is empty".to_string());
    }
    for engine in [
        &base64::engine::general_purpose::STANDARD,
        &base64::engine::general_purpose::STANDARD_NO_PAD,
        &base64::engine::general_purpose::URL_SAFE,
        &base64::engine::general_purpose::URL_SAFE_NO_PAD,
    ] {
        if let Ok(bytes) = engine.decode(clean.as_bytes()) {
            return Ok(bytes);
        }
    }
    Err("invalid base64 attachment payload".to_string())
}

async fn download_bytes(
    client: &reqwest::Client,
    raw_url: &str,
    max_bytes: usize,
    label: &str,
) -> Result<(Vec<u8>, Option<String>), GatewayError> {
    let parsed = url::Url::parse(raw_url)
        .map_err(|_| GatewayError::bad_request(format!("invalid attachment URL for {}: expected http/https URL", label)))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(GatewayError::bad_request(format!("unsupported attachment URL scheme for {}: only http/https allowed", label)));
    }
    let resp = client
        .get(parsed)
        .send()
        .await
        .map_err(|e| GatewayError::bad_request(format!("failed to download attachment URL for {}: {}", label, e)))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(GatewayError::bad_request(format!("attachment URL download failed for {}: HTTP {}", label, status.as_u16())));
    }
    let mime = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    if let Some(cl) = resp.content_length() {
        if cl > max_bytes as u64 {
            return Err(GatewayError::bad_request(format!(
                "attachment {} exceeds size limit ({} bytes > {} bytes)",
                label, cl, max_bytes
            )));
        }
    }
    let mut out: Vec<u8> = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let c = chunk.map_err(|e| GatewayError::bad_request(format!("error reading attachment URL body for {}: {}", label, e)))?;
        if out.len().saturating_add(c.len()) > max_bytes {
            return Err(GatewayError::bad_request(format!("attachment {} exceeds size limit ({} bytes)", label, max_bytes)));
        }
        out.extend_from_slice(&c);
    }
    Ok((out, mime))
}

fn plan_filename(spec: &AttachmentSpec, chosen_ext: &str) -> String {
    let base = clean_filename_hint(Some(&spec.filename));
    let stem = if !base.is_empty() && !base.eq_ignore_ascii_case("blob") {
        base.rsplit_once('.')
            .map(|(s, e)| if !s.is_empty() && e.len() <= 10 { s } else { base.as_str() })
            .unwrap_or(&base)
            .to_string()
    } else {
        format!("attachment.{}", chosen_ext)
            .rsplit_once('.')
            .map(|(s, _)| s.to_string())
            .unwrap_or_else(|| "attachment".to_string())
    };
    format!("{}.{}", sanitize_stem(&stem, 80), chosen_ext)
}

pub async fn prepare_uploads(specs: Vec<AttachmentSpec>, cfg: &Config) -> Result<PreparedUploads, GatewayError> {
    if specs.is_empty() {
        return Ok(PreparedUploads { dir: PathBuf::new(), files: Vec::new() });
    }
    if specs.len() > cfg.max_attachments {
        return Err(GatewayError::bad_request(format!(
            "too many attachments: {} (max {})",
            specs.len(),
            cfg.max_attachments
        )));
    }
    let dir = std::env::temp_dir().join(format!("doubao-gw-att-{}", ids::new_uuid()));
    let mut prepared = PreparedUploads { dir, files: Vec::with_capacity(specs.len()) };
    tokio::fs::create_dir_all(&prepared.dir)
        .await
        .map_err(|e| GatewayError::upstream(format!("cannot create attachment temp dir: {}", e)))?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_millis(cfg.attachment_fetch_timeout.as_millis().min(u128::from(u64::MAX)) as u64))
        .connect_timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::limited(5))
        .build()
        .map_err(|e| GatewayError::upstream(format!("attachment HTTP client init failed: {}", e)))?;

    for (idx, spec) in specs.iter().enumerate() {
        let base = clean_filename_hint(Some(&spec.filename));
        let ext_from_name = filename_ext(&base);
        let ext_from_mime = spec.mime.as_deref().and_then(mime_to_ext).map(str::to_string);
        let ext_from_url = match &spec.source {
            AttachmentSource::Url(u) => url_filename(u).as_deref().and_then(filename_ext),
            AttachmentSource::Data(_) => None,
        };
        let mut ext = ext_from_name
            .or(ext_from_mime)
            .or(ext_from_url)
            .unwrap_or_else(|| if spec.is_image { "png".to_string() } else { "txt".to_string() });

        let pre_limit = if spec.is_image || is_image_ext(&ext) { cfg.max_image_bytes } else { cfg.max_attachment_bytes };
        let label = format!("attachment_{}", idx + 1);
        let (bytes, url_mime) = match &spec.source {
            AttachmentSource::Data(raw) => {
                let b64 = parse_data_url_body(raw).map_err(|e| GatewayError::bad_request(format!("{} ({}): {}", label, ext, e)))?;
                let b = decode_base64_loose(&b64).map_err(|e| GatewayError::bad_request(format!("{}: {}", label, e)))?;
                (b, None)
            }
            AttachmentSource::Url(u) => download_bytes(&client, u, pre_limit, &label).await?,
        };
        let effective_mime = match &spec.source {
            AttachmentSource::Data(d) => data_url_mime(d).or_else(|| spec.mime.clone()),
            AttachmentSource::Url(_) => url_mime.or_else(|| spec.mime.clone()),
        };

        if let Some(sm) = effective_mime.as_deref().map(|m| m.split(';').next().unwrap_or(m).trim().to_ascii_lowercase()) {
            if sm == "image/gif" {
                return Err(GatewayError::bad_request("GIF images are not supported by Doubao web attachments; use PNG, JPEG or WebP"));
            }
        }
        if let Some(mext) = sniff_magic_ext(&bytes) {
            if mext == "gif" {
                return Err(GatewayError::bad_request("GIF images are not supported by Doubao web attachments; use PNG, JPEG or WebP"));
            }
            ext = mext.to_string();
        }

        if bytes.is_empty() {
            return Err(GatewayError::bad_request(format!("attachment is empty (0 bytes): {}", label)));
        }
        if !ext_supported(&ext) {
            return Err(GatewayError::bad_request(format!(
                "unsupported attachment file extension '.{}'; supported: documents (pdf/txt/csv/docx/doc/xlsx/xls/pptx/ppt/md/epub/mobi), images (png/jpg/jpeg/webp), audio (mp3/wav/m4a/flac/...), text/code files (json/py/js/rs/...)",
                ext
            )));
        }
        let effective_image = is_image_ext(&ext);
        let limit = if effective_image { cfg.max_image_bytes } else { cfg.max_attachment_bytes };
        if bytes.len() > limit {
            return Err(GatewayError::bad_request(format!(
                "attachment {} is too large: {} bytes (limit {} bytes for {})",
                label,
                bytes.len(),
                limit,
                if effective_image { "images" } else { "files" }
            )));
        }

        let fname = format!("{:02}_{}", idx + 1, plan_filename(spec, &ext));
        let file_path = prepared.dir.join(&fname);
        tokio::fs::write(&file_path, &bytes)
            .await
            .map_err(|e| GatewayError::upstream(format!("cannot write temp attachment file: {}", e)))?;
        prepared.files.push(file_path.to_string_lossy().into_owned());
    }
    Ok(prepared)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn test_cfg() -> Config {
        Config {
            host: "127.0.0.1".into(),
            port: 8787,
            cdp_url: "http://127.0.0.1:9222".into(),
            model_id: "doubao-web".into(),
            model_strict: false,
            model_aliases: vec![],
            request_timeout: Duration::from_secs(180),
            submit_timeout: Duration::from_secs(15),
            max_body_bytes: 64 * 1024 * 1024,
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
        }
    }

    #[test]
    fn parses_openai_anthropic_and_responses_blocks() {
        let p1 = part_attachment_spec(&json!({"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}})).unwrap().unwrap();
        assert!(p1.is_image);
        assert_eq!(p1.mime.as_deref(), Some("image/png"));

        let p2 = part_attachment_spec(&json!({"type": "image_url", "image_url": "https://example.com/pic.jpg"})).unwrap().unwrap();
        assert_eq!(p2.filename, "pic.jpg");
        assert!(matches!(p2.source, AttachmentSource::Url(_)));

        let f = part_attachment_spec(&json!({"type": "file", "file": {"filename": "报告.pdf", "file_data": "data:application/pdf;base64,AAAA"}})).unwrap().unwrap();
        assert_eq!(f.filename, "报告.pdf");

        let ii = part_attachment_spec(&json!({"type": "input_image", "image_url": "data:image/webp;base64,AAAA"})).unwrap().unwrap();
        assert!(ii.is_image);

        let inf = part_attachment_spec(&json!({"type": "input_file", "filename": "a.txt", "file_data": "aGk="})).unwrap().unwrap();
        assert_eq!(inf.filename, "a.txt");

        let ai = part_attachment_spec(&json!({"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAAA"}})).unwrap().unwrap();
        assert!(ai.is_image && ai.mime.as_deref() == Some("image/png"));

        let ad = part_attachment_spec(&json!({"type": "document", "title": "报告", "source": {"type": "base64", "media_type": "application/pdf", "data": "JVBER"}})).unwrap().unwrap();
        assert_eq!(ad.filename, "报告");
        assert_eq!(ad.mime.as_deref(), Some("application/pdf"));

        assert_eq!(
            anthropic_text_document(&json!({"type": "document", "source": {"type": "text", "data": "内联文本"}})),
            Some("内联文本".to_string())
        );
        assert!(part_attachment_spec(&json!({"type": "text", "text": "hi"})).unwrap().is_none());
        assert!(part_attachment_spec(&json!({"type": "image_url"})).is_err());
        assert!(part_attachment_spec(&json!({"type": "image"})).is_err());
    }

    #[tokio::test]
    async fn prepares_real_files_sniffs_magic_and_cleans_up() {
        let mut cfg = test_cfg();
        let png_b64 = base64::engine::general_purpose::STANDARD.encode(b"\x89PNG\r\n\x1a\nFAKEPNGDATA");
        let pdf_b64 = base64::engine::general_purpose::STANDARD.encode(b"%PDF-1.4\nhello pdf");
        let specs = vec![
            spec_from_raw(&format!("data:image/png;base64,{}", png_b64), None, None, true).unwrap(),
            AttachmentSpec {
                filename: "doc.pdf".into(),
                mime: Some("application/pdf".into()),
                is_image: false,
                source: AttachmentSource::Data(pdf_b64),
            },
        ];
        let mut prep = prepare_uploads(specs, &cfg).await.unwrap();
        assert_eq!(prep.len(), 2);
        assert!(prep.files[0].ends_with(".png"), "path: {}", prep.files[0]);
        assert!(prep.files[1].ends_with(".pdf"), "path: {}", prep.files[1]);
        for f in &prep.files {
            assert!(std::path::Path::new(f).exists(), "missing file {}", f);
        }
        let dir = prep.dir.clone();
        prep.cleanup().await;
        assert!(!dir.exists(), "temp dir not removed on cleanup");

        let gif_spec = spec_from_raw("data:image/gif;base64,AAAA", Some("a.gif"), None, true).unwrap();
        let err = prepare_uploads(vec![gif_spec], &cfg).await.unwrap_err();
        assert_eq!(err.status, 400);
        assert!(err.message.contains("GIF"), "msg: {}", err.message);

        let disguised_gif_b64 = base64::engine::general_purpose::STANDARD.encode(b"GIF89a\x01\x00\x01\x00\x00\x00\x00");
        let magic_gif_spec = spec_from_raw(&disguised_gif_b64, Some("innocent.dat"), None, false).unwrap();
        assert_eq!(prepare_uploads(vec![magic_gif_spec], &cfg).await.unwrap_err().status, 400);

        let zip_spec = AttachmentSpec {
            filename: "bad.zip".into(),
            mime: None,
            is_image: false,
            source: AttachmentSource::Data(base64::engine::general_purpose::STANDARD.encode(b"PK\x05\x06hello")),
        };
        assert_eq!(prepare_uploads(vec![zip_spec], &cfg).await.unwrap_err().status, 400);

        let bad_b64 = AttachmentSpec {
            filename: "a.txt".into(),
            mime: None,
            is_image: false,
            source: AttachmentSource::Data("!!!not-base64!!!".into()),
        };
        assert_eq!(prepare_uploads(vec![bad_b64], &cfg).await.unwrap_err().status, 400);

        cfg.max_image_bytes = 4;
        let big_png = spec_from_raw(&format!("data:image/png;base64,{}", png_b64), None, None, true).unwrap();
        assert_eq!(prepare_uploads(vec![big_png], &cfg).await.unwrap_err().status, 400);
    }
}
