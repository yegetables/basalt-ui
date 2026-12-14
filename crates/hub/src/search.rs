//! Model Hub discovery for the HF Mirror, Hugging Face, and ModelScope.
//!
//! The public search/list functions are synchronous (they spin up a
//! short-lived current-thread Tokio runtime internally) so they can be
//! called from any thread; [`spawn_search_models`] and
//! [`spawn_list_repo_files`] offer fire-and-forget variants that deliver
//! results through a callback.

use std::time::Duration;

use serde_json::Value;

use crate::HubError;

/// A supported model hub source.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HubSource {
    /// The HF Mirror (<https://hf-mirror.com>), the default source.
    #[default]
    HfMirror,
    /// ModelScope (<https://modelscope.cn>).
    ModelScope,
    /// The official Hugging Face hub (<https://huggingface.co>).
    HuggingFace,
}

impl HubSource {
    /// Returns the base URL of this hub source.
    #[must_use]
    pub const fn base_url(self) -> &'static str {
        match self {
            Self::HfMirror => "https://hf-mirror.com",
            Self::ModelScope => "https://modelscope.cn",
            Self::HuggingFace => "https://huggingface.co",
        }
    }

    /// Returns a human-readable label for this hub source.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::HfMirror => "HF Mirror",
            Self::ModelScope => "ModelScope",
            Self::HuggingFace => "Hugging Face",
        }
    }
}

/// Search sort order modeled after Hugging Face Hub (`Trending`, `Downloads`, `Likes`, `Modified`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HubSort {
    /// Default relevance / trending score.
    #[default]
    Trending,
    /// Most downloaded first.
    Downloads,
    /// Most liked first.
    Likes,
    /// Most recently updated first.
    Modified,
}

impl HubSort {
    const fn hf_param(self) -> &'static str {
        match self {
            Self::Trending => "trendingScore",
            Self::Downloads => "downloads",
            Self::Likes => "likes",
            Self::Modified => "lastModified",
        }
    }

    const fn modelscope_param(self) -> &'static str {
        match self {
            Self::Trending | Self::Likes => "Default",
            Self::Downloads => "Downloads",
            Self::Modified => "LastUpdated",
        }
    }
}

/// A model entry discovered on a hub.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HubModel {
    /// Repository identifier (e.g. `org/model-name`).
    pub repo_id: String,
    /// The hub source this entry came from.
    pub source: HubSource,
    /// Download count reported by the hub.
    pub downloads: u64,
    /// Like count reported by the hub.
    pub likes: u64,
    /// Optional last-modified ISO date string or Unix timestamp string.
    pub last_modified: Option<String>,
}

impl HubModel {
    /// Returns the web page URL for browsing this repository in a browser.
    #[must_use]
    pub fn web_url(&self) -> String {
        match self.source {
            HubSource::ModelScope => format!("https://modelscope.cn/models/{}", self.repo_id),
            HubSource::HfMirror => format!("https://hf-mirror.com/{}", self.repo_id),
            HubSource::HuggingFace => format!("https://huggingface.co/{}", self.repo_id),
        }
    }
}

/// A downloadable model file (`.basalt` or `.gguf`) inside a repository.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HubFile {
    /// File name (or repo-relative path for ModelScope).
    pub filename: String,
    /// File size in bytes, if reported by the hub.
    pub size_bytes: Option<u64>,
    /// SHA-256 digest, if reported by the hub.
    pub sha256: Option<String>,
    /// Fully-qualified download URL.
    pub download_url: String,
}

/// Percent-encodes `input` for safe inclusion in a URL query string.
fn url_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            _ => {
                out.push('%');
                out.push(char::from(b"0123456789ABCDEF"[usize::from(byte >> 4)]));
                out.push(char::from(b"0123456789ABCDEF"[usize::from(byte & 0x0F)]));
            }
        }
    }
    out
}

/// Builds the shared HTTP client used by all hub requests.
fn build_client() -> Result<reqwest::Client, HubError> {
    reqwest::Client::builder()
        .user_agent("basalt-ui/0.1")
        .timeout(Duration::from_secs(20))
        .build()
        .map_err(|e| HubError::Http(e.to_string()))
}

/// Runs `fut` on a fresh current-thread Tokio runtime.
fn block_on_current_thread<F>(fut: F) -> Result<F::Output, HubError>
where
    F: std::future::Future,
{
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    Ok(rt.block_on(fut))
}

/// Parses an HF-style search response (`GET /api/models?search=...`).
///
/// Expects a JSON array of objects with `id`, `downloads`, and `likes`.
pub fn parse_hf_search_json(value: &Value, source: HubSource) -> Result<Vec<HubModel>, HubError> {
    let arr = value
        .as_array()
        .ok_or_else(|| HubError::InvalidResponse("expected JSON array".into()))?;
    let mut models = Vec::with_capacity(arr.len());
    for item in arr {
        let repo_id = item
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| HubError::InvalidResponse("model entry missing `id`".into()))?;
        models.push(HubModel {
            repo_id: repo_id.to_owned(),
            source,
            downloads: item.get("downloads").and_then(Value::as_u64).unwrap_or(0),
            likes: item.get("likes").and_then(Value::as_u64).unwrap_or(0),
            last_modified: item
                .get("lastModified")
                .and_then(Value::as_str)
                .map(|s| s.chars().take(10).collect()),
        });
    }
    Ok(models)
}

/// Parses an HF-style repository response (`GET /api/models/{repo}?blobs=true`).
///
/// Extracts `siblings` entries whose names end in `.basalt` or `.gguf`
/// (case-insensitive), along with optional size and LFS SHA-256.
pub fn parse_hf_files_json(
    value: &Value,
    source: HubSource,
    repo_id: &str,
) -> Result<Vec<HubFile>, HubError> {
    let siblings = value
        .get("siblings")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            HubError::InvalidResponse("repository response missing `siblings`".into())
        })?;
    let mut files = Vec::new();
    for sibling in siblings {
        let name = sibling
            .get("rfilename")
            .and_then(Value::as_str)
            .ok_or_else(|| HubError::InvalidResponse("sibling missing `rfilename`".into()))?;
        let is_model = std::path::Path::new(name)
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| {
                ext.eq_ignore_ascii_case("basalt") || ext.eq_ignore_ascii_case("gguf")
            });
        if !is_model {
            continue;
        }
        let size_bytes = sibling.get("size").and_then(Value::as_u64);
        let sha256 = sibling
            .get("lfs")
            .and_then(|lfs| lfs.get("sha256"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        files.push(HubFile {
            filename: name.to_owned(),
            size_bytes,
            sha256,
            download_url: format!("{}/{repo_id}/resolve/main/{name}", source.base_url()),
        });
    }
    Ok(files)
}

/// Parses a ModelScope search response (`POST /api/v1/dolphin/models`).
///
/// Expects `Data.Model.Models` to be an array of objects with `Path`,
/// `Name`, `Downloads`, and `Likes`.
pub fn parse_modelscope_search_json(value: &Value) -> Result<Vec<HubModel>, HubError> {
    let models = value
        .get("Data")
        .and_then(|d| d.get("Model"))
        .and_then(|m| m.get("Models"))
        .and_then(Value::as_array)
        .ok_or_else(|| {
            HubError::InvalidResponse("ModelScope response missing Data.Model.Models".into())
        })?;
    let mut out = Vec::with_capacity(models.len());
    for item in models {
        let path = item.get("Path").and_then(Value::as_str).unwrap_or("");
        let name = item.get("Name").and_then(Value::as_str).unwrap_or("");
        out.push(HubModel {
            repo_id: format!("{path}/{name}"),
            source: HubSource::ModelScope,
            downloads: item.get("Downloads").and_then(Value::as_u64).unwrap_or(0),
            likes: item.get("Likes").and_then(Value::as_u64).unwrap_or(0),
            last_modified: item
                .get("LastUpdatedTime")
                .and_then(Value::as_i64)
                .map(|ts| ts.to_string()),
        });
    }
    Ok(out)
}

/// Parses a ModelScope repository file listing
/// (`GET /api/v1/models/{repo}/repo/files?Recursive=True`).
///
/// Expects `Data.Files` to be an array of objects with `Path`/`Name`,
/// `Size`, and `Sha256`; only `.basalt` and `.gguf` entries are kept.
pub fn parse_modelscope_files_json(value: &Value, repo_id: &str) -> Result<Vec<HubFile>, HubError> {
    let files = value
        .get("Data")
        .and_then(|d| d.get("Files"))
        .and_then(Value::as_array)
        .ok_or_else(|| {
            HubError::InvalidResponse("ModelScope response missing Data.Files".into())
        })?;
    let mut out = Vec::new();
    for item in files {
        let path = item.get("Path").and_then(Value::as_str).unwrap_or("");
        let name = item.get("Name").and_then(Value::as_str).unwrap_or("");
        let entry = if path.is_empty() { name } else { path };
        let is_model = std::path::Path::new(entry)
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| {
                ext.eq_ignore_ascii_case("basalt") || ext.eq_ignore_ascii_case("gguf")
            });
        if !is_model {
            continue;
        }
        let size_bytes = item.get("Size").and_then(Value::as_u64);
        let sha256 = item
            .get("Sha256")
            .and_then(Value::as_str)
            .map(str::to_owned);
        out.push(HubFile {
            filename: entry.to_owned(),
            size_bytes,
            sha256,
            download_url: format!("https://modelscope.cn/models/{repo_id}/resolve/master/{entry}"),
        });
    }
    Ok(out)
}

/// Returns the web page URL for browsing `repo_id` on `source`.
#[must_use]
pub fn repo_web_url(source: HubSource, repo_id: &str) -> String {
    match source {
        HubSource::ModelScope => format!("https://modelscope.cn/models/{repo_id}"),
        HubSource::HfMirror => format!("https://hf-mirror.com/{repo_id}"),
        HubSource::HuggingFace => format!("https://huggingface.co/{repo_id}"),
    }
}

/// Searches `source` for models matching `query` using the requested [`HubSort`] order.
///
/// # Errors
///
/// Returns [`HubError::Http`] on transport failures, [`HubError::Json`] on
/// malformed payloads, and [`HubError::InvalidResponse`] when the hub
/// response does not match the expected shape.
pub fn search_models_sorted(
    source: HubSource,
    query: &str,
    limit: usize,
    sort: HubSort,
) -> Result<Vec<HubModel>, HubError> {
    block_on_current_thread(async {
        let client = build_client()?;
        match source {
            HubSource::HfMirror | HubSource::HuggingFace => {
                let url = format!(
                    "{}/api/models?search={}&limit={limit}&sort={}&direction=-1",
                    source.base_url(),
                    url_encode(query),
                    sort.hf_param(),
                );
                let resp = client
                    .get(url)
                    .send()
                    .await
                    .map_err(|e| HubError::Http(e.to_string()))?;
                let status = resp.status();
                if !status.is_success() {
                    return Err(HubError::Http(format!(
                        "search failed with status {status}"
                    )));
                }
                let value: Value = resp.json().await?;
                parse_hf_search_json(&value, source)
            }
            HubSource::ModelScope => {
                let body = serde_json::json!({
                    "PageSize": limit,
                    "PageNumber": 1,
                    "SortBy": sort.modelscope_param(),
                    "Name": query,
                });
                let resp = client
                    .post("https://modelscope.cn/api/v1/dolphin/models")
                    .json(&body)
                    .send()
                    .await
                    .map_err(|e| HubError::Http(e.to_string()))?;
                let status = resp.status();
                if !status.is_success() {
                    return Err(HubError::Http(format!(
                        "search failed with status {status}"
                    )));
                }
                let value: Value = resp.json().await?;
                parse_modelscope_search_json(&value)
            }
        }
    })?
}

/// Searches `source` for models matching `query`, returning up to `limit`
/// results sorted by download count.
///
/// # Errors
///
/// Returns [`HubError::Http`] on transport failures, [`HubError::Json`] on
/// malformed payloads, and [`HubError::InvalidResponse`] when the hub
/// response does not match the expected shape.
pub fn search_models(
    source: HubSource,
    query: &str,
    limit: usize,
) -> Result<Vec<HubModel>, HubError> {
    search_models_sorted(source, query, limit, HubSort::Downloads)
}

/// Searches ModelScope and HF Mirror in parallel, merging & deduplicating results according to `sort`.
pub fn search_models_combined(
    query: &str,
    limit: usize,
    sort: HubSort,
) -> Result<Vec<HubModel>, HubError> {
    let q1 = query.to_owned();
    let q2 = query.to_owned();
    let per_source = limit.clamp(12, 32);
    let h_ms = std::thread::spawn(move || {
        search_models_sorted(HubSource::ModelScope, &q1, per_source, sort)
    });
    let h_hf = std::thread::spawn(move || {
        search_models_sorted(HubSource::HfMirror, &q2, per_source, sort)
    });
    let ms_res = h_ms
        .join()
        .unwrap_or_else(|_| Err(HubError::Http("thread panic".into())));
    let hf_res = h_hf
        .join()
        .unwrap_or_else(|_| Err(HubError::Http("thread panic".into())));

    let mut merged: Vec<HubModel> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    if let Ok(list) = ms_res {
        for m in list {
            if seen.insert(m.repo_id.to_ascii_lowercase()) {
                merged.push(m);
            }
        }
    }
    if let Ok(list) = hf_res {
        for m in list {
            if seen.insert(m.repo_id.to_ascii_lowercase()) {
                merged.push(m);
            }
        }
    }
    if merged.is_empty() {
        return Ok(merged);
    }
    match sort {
        HubSort::Downloads => merged.sort_by_key(|a| std::cmp::Reverse(a.downloads)),
        HubSort::Likes => merged.sort_by_key(|a| std::cmp::Reverse(a.likes)),
        HubSort::Modified => merged.sort_by(|a, b| b.last_modified.cmp(&a.last_modified)),
        HubSort::Trending => merged.sort_by(|a, b| {
            let sa = a.downloads.saturating_add(a.likes.saturating_mul(25));
            let sb = b.downloads.saturating_add(b.likes.saturating_mul(25));
            sb.cmp(&sa)
        }),
    }
    merged.truncate(limit);
    Ok(merged)
}

/// Spawns a background sorted search on `source`.
pub fn spawn_search_models_sorted<F>(
    source: HubSource,
    query: String,
    limit: usize,
    sort: HubSort,
    on_done: F,
) where
    F: FnOnce(Result<Vec<HubModel>, HubError>) + Send + 'static,
{
    std::thread::spawn(move || on_done(search_models_sorted(source, &query, limit, sort)));
}

/// Spawns a background combined search across ModelScope + HF Mirror.
pub fn spawn_search_combined<F>(query: String, limit: usize, sort: HubSort, on_done: F)
where
    F: FnOnce(Result<Vec<HubModel>, HubError>) + Send + 'static,
{
    std::thread::spawn(move || on_done(search_models_combined(&query, limit, sort)));
}

/// Lists downloadable `.basalt` / `.gguf` files in repository `repo_id`.
///
/// # Errors
///
/// Returns [`HubError::Http`] on transport failures, [`HubError::Json`] on
/// malformed payloads, and [`HubError::InvalidResponse`] when the hub
/// response does not match the expected shape.
pub fn list_repo_files(source: HubSource, repo_id: &str) -> Result<Vec<HubFile>, HubError> {
    block_on_current_thread(async {
        let client = build_client()?;
        match source {
            HubSource::HfMirror | HubSource::HuggingFace => {
                let url = format!("{}/api/models/{repo_id}?blobs=true", source.base_url());
                let resp = client
                    .get(url)
                    .send()
                    .await
                    .map_err(|e| HubError::Http(e.to_string()))?;
                let status = resp.status();
                if !status.is_success() {
                    return Err(HubError::Http(format!(
                        "file listing failed with status {status}"
                    )));
                }
                let value: Value = resp.json().await?;
                parse_hf_files_json(&value, source, repo_id)
            }
            HubSource::ModelScope => {
                let url = format!(
                    "https://modelscope.cn/api/v1/models/{repo_id}/repo/files?Recursive=True"
                );
                let resp = client
                    .get(url)
                    .send()
                    .await
                    .map_err(|e| HubError::Http(e.to_string()))?;
                let status = resp.status();
                if !status.is_success() {
                    return Err(HubError::Http(format!(
                        "file listing failed with status {status}"
                    )));
                }
                let value: Value = resp.json().await?;
                parse_modelscope_files_json(&value, repo_id)
            }
        }
    })?
}

/// Parses a user search input to detect direct repository IDs (`owner/repo`) or full URLs from
/// Hugging Face, HF Mirror, or ModelScope.
///
/// Returns `Some((detected_source, "owner/repo"))` when the input directly identifies a repository
/// so the UI can skip fuzzy search and open its file list immediately; returns `None` for normal
/// search keywords.
#[must_use]
pub fn parse_direct_repo_input(raw: &str) -> Option<(Option<HubSource>, String)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains(char::is_whitespace) {
        return None;
    }

    let lowered = trimmed.to_ascii_lowercase();
    if lowered.starts_with("https://") || lowered.starts_with("http://") {
        let without_scheme = trimmed.split_once("://").map_or("", |(_, rest)| rest);
        let without_query = without_scheme
            .split(['?', '#'])
            .next()
            .unwrap_or("")
            .trim_end_matches('/');
        let (host_raw, path_raw) = without_query.split_once('/')?;
        let host = host_raw.to_ascii_lowercase();
        let segs: Vec<&str> = path_raw.split('/').filter(|s| !s.is_empty()).collect();

        if host == "modelscope.cn" || host == "www.modelscope.cn" {
            let start = usize::from(
                segs.first()
                    .is_some_and(|s| s.eq_ignore_ascii_case("models")),
            );
            if segs.len() >= start + 2 {
                return Some((
                    Some(HubSource::ModelScope),
                    format!("{}/{}", segs[start], segs[start + 1]),
                ));
            }
            return None;
        }
        if host == "hf-mirror.com" || host == "www.hf-mirror.com" {
            if segs.len() >= 2 && !segs[0].eq_ignore_ascii_case("datasets") {
                return Some((
                    Some(HubSource::HfMirror),
                    format!("{}/{}", segs[0], segs[1]),
                ));
            }
            return None;
        }
        if host == "huggingface.co" || host == "www.huggingface.co" {
            if segs.len() >= 2 && !segs[0].eq_ignore_ascii_case("datasets") {
                return Some((
                    Some(HubSource::HuggingFace),
                    format!("{}/{}", segs[0], segs[1]),
                ));
            }
            return None;
        }
        return None;
    }

    let clean = trimmed.trim_matches('/');
    let mut parts = clean.split('/');
    let owner = parts.next()?;
    let repo = parts.next()?;
    if parts.next().is_some() || owner.is_empty() || repo.is_empty() {
        return None;
    }
    let valid_seg = |s: &str| {
        s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    if valid_seg(owner) && valid_seg(repo) {
        Some((None, format!("{owner}/{repo}")))
    } else {
        None
    }
}

/// Fetches the raw `README.md` text for `repo_id` from `source`.
pub fn fetch_repo_readme(source: HubSource, repo_id: &str) -> Result<String, HubError> {
    block_on_current_thread(async {
        let client = build_client()?;
        let url = match source {
            HubSource::HfMirror | HubSource::HuggingFace => {
                format!("{}/{repo_id}/raw/main/README.md", source.base_url())
            }
            HubSource::ModelScope => {
                format!("https://modelscope.cn/models/{repo_id}/resolve/master/README.md")
            }
        };
        let resp = client
            .get(url)
            .send()
            .await
            .map_err(|e| HubError::Http(e.to_string()))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(HubError::Http(format!("README.md unavailable ({status})")));
        }
        resp.text().await.map_err(|e| HubError::Http(e.to_string()))
    })?
}

/// Spawns a background `README.md` fetch for `repo_id` on `source`.
pub fn spawn_fetch_readme<F>(source: HubSource, repo_id: String, on_done: F)
where
    F: FnOnce(Result<String, HubError>) + Send + 'static,
{
    std::thread::spawn(move || on_done(fetch_repo_readme(source, &repo_id)));
}

/// Spawns a background search for `query` on `source`, delivering the
/// result (or error) to `on_done` exactly once.
pub fn spawn_search_models<F>(source: HubSource, query: String, limit: usize, on_done: F)
where
    F: FnOnce(Result<Vec<HubModel>, HubError>) + Send + 'static,
{
    std::thread::spawn(move || on_done(search_models(source, &query, limit)));
}

/// Spawns a background file listing for `repo_id` on `source`, delivering
/// the result (or error) to `on_done` exactly once.
pub fn spawn_list_repo_files<F>(source: HubSource, repo_id: String, on_done: F)
where
    F: FnOnce(Result<Vec<HubFile>, HubError>) + Send + 'static,
{
    std::thread::spawn(move || on_done(list_repo_files(source, &repo_id)));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// HF search JSON with `id`/`downloads`/`likes` maps to `HubModel`s.
    #[test]
    fn parses_hf_search() {
        let value = serde_json::json!([
            { "id": "org/alpha", "downloads": 100, "likes": 5 },
            { "id": "org/beta", "downloads": 42, "likes": 0 }
        ]);
        let models = parse_hf_search_json(&value, HubSource::HfMirror).unwrap();
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].repo_id, "org/alpha");
        assert_eq!(models[0].source, HubSource::HfMirror);
        assert_eq!(models[0].downloads, 100);
        assert_eq!(models[1].likes, 0);
    }

    /// HF file listing keeps only `.basalt`/`.gguf` siblings (case-insensitive)
    /// and builds resolve URLs.
    #[test]
    fn parses_hf_files() {
        let value = serde_json::json!({
            "siblings": [
                { "rfilename": "model.GGUF", "size": 1234, "lfs": { "sha256": "abc123" } },
                { "rfilename": "weights.basalt", "size": 99 },
                { "rfilename": "readme.md", "size": 10 }
            ]
        });
        let files = parse_hf_files_json(&value, HubSource::HuggingFace, "org/model").unwrap();
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].filename, "model.GGUF");
        assert_eq!(files[0].size_bytes, Some(1234));
        assert_eq!(files[0].sha256.as_deref(), Some("abc123"));
        assert_eq!(
            files[0].download_url,
            "https://huggingface.co/org/model/resolve/main/model.GGUF"
        );
        assert_eq!(files[1].sha256, None);
    }

    /// ModelScope search JSON maps `Data.Model.Models` entries to
    /// `Path/Name` repo ids.
    #[test]
    fn parses_modelscope_search() {
        let value = serde_json::json!({
            "Data": { "Model": { "Models": [
                { "Path": "qwen", "Name": "qwen-7b", "Downloads": 7, "Likes": 3 }
            ] } }
        });
        let models = parse_modelscope_search_json(&value).unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].repo_id, "qwen/qwen-7b");
        assert_eq!(models[0].source, HubSource::ModelScope);
        assert_eq!(models[0].downloads, 7);
    }

    /// ModelScope file listing filters by extension and builds master
    /// resolve URLs.
    #[test]
    fn parses_modelscope_files() {
        let value = serde_json::json!({
            "Data": { "Files": [
                { "Path": "shards/model.basalt", "Name": "model.basalt", "Size": 55, "Sha256": "deadbeef" },
                { "Path": "", "Name": "notes.txt", "Size": 1 }
            ] }
        });
        let files = parse_modelscope_files_json(&value, "org/model").unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].filename, "shards/model.basalt");
        assert_eq!(files[0].size_bytes, Some(55));
        assert_eq!(files[0].sha256.as_deref(), Some("deadbeef"));
        assert_eq!(
            files[0].download_url,
            "https://modelscope.cn/models/org/model/resolve/master/shards/model.basalt"
        );
    }

    /// Percent-encoding covers spaces and reserved characters.
    #[test]
    fn encodes_query() {
        assert_eq!(url_encode("llama 3&co"), "llama%203%26co");
        assert_eq!(url_encode("safe-chars._~"), "safe-chars._~");
    }

    #[test]
    fn parses_direct_repo_ids_and_platform_urls() {
        assert_eq!(
            parse_direct_repo_input("SC117/Qwen4-35B-A3B-abliterated-Basalt"),
            Some((None, "SC117/Qwen4-35B-A3B-abliterated-Basalt".to_owned()))
        );
        assert_eq!(
            parse_direct_repo_input("https://huggingface.co/SC117/Qwen4-35B/tree/main"),
            Some((Some(HubSource::HuggingFace), "SC117/Qwen4-35B".to_owned()))
        );
        assert_eq!(
            parse_direct_repo_input("https://hf-mirror.com/jesdga/Qwen4-35B-Basalt"),
            Some((
                Some(HubSource::HfMirror),
                "jesdga/Qwen4-35B-Basalt".to_owned()
            ))
        );
        assert_eq!(
            parse_direct_repo_input("https://www.modelscope.cn/models/Qwen/Qwen3-32B/files"),
            Some((Some(HubSource::ModelScope), "Qwen/Qwen3-32B".to_owned()))
        );
        assert_eq!(parse_direct_repo_input("Qwen4-35B"), None);
        assert_eq!(parse_direct_repo_input("qwen 35b basalt"), None);
    }
}
