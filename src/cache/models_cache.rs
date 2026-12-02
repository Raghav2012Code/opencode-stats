use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use crate::cache::errors::{Error, Result};
use crate::cache::http_client;
use crate::cache::opencode_config;
use crate::db::models::{TokenUsage, UsageEvent};

const MODELS_DEV_URL: &str = "https://models.dev/api.json";
const CACHE_TTL_SECS: u64 = 60 * 60;

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct ModelPricing {
    pub input: Decimal,
    pub output: Decimal,
    #[serde(rename = "cacheWrite", alias = "cache_write", default)]
    pub cache_write: Decimal,
    #[serde(rename = "cacheRead", alias = "cache_read", default)]
    pub cache_read: Decimal,
}

impl ModelPricing {
    pub fn with_fallbacks(mut self) -> Self {
        if self.cache_write.is_zero() {
            self.cache_write = self.input;
        }
        if self.cache_read.is_zero() {
            self.cache_read = self.input * Decimal::new(1, 1);
        }
        self
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PricingAvailability {
    Cached,
    OverridesOnly,
    Empty,
}

#[derive(Clone, Debug)]
pub struct PricingCatalog {
    pub models: BTreeMap<String, ModelPricing>,
    pub cache_path: PathBuf,
    pub refresh_needed: bool,
    pub availability: PricingAvailability,
    pub load_notice: Option<String>,
}

impl PricingCatalog {
    pub fn load() -> Result<Self> {
        let cache_path = default_cache_path()?;
        let mut warnings = Vec::new();
        let overrides = load_overrides_or_warn(&mut warnings);
        Ok(Self::load_with_overrides(cache_path, overrides, warnings))
    }

    fn load_with_overrides(
        cache_path: PathBuf,
        overrides: opencode_config::PricingOverrides,
        mut warnings: Vec<String>,
    ) -> Self {
        let cached = match load_cached_models(&cache_path) {
            Ok(cached) => cached,
            Err(err) => {
                warnings.push(format!(
                    "Failed to load cached pricing from {}: {err}",
                    cache_path.display()
                ));
                BTreeMap::new()
            }
        };
        warnings.extend(overrides.warnings);
        let config = overrides.models;
        // A corrupt or empty-but-fresh cache file is useless: force a refresh instead
        // of waiting out the TTL on a file that will not parse.
        let refresh_needed = cached.is_empty() || cache_is_stale(&cache_path).unwrap_or(true);
        let availability = if !cached.is_empty() {
            PricingAvailability::Cached
        } else if !config.is_empty() {
            PricingAvailability::OverridesOnly
        } else {
            PricingAvailability::Empty
        };
        let merged = merge_with_priority(cached, config);

        Self {
            models: merged,
            cache_path,
            refresh_needed,
            availability,
            load_notice: combine_notices(&warnings),
        }
    }

    pub fn lookup_for_event(&self, event: &UsageEvent) -> Option<&ModelPricing> {
        event
            .pricing_model_id()
            .and_then(|key| self.models.get(&key))
    }

    pub fn refresh_failure_hint(&self) -> &'static str {
        match self.availability {
            PricingAvailability::Cached => "continuing with cached pricing and local overrides",
            PricingAvailability::OverridesOnly => "using local pricing overrides only",
            PricingAvailability::Empty => "no cached pricing is available",
        }
    }

    fn from_sources(cache_path: PathBuf, remote: BTreeMap<String, ModelPricing>) -> Self {
        let mut warnings = Vec::new();
        let overrides = load_overrides_or_warn(&mut warnings);
        Self::from_sources_with_overrides(cache_path, remote, overrides, warnings)
    }

    fn from_sources_with_overrides(
        cache_path: PathBuf,
        remote: BTreeMap<String, ModelPricing>,
        overrides: opencode_config::PricingOverrides,
        mut warnings: Vec<String>,
    ) -> Self {
        warnings.extend(overrides.warnings);
        let merged = merge_with_priority(remote, overrides.models);
        Self {
            models: merged,
            cache_path,
            refresh_needed: false,
            availability: PricingAvailability::Cached,
            load_notice: combine_notices(&warnings),
        }
    }
}

fn load_overrides_or_warn(warnings: &mut Vec<String>) -> opencode_config::PricingOverrides {
    match opencode_config::load_pricing_overrides() {
        Ok(overrides) => overrides,
        Err(err) => {
            warnings.push(format!("Ignored OpenCode pricing overrides: {err}"));
            opencode_config::PricingOverrides::default()
        }
    }
}

fn combine_notices(warnings: &[String]) -> Option<String> {
    (!warnings.is_empty()).then(|| warnings.join("; "))
}

pub fn price_tokens(tokens: &TokenUsage, pricing: &ModelPricing) -> Decimal {
    let million = Decimal::from(1_000_000u64);
    (Decimal::from(tokens.input) * pricing.input
        + Decimal::from(tokens.output) * pricing.output
        + Decimal::from(tokens.cache_write) * pricing.cache_write
        + Decimal::from(tokens.cache_read) * pricing.cache_read)
        / million
}

pub fn default_cache_path() -> Result<PathBuf> {
    let Some(cache_dir) = dirs::cache_dir() else {
        return Err(Error::CacheDirNotFound);
    };
    Ok(cache_dir.join("oc-stats").join("models.json"))
}

pub async fn refresh_remote_models(
    cache_path: PathBuf,
    sender: mpsc::UnboundedSender<color_eyre::eyre::Result<PricingCatalog>>,
) {
    let fetch_result = refresh_pricing_catalog(cache_path)
        .await
        .map_err(Into::into);
    let _ = sender.send(fetch_result);
}

pub async fn refresh_pricing_catalog(cache_path: PathBuf) -> Result<PricingCatalog> {
    fetch_remote_catalog(&cache_path).await
}

async fn fetch_remote_catalog(cache_path: &Path) -> Result<PricingCatalog> {
    let payload = http_client::fetch_json(MODELS_DEV_URL).await?;
    let remote = map_models_root_to_local("", &payload);
    persist_cached_models(cache_path, &remote)?;
    Ok(PricingCatalog::from_sources(
        cache_path.to_path_buf(),
        remote,
    ))
}

fn temp_cache_path(path: &Path) -> PathBuf {
    path.with_extension(format!("{}.tmp", std::process::id()))
}

fn persist_cached_models(path: &Path, models: &BTreeMap<String, ModelPricing>) -> Result<()> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent).map_err(|e| Error::CacheDirCreate {
            path: parent.to_path_buf(),
            source: e,
        })?;
    }
    // A per-process temp name, so two oc-stats never write into the same file and the
    // rename always publishes one whole copy.
    let temp = temp_cache_path(path);
    let bytes = serde_json::to_vec_pretty(models)?;
    if let Err(e) = fs::write(&temp, bytes) {
        let _ = fs::remove_file(&temp);
        return Err(Error::CacheWrite {
            path: temp,
            source: e,
        });
    }
    if let Err(e) = fs::rename(&temp, path) {
        let _ = fs::remove_file(&temp);
        return Err(Error::CacheWrite {
            path: path.to_path_buf(),
            source: e,
        });
    }
    Ok(())
}

fn load_cached_models(path: &Path) -> Result<BTreeMap<String, ModelPricing>> {
    if !path.exists() {
        return Ok(BTreeMap::new());
    }
    let bytes = fs::read(path).map_err(|e| Error::CacheRead {
        path: path.to_path_buf(),
        source: e,
    })?;
    let raw = serde_json::from_slice::<BTreeMap<String, ModelPricing>>(&bytes)?;
    Ok(raw
        .into_iter()
        .map(|(key, value)| (key, value.with_fallbacks()))
        .collect())
}

fn cache_is_stale(path: &Path) -> Result<bool> {
    if !path.exists() {
        return Ok(true);
    }
    let metadata = fs::metadata(path).map_err(|e| Error::CacheRead {
        path: path.to_path_buf(),
        source: e,
    })?;
    let modified = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
    let age = SystemTime::now()
        .duration_since(modified)
        .unwrap_or(Duration::from_secs(CACHE_TTL_SECS + 1));
    Ok(age.as_secs() >= CACHE_TTL_SECS)
}

fn merge_with_priority(
    lower: BTreeMap<String, ModelPricing>,
    higher: BTreeMap<String, ModelPricing>,
) -> BTreeMap<String, ModelPricing> {
    let mut merged = lower;
    for (key, value) in higher {
        merged.insert(key, value.with_fallbacks());
    }
    merged
}

pub(crate) fn map_models_root_to_local(
    default_provider: &str,
    payload: &serde_json::Value,
) -> BTreeMap<String, ModelPricing> {
    let mut result = BTreeMap::new();

    if let Some(providers) = payload.get("providers").and_then(|value| value.as_object()) {
        for (provider_id, provider_data) in providers {
            collect_provider_models(&mut result, provider_id, provider_data.get("models"));
        }
        return result;
    }

    if let Some(root) = payload.as_object() {
        if !default_provider.is_empty() {
            collect_provider_models(
                &mut result,
                default_provider,
                payload.get("models").or(Some(payload)),
            );
            return result;
        }

        if root.values().any(|value| value.get("models").is_some()) {
            for (provider_id, provider_data) in root {
                collect_provider_models(&mut result, provider_id, provider_data.get("models"));
            }
            return result;
        }
    }

    collect_provider_models(
        &mut result,
        default_provider,
        payload.get("models").or(Some(payload)),
    );
    result
}

fn collect_provider_models(
    result: &mut BTreeMap<String, ModelPricing>,
    provider_id: &str,
    models_root: Option<&serde_json::Value>,
) {
    let Some(models) = models_root.and_then(|value| value.as_object()) else {
        return;
    };

    for (model_id, model_data) in models {
        let Some(pricing) = pricing_from_model(model_data) else {
            continue;
        };

        let provider = provider_id.to_string();
        let key = if provider.is_empty() {
            model_id.to_string()
        } else {
            format!("{provider}/{model_id}")
        };
        result.insert(key, pricing);
    }
}

fn pricing_from_model(model_data: &serde_json::Value) -> Option<ModelPricing> {
    let cost = model_data.get("cost").and_then(|value| value.as_object())?;

    Some(
        ModelPricing {
            input: decimal_from_json(
                cost.get("input")
                    .or_else(|| cost.get("prompt"))
                    .or_else(|| cost.get("prompt_text")),
            ),
            output: decimal_from_json(
                cost.get("output")
                    .or_else(|| cost.get("completion"))
                    .or_else(|| cost.get("completion_text")),
            ),
            cache_write: decimal_from_json(
                cost.get("cache_write")
                    .or_else(|| cost.get("input_cache_write"))
                    .or_else(|| cost.get("write")),
            ),
            cache_read: decimal_from_json(
                cost.get("cache_read")
                    .or_else(|| cost.get("input_cache_read"))
                    .or_else(|| cost.get("read")),
            ),
        }
        .with_fallbacks(),
    )
}

fn decimal_from_json(value: Option<&serde_json::Value>) -> Decimal {
    let Some(value) = value else {
        return Decimal::ZERO;
    };

    if let Some(number) = value.as_number() {
        let raw = number.to_string();
        raw.parse::<Decimal>()
            .or_else(|_| Decimal::from_scientific(&raw))
            .unwrap_or(Decimal::ZERO)
    } else if let Some(number) = value.as_str() {
        number
            .parse::<Decimal>()
            .or_else(|_| Decimal::from_scientific(number))
            .unwrap_or(Decimal::ZERO)
    } else {
        Decimal::ZERO
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ModelPricing, PricingAvailability, PricingCatalog, load_cached_models,
        map_models_root_to_local, persist_cached_models, temp_cache_path,
    };
    use crate::cache::opencode_config;
    use crate::db::models::{TokenUsage, UsageEvent};
    use crate::test_support::unique_temp_dir;
    use rust_decimal::Decimal;
    use serde_json::json;
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::PathBuf;

    #[test]
    fn lookup_requires_exact_case() {
        let mut models = BTreeMap::new();
        models.insert(
            "siliconflow-cn/Pro/zai-org/GLM-5".to_string(),
            ModelPricing {
                input: Decimal::ONE,
                output: Decimal::new(2, 0),
                cache_write: Decimal::ONE,
                cache_read: Decimal::new(1, 1),
            },
        );
        let catalog = super::PricingCatalog {
            models,
            cache_path: PathBuf::from("/tmp/models.json"),
            refresh_needed: false,
            availability: super::PricingAvailability::Cached,
            load_notice: None,
        };
        let event = UsageEvent {
            session_id: "ses".to_string(),
            parent_session_id: None,
            session_title: None,
            session_started_at: None,
            session_archived_at: None,
            project_name: None,
            project_path: None,
            provider_id: Some("siliconflow-cn".to_string()),
            model_id: "Pro/zai-org/GLM-5".to_string(),
            agent: None,
            finish_reason: None,
            tokens: TokenUsage::default(),
            created_at: None,
            completed_at: None,
            stored_cost_usd: None,
        };
        let mismatched_case = UsageEvent {
            model_id: "pro/zai-org/glm-5".to_string(),
            ..event.clone()
        };

        assert!(catalog.lookup_for_event(&event).is_some());
        assert!(catalog.lookup_for_event(&mismatched_case).is_none());
    }

    #[test]
    fn fills_cache_fallbacks() {
        let pricing = ModelPricing {
            input: Decimal::new(3, 0),
            output: Decimal::new(15, 0),
            cache_write: Decimal::ZERO,
            cache_read: Decimal::ZERO,
        }
        .with_fallbacks();

        assert_eq!(pricing.cache_write, Decimal::new(3, 0));
        assert_eq!(pricing.cache_read, Decimal::new(3, 0) * Decimal::new(1, 1));
    }

    #[test]
    fn maps_models_dev_root() {
        let mapped = map_models_root_to_local(
            "",
            &json!({
                "openai": {
                    "id": "openai",
                    "models": {
                        "gpt-5": {
                            "cost": { "input": 1, "output": 2, "cache_read": 0.1, "cache_write": 0.2 },
                            "limit": { "context": 1000, "output": 100 }
                        }
                    }
                }
            }),
        );

        assert_eq!(mapped.get("openai/gpt-5").unwrap().input, Decimal::ONE);
    }

    #[test]
    fn provider_lookup_does_not_fall_back_to_bare_model() {
        let mut models = BTreeMap::new();
        models.insert(
            "anthropic/claude-sonnet-4.5".to_string(),
            ModelPricing {
                input: Decimal::ONE,
                output: Decimal::new(2, 0),
                cache_write: Decimal::ONE,
                cache_read: Decimal::new(1, 1),
            },
        );
        let catalog = super::PricingCatalog {
            models,
            cache_path: PathBuf::from("/tmp/models.json"),
            refresh_needed: false,
            availability: super::PricingAvailability::Cached,
            load_notice: None,
        };
        let event = UsageEvent {
            session_id: "ses".to_string(),
            parent_session_id: None,
            session_title: None,
            session_started_at: None,
            session_archived_at: None,
            project_name: None,
            project_path: None,
            provider_id: Some("openai".to_string()),
            model_id: "claude-sonnet-4.5".to_string(),
            agent: None,
            finish_reason: None,
            tokens: TokenUsage::default(),
            created_at: None,
            completed_at: None,
            stored_cost_usd: None,
        };

        assert!(catalog.lookup_for_event(&event).is_none());
    }

    #[test]
    fn missing_provider_does_not_fall_back_to_bare_model() {
        let mut models = BTreeMap::new();
        models.insert(
            "claude-sonnet-4.5".to_string(),
            ModelPricing {
                input: Decimal::ONE,
                output: Decimal::new(2, 0),
                cache_write: Decimal::ONE,
                cache_read: Decimal::new(1, 1),
            },
        );
        let catalog = super::PricingCatalog {
            models,
            cache_path: PathBuf::from("/tmp/models.json"),
            refresh_needed: false,
            availability: super::PricingAvailability::Cached,
            load_notice: None,
        };
        let event = UsageEvent {
            session_id: "ses".to_string(),
            parent_session_id: None,
            session_title: None,
            session_started_at: None,
            session_archived_at: None,
            project_name: None,
            project_path: None,
            provider_id: None,
            model_id: "claude-sonnet-4.5".to_string(),
            agent: None,
            finish_reason: None,
            tokens: TokenUsage::default(),
            created_at: None,
            completed_at: None,
            stored_cost_usd: None,
        };

        assert!(catalog.lookup_for_event(&event).is_none());
    }

    #[test]
    fn parses_json_numbers_without_using_f64() {
        let model = serde_json::from_str::<serde_json::Value>(
            r#"{"cost":{"input":0.0000003,"output":0.0000004}}"#,
        )
        .unwrap();

        let pricing = super::pricing_from_model(&model).unwrap();

        assert_eq!(pricing.input, Decimal::new(3, 7));
        assert_eq!(pricing.output, Decimal::new(4, 7));
    }

    #[test]
    fn malformed_project_opencode_jsonc_produces_non_fatal_load_notice() {
        let dir = unique_temp_dir("pricing-malformed-jsonc");
        let cache_path = dir.join("models.json");
        let bad_jsonc = dir.join("opencode.jsonc");
        fs::write(&bad_jsonc, "{ invalid jsonc ").unwrap();

        let overrides = opencode_config::load_pricing_overrides_from_paths(&[bad_jsonc]);
        let catalog = PricingCatalog::load_with_overrides(cache_path.clone(), overrides, vec![]);

        assert_eq!(catalog.availability, PricingAvailability::Empty);
        let notice = catalog
            .load_notice
            .as_deref()
            .expect("malformed opencode.jsonc should produce a load_notice");
        assert!(
            notice.contains("opencode.jsonc"),
            "unexpected notice: {notice}"
        );

        // Also combines cleanly when cached models.json is corrupt too.
        fs::write(&cache_path, b"not-json").unwrap();
        let overrides =
            opencode_config::load_pricing_overrides_from_paths(&[dir.join("opencode.jsonc")]);
        let refreshed = PricingCatalog::from_sources_with_overrides(
            cache_path.clone(),
            BTreeMap::new(),
            overrides.clone(),
            vec![],
        );
        assert!(
            refreshed
                .load_notice
                .as_deref()
                .is_some_and(|n| n.contains("opencode.jsonc"))
        );

        let combined = PricingCatalog::load_with_overrides(cache_path, overrides, vec![]);
        let combined_notice = combined
            .load_notice
            .as_deref()
            .expect("combined notice should be present");
        assert!(
            combined_notice.contains("Failed to load cached pricing")
                && combined_notice.contains("opencode.jsonc"),
            "unexpected combined notice: {combined_notice}"
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_fresh_but_corrupt_cache_marks_the_catalog_for_refresh() {
        // The file exists and is younger than the TTL, but it will not parse: the
        // dashboard must fetch the remote catalog instead of waiting out the hour.
        let dir = unique_temp_dir("pricing-corrupt-fresh");
        let cache_path = dir.join("models.json");
        fs::write(&cache_path, b"not-json").unwrap();

        let catalog = PricingCatalog::load_with_overrides(
            cache_path.clone(),
            opencode_config::PricingOverrides::default(),
            vec![],
        );

        assert!(
            catalog.refresh_needed,
            "a failed load must force a refresh, not wait out the TTL"
        );
        assert_eq!(catalog.availability, PricingAvailability::Empty);
        assert!(
            catalog
                .load_notice
                .as_deref()
                .is_some_and(|notice| notice.contains("Failed to load cached pricing")),
            "the load notice is still reported"
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_fresh_cache_that_parses_to_no_entries_marks_the_catalog_for_refresh() {
        let dir = unique_temp_dir("pricing-empty-fresh");
        let cache_path = dir.join("models.json");
        fs::write(&cache_path, b"{}").unwrap();

        let catalog = PricingCatalog::load_with_overrides(
            cache_path.clone(),
            opencode_config::PricingOverrides::default(),
            vec![],
        );

        assert!(
            catalog.refresh_needed,
            "an empty catalog must force a refresh"
        );
        assert_eq!(catalog.availability, PricingAvailability::Empty);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_fresh_cache_with_entries_does_not_mark_the_catalog_for_refresh() {
        let dir = unique_temp_dir("pricing-fresh-ok");
        let cache_path = dir.join("models.json");
        let mut models = BTreeMap::new();
        models.insert(
            "openai/gpt-5".to_string(),
            ModelPricing {
                input: Decimal::ONE,
                output: Decimal::new(2, 0),
                cache_write: Decimal::ONE,
                cache_read: Decimal::new(1, 1),
            },
        );
        persist_cached_models(&cache_path, &models).unwrap();

        let catalog = PricingCatalog::load_with_overrides(
            cache_path.clone(),
            opencode_config::PricingOverrides::default(),
            vec![],
        );

        assert!(!catalog.refresh_needed);
        assert_eq!(catalog.availability, PricingAvailability::Cached);
        assert!(catalog.load_notice.is_none());

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn persist_cached_models_uses_pid_scoped_temp_file() {
        let dir = unique_temp_dir("models-pid-tmp");
        let cache_path = dir.join("models.json");
        let expected_temp = temp_cache_path(&cache_path);
        assert_eq!(
            expected_temp.file_name().and_then(|name| name.to_str()),
            Some(format!("models.{}.tmp", std::process::id()).as_str())
        );

        let fixed_tmp = dir.join("models.tmp");
        fs::write(&fixed_tmp, b"other-process").unwrap();

        let mut models = BTreeMap::new();
        models.insert(
            "openai/gpt-5".to_string(),
            ModelPricing {
                input: Decimal::ONE,
                output: Decimal::new(2, 0),
                cache_write: Decimal::ONE,
                cache_read: Decimal::new(1, 1),
            },
        );

        persist_cached_models(&cache_path, &models).unwrap();

        assert!(!expected_temp.exists());
        assert_eq!(fs::read(&fixed_tmp).unwrap(), b"other-process");
        assert_eq!(load_cached_models(&cache_path).unwrap(), models);

        let _ = fs::remove_dir_all(dir);
    }
}
