//! Pure logic and cached facts backing the Models page workspace.
//!
//! The workspace joins three independent sources into display rows: the persisted model
//! library (`Settings::library_models`), the API model index/alias store rows
//! (`ApiRuntime::ui_rows`), and per-model bound config files. This module keeps
//! the joinable facts, the search/filter/sort rules, and the config-file fact cache free of
//! GPUI so they stay unit-testable; the shell only renders what is computed here.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use basalt_engines::basalt_config::EditableBasaltConfig;

/// Baseline context length fed to the heuristic VRAM estimator when a model has no bound
/// config declaring `max-context`. The KV term stays small at this size, so the estimate is
/// dominated by the real file size; it is informational and never blocks a launch.
pub(crate) const DEFAULT_ESTIMATE_CONTEXT: u32 = 8192;

/// Workspace list filter selected by the filter chips.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ModelsFilter {
    /// No filter: every library model.
    #[default]
    All,
    /// Only models whose engine is currently running or loading.
    Running,
    /// Only models whose bound config enables a vision encoder.
    Vision,
    /// Only models whose bound config enables an MTP/drafter.
    Mtp,
    /// Only models pinned by the user.
    Pinned,
}

/// Workspace list sort order selected in the toolbar.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ModelsSort {
    /// Model name ascending (case-insensitive).
    #[default]
    Name,
    /// Estimated VRAM footprint ascending.
    Fit,
    /// File size ascending.
    Size,
}

/// One display-ready row of the Models workspace list.
#[derive(Clone, Debug)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag tracks an independent runtime or user-curated fact"
)]
pub(crate) struct WorkspaceRow {
    /// Absolute model file path exactly as stored in the library.
    pub path: PathBuf,
    /// Display name derived from the file stem.
    pub name: String,
    /// File size in bytes.
    pub size_bytes: u64,
    /// Format badge label derived from the file extension (BASALT / GGUF / FILE).
    pub format: &'static str,
    /// Quantization token derived from the file name, when recognizable.
    pub quant: Option<String>,
    /// Current API alias when the model is indexed, else `None`.
    pub alias: Option<String>,
    /// Lowercase content hash when the model is indexed, else `None`.
    pub hash: Option<String>,
    /// Whether this exact model backs the running engine.
    pub is_running: bool,
    /// Whether this exact model is currently loading.
    pub is_loading: bool,
    /// Whether this model is the auto-load default of its alias.
    pub is_auto_default: bool,
    /// Unix epoch milliseconds of the last successful token-producing chat request,
    /// when the model is indexed; 0 otherwise.
    pub last_success_unix_ms: u64,
    /// Whether the user pinned this model.
    pub pinned: bool,
    /// Facts parsed from the config file bound to the model's default preset, when any.
    pub facts: Option<ConfigFacts>,
    /// Config file bound to the model's default preset, when any.
    pub bound_config: Option<PathBuf>,
    /// Preset names available for this model (its directory group pool).
    pub preset_names: Vec<String>,
    /// The model's remembered default preset name, when set.
    pub default_preset: Option<String>,
    /// Heuristic total VRAM footprint in MiB (weights + KV + overhead).
    pub est_total_mib: u64,
    /// Total GPU VRAM in MiB (0 when no GPU was detected).
    pub total_vram_mib: u64,
}

impl WorkspaceRow {
    /// Whether the row passes a single filter (independent of the search query).
    fn passes_filter(&self, filter: ModelsFilter) -> bool {
        match filter {
            ModelsFilter::All => true,
            ModelsFilter::Running => self.is_running || self.is_loading,
            ModelsFilter::Vision => self.facts.as_ref().is_some_and(|f| f.vision_enabled),
            ModelsFilter::Mtp => self.facts.as_ref().is_some_and(|f| f.drafter_enabled),
            ModelsFilter::Pinned => self.pinned,
        }
    }

    /// Whether any of the searchable fields contains `query` (already lowercased/trimmed).
    fn matches_query(&self, query: &str) -> bool {
        if query.is_empty() {
            return true;
        }
        let mut haystack = self.name.to_lowercase();
        haystack.push('\n');
        if let Some(alias) = &self.alias {
            haystack.push_str(&alias.to_lowercase());
            haystack.push('\n');
        }
        if let Some(quant) = &self.quant {
            haystack.push_str(&quant.to_lowercase());
            haystack.push('\n');
        }
        haystack.push_str(&self.path.to_string_lossy().to_lowercase());
        haystack.contains(query)
    }
}

/// Struct fields parsed from a bound Basalt config JSON file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ConfigFacts {
    /// `models[0].vision` is set (non-empty).
    pub vision_enabled: bool,
    /// `models[0].drafter` is set (non-empty), i.e. MTP-style speculative decoding.
    pub drafter_enabled: bool,
    /// `engine.max-context` / `models[0].max-context` parsed as a token count.
    pub max_context: Option<u32>,
}

/// Cached parse result for one config file, invalidated by its last-modified time.
#[derive(Clone, Debug)]
pub(crate) struct CachedFacts {
    mtime: Option<SystemTime>,
    facts: Option<ConfigFacts>,
}

/// Shared mtime-keyed cache of parsed config-file facts held by the app shell.
pub(crate) type ConfigFactsCache = BTreeMap<PathBuf, CachedFacts>;

/// Reads the display-relevant facts of a Basalt config JSON, caching by mtime so repeated
/// renders never re-read unchanged files. Returns `None` when the file is missing or
/// unparseable (the model then shows neutral "not configured" capabilities).
pub(crate) fn read_config_facts(
    path: &Path,
    cache: &mut BTreeMap<PathBuf, CachedFacts>,
) -> Option<ConfigFacts> {
    let mtime = std::fs::metadata(path)
        .ok()
        .and_then(|meta| meta.modified().ok());
    if let Some(entry) = cache.get(path)
        && entry.mtime == mtime
    {
        return entry.facts.clone();
    }
    let facts = EditableBasaltConfig::load_from_path(path)
        .ok()
        .map(|cfg| ConfigFacts {
            vision_enabled: !cfg.vision.trim().is_empty(),
            drafter_enabled: !cfg.drafter.trim().is_empty(),
            max_context: cfg.max_context.trim().parse().ok(),
        });
    cache.insert(
        path.to_path_buf(),
        CachedFacts {
            mtime,
            facts: facts.clone(),
        },
    );
    facts
}

/// Filters rows by query + chip filter and sorts them, returning indices into `rows`.
pub(crate) fn filter_and_sort(
    rows: &[WorkspaceRow],
    query: &str,
    filter: ModelsFilter,
    sort: ModelsSort,
) -> Vec<usize> {
    let query = query.trim().to_lowercase();
    let mut indices: Vec<usize> = rows
        .iter()
        .enumerate()
        .filter(|(_, row)| row.passes_filter(filter) && row.matches_query(&query))
        .map(|(idx, _)| idx)
        .collect();
    match sort {
        ModelsSort::Name => indices.sort_by(|&a, &b| {
            rows[a]
                .name
                .to_lowercase()
                .cmp(&rows[b].name.to_lowercase())
                .then_with(|| rows[a].path.cmp(&rows[b].path))
        }),
        ModelsSort::Fit => indices.sort_by(|&a, &b| {
            rows[a]
                .est_total_mib
                .cmp(&rows[b].est_total_mib)
                .then_with(|| {
                    rows[a]
                        .name
                        .to_lowercase()
                        .cmp(&rows[b].name.to_lowercase())
                })
        }),
        ModelsSort::Size => indices.sort_by(|&a, &b| {
            rows[a].size_bytes.cmp(&rows[b].size_bytes).then_with(|| {
                rows[a]
                    .name
                    .to_lowercase()
                    .cmp(&rows[b].name.to_lowercase())
            })
        }),
    }
    indices
}

/// Counts for the filter chips: `(all, running, vision, mtp, pinned)`.
pub(crate) fn filter_counts(rows: &[WorkspaceRow]) -> [usize; 5] {
    let mut counts = [0usize; 5];
    counts[0] = rows.len();
    for row in rows {
        if row.is_running || row.is_loading {
            counts[1] += 1;
        }
        if row.facts.as_ref().is_some_and(|f| f.vision_enabled) {
            counts[2] += 1;
        }
        if row.facts.as_ref().is_some_and(|f| f.drafter_enabled) {
            counts[3] += 1;
        }
        if row.pinned {
            counts[4] += 1;
        }
    }
    counts
}

/// Derives the format badge label from a model file path.
pub(crate) fn format_label(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("basalt") => "BASALT",
        Some("gguf") => "GGUF",
        _ => "FILE",
    }
}

/// Extracts a human quantization token from a model file name, e.g. `STQ-2.750bpw` ->
/// `2.75 bpw`, `...-NVFP4` -> `NVFP4`, `q4_k_m` -> `Q4_K_M`. Returns `None` when the
/// name carries no recognizable quantization marker (callers then show a neutral dash).
pub(crate) fn derive_quantization(name: &str) -> Option<String> {
    let upper = name.to_uppercase();
    // Bits-per-weight markers such as "2.750BPW" or "3BPW".
    if let Some(bpw_pos) = upper.find("BPW") {
        let before = &upper[..bpw_pos];
        let digits: String = before
            .chars()
            .rev()
            .take_while(|c| c.is_ascii_digit() || *c == '.')
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        if let Ok(value) = digits.trim_start_matches('.').parse::<f64>() {
            let mut text = format!("{value:.3}");
            while text.ends_with('0') {
                text.pop();
            }
            if text.ends_with('.') {
                text.pop();
            }
            return Some(format!("{text} bpw"));
        }
    }
    // Known precision tags embedded as whole tokens.
    for token in ["NVFP4", "FP8", "FP16", "INT4", "INT8"] {
        if upper.contains(token) {
            return Some(token.to_owned());
        }
    }
    // GGUF quant markers such as Q4_K_M or IQ3_XXS.
    let bytes = upper.as_bytes();
    let mut idx = 0usize;
    while idx < bytes.len() {
        let starts_iq = bytes[idx] == b'I' && idx + 1 < bytes.len() && bytes[idx + 1] == b'Q';
        if bytes[idx] == b'Q' || starts_iq {
            let mut end = idx + if starts_iq { 2 } else { 1 };
            while end < bytes.len()
                && (bytes[end].is_ascii_digit()
                    || bytes[end] == b'_'
                    || bytes[end].is_ascii_uppercase())
            {
                end += 1;
            }
            let token = &upper[idx..end];
            let body = &token[if starts_iq { 2 } else { 1 }..];
            if token.len() >= 3 && body.chars().any(|c| c.is_ascii_digit()) {
                return Some(token.to_owned());
            }
            idx = end;
        } else {
            idx += 1;
        }
    }
    None
}

/// Formats a byte count as a GiB string with one decimal place.
pub(crate) fn fmt_gib(bytes: u64) -> String {
    format!("{:.1} GiB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
}

/// Formats a MiB count as a GiB number string with one decimal place.
pub(crate) fn fmt_mib_gib(mib: u64) -> String {
    format!("{:.1}", mib as f64 / 1024.0)
}

/// Formats a context length for compact display (32768 -> "32K", 1536 -> "1.5K").
pub(crate) fn format_context_label(context: u32) -> String {
    if context >= 1024 && context.is_multiple_of(1024) {
        format!("{}K", context / 1024)
    } else if context >= 1024 {
        format!("{:.1}K", f64::from(context) / 1024.0)
    } else {
        context.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(name: &str, path: &str) -> WorkspaceRow {
        let path = PathBuf::from(path);
        let format = format_label(&path);
        WorkspaceRow {
            path,
            name: name.to_owned(),
            size_bytes: 1024,
            format,
            quant: derive_quantization(name),
            alias: None,
            hash: None,
            is_running: false,
            is_loading: false,
            is_auto_default: false,
            last_success_unix_ms: 0,
            pinned: false,
            facts: None,
            bound_config: None,
            preset_names: Vec::new(),
            default_preset: None,
            est_total_mib: 1024,
            total_vram_mib: 0,
        }
    }

    #[test]
    fn search_matches_name_alias_quant_and_path() {
        let mut by_alias = row("alpha", "D:\\models\\alpha.basalt");
        by_alias.alias = Some("myqwen".to_owned());
        let by_quant = row("beta-NVFP4", "D:\\models\\beta.basalt");
        let by_path = row("gamma", "D:\\elsewhere\\gamma.gguf");
        let rows = vec![by_alias, by_quant, by_path];

        assert_eq!(
            filter_and_sort(&rows, "MYQWEN", ModelsFilter::All, ModelsSort::Name),
            vec![0]
        );
        assert_eq!(
            filter_and_sort(&rows, "nvfp4", ModelsFilter::All, ModelsSort::Name),
            vec![1]
        );
        assert_eq!(
            filter_and_sort(&rows, "elsewhere", ModelsFilter::All, ModelsSort::Name),
            vec![2]
        );
        assert_eq!(
            filter_and_sort(&rows, "   ", ModelsFilter::All, ModelsSort::Name),
            vec![0, 1, 2]
        );
        assert!(
            filter_and_sort(&rows, "zzz-no-match", ModelsFilter::All, ModelsSort::Name).is_empty()
        );
    }

    #[test]
    fn filters_select_running_vision_mtp_and_pinned() {
        let mut running = row("run", "D:\\m\\run.basalt");
        running.is_running = true;
        let mut loading = row("load", "D:\\m\\load.basalt");
        loading.is_loading = true;
        let mut vision = row("vis", "D:\\m\\vis.basalt");
        vision.facts = Some(ConfigFacts {
            vision_enabled: true,
            drafter_enabled: false,
            max_context: None,
        });
        let mut mtp = row("mtp", "D:\\m\\mtp.basalt");
        mtp.facts = Some(ConfigFacts {
            vision_enabled: false,
            drafter_enabled: true,
            max_context: Some(32768),
        });
        let mut pinned = row("pin", "D:\\m\\pin.basalt");
        pinned.pinned = true;
        let rows = vec![running, loading, vision, mtp, pinned];

        assert_eq!(filter_counts(&rows), [5, 2, 1, 1, 1]);
        // Name sort orders "load" before "run".
        assert_eq!(
            filter_and_sort(&rows, "", ModelsFilter::Running, ModelsSort::Name),
            vec![1, 0]
        );
        assert_eq!(
            filter_and_sort(&rows, "", ModelsFilter::Vision, ModelsSort::Name),
            vec![2]
        );
        assert_eq!(
            filter_and_sort(&rows, "", ModelsFilter::Mtp, ModelsSort::Name),
            vec![3]
        );
        assert_eq!(
            filter_and_sort(&rows, "", ModelsFilter::Pinned, ModelsSort::Name),
            vec![4]
        );
    }

    #[test]
    fn sorts_order_by_name_fit_and_size() {
        let mut a = row("b-model", "D:\\m\\b.basalt");
        a.est_total_mib = 500;
        a.size_bytes = 200;
        let mut b = row("a-model", "D:\\m\\a.basalt");
        b.est_total_mib = 100;
        b.size_bytes = 900;
        let c = row("c-model", "D:\\m\\c.basalt");
        let rows = vec![a, b, c];

        assert_eq!(
            filter_and_sort(&rows, "", ModelsFilter::All, ModelsSort::Name),
            vec![1, 0, 2]
        );
        assert_eq!(
            filter_and_sort(&rows, "", ModelsFilter::All, ModelsSort::Fit),
            vec![1, 0, 2]
        );
        // Sizes: a=200 < b=900 < c=1024.
        assert_eq!(
            filter_and_sort(&rows, "", ModelsFilter::All, ModelsSort::Size),
            vec![0, 1, 2]
        );
    }

    #[test]
    fn format_label_follows_extension() {
        assert_eq!(format_label(Path::new("D:\\m\\a.basalt")), "BASALT");
        assert_eq!(format_label(Path::new("D:\\m\\a.GGUF")), "GGUF");
        assert_eq!(format_label(Path::new("D:\\m\\a.bin")), "FILE");
        assert_eq!(format_label(Path::new("noext")), "FILE");
    }

    #[test]
    fn quantization_derivation_covers_common_markers() {
        assert_eq!(
            derive_quantization("Qwen4-35B-STQ-2.750bpw-12GB"),
            Some("2.75 bpw".to_owned())
        );
        assert_eq!(derive_quantization("model-3bpw"), Some("3 bpw".to_owned()));
        assert_eq!(derive_quantization("Qwen4-NVFP4"), Some("NVFP4".to_owned()));
        assert_eq!(
            derive_quantization("llama-q4_k_m"),
            Some("Q4_K_M".to_owned())
        );
        assert_eq!(derive_quantization("plain-model-name"), None);
    }

    #[test]
    fn size_and_context_formatters() {
        assert_eq!(fmt_gib(3 * 1024 * 1024 * 1024), "3.0 GiB");
        assert_eq!(fmt_mib_gib(1536), "1.5");
        assert_eq!(format_context_label(32768), "32K");
        assert_eq!(format_context_label(153600), "150K");
        assert_eq!(format_context_label(1536), "1.5K");
        assert_eq!(format_context_label(512), "512");
    }

    #[test]
    fn config_facts_parse_and_cache_by_mtime() {
        let dir = std::env::temp_dir().join(format!(
            "basalt-workspace-facts-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let cfg_path = dir.join("model.config.json");
        std::fs::write(
            &cfg_path,
            r#"{"models":[{"model":"D:\\m\\a.basalt","alias":"a","vision":"dynamic","drafter":"mtp","max-context":"32768"}]}"#,
        )
        .expect("write config");

        let mut cache = BTreeMap::new();
        let facts = read_config_facts(&cfg_path, &mut cache);
        assert_eq!(
            facts,
            Some(ConfigFacts {
                vision_enabled: true,
                drafter_enabled: true,
                max_context: Some(32768),
            })
        );
        // Second read is served from the cache without touching the file.
        assert_eq!(read_config_facts(&cfg_path, &mut cache), facts);

        // Missing files yield neutral facts and stay cached as "None".
        let missing = dir.join("absent.json");
        assert_eq!(read_config_facts(&missing, &mut cache), None);
        assert_eq!(read_config_facts(&missing, &mut cache), None);

        std::fs::remove_dir_all(&dir).expect("cleanup temp dir");
    }
}
