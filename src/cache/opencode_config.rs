use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::cache::errors::{Error, Result};
use crate::cache::models_cache::{ModelPricing, map_models_root_to_local};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct PricingOverrides {
    pub models: BTreeMap<String, ModelPricing>,
    pub warnings: Vec<String>,
}

pub fn load_pricing_overrides() -> Result<PricingOverrides> {
    let paths = candidate_config_paths()?;
    Ok(load_pricing_overrides_from_paths(&paths))
}

pub(crate) fn load_pricing_overrides_from_paths(paths: &[PathBuf]) -> PricingOverrides {
    let mut warnings = Vec::new();
    let merged = load_merged_config(paths, &mut warnings);
    PricingOverrides {
        models: extract_pricing_overrides(&merged),
        warnings,
    }
}

fn load_merged_config(paths: &[PathBuf], warnings: &mut Vec<String>) -> Value {
    let mut merged = Value::Object(serde_json::Map::new());
    for path in paths {
        match read_config_if_exists(path) {
            Ok(Some(config)) => merge_json(&mut merged, config),
            Ok(None) => {}
            Err(err) => warnings.push(format!("Ignored OpenCode pricing overrides: {err}")),
        }
    }
    merged
}

fn candidate_config_paths() -> Result<Vec<PathBuf>> {
    let mut paths = Vec::new();

    if let Some(path) = dirs::config_dir() {
        paths.push(path.join("opencode").join("opencode.json"));
        paths.push(path.join("opencode").join("opencode.jsonc"));
    }

    // OpenCode keeps its global config under ~/.config/opencode on every platform, which
    // is not dirs::config_dir() on Windows, where it points at %APPDATA%. The database
    // discovery reads from ~/.local/share for the same reason.
    if let Some(home) = dirs::home_dir() {
        paths.push(home.join(".config").join("opencode").join("opencode.json"));
        paths.push(home.join(".config").join("opencode").join("opencode.jsonc"));
    }

    if let Some(custom) = env::var_os("OPENCODE_CONFIG") {
        paths.push(PathBuf::from(custom));
    }

    if let Some(project) = discover_project_config_path()? {
        paths.push(project);
    }

    // On Linux dirs::config_dir() already is ~/.config, so the two sets can coincide.
    let mut seen = std::collections::HashSet::new();
    paths.retain(|path| seen.insert(path.clone()));

    Ok(paths)
}

fn discover_project_config_path() -> Result<Option<PathBuf>> {
    let current = env::current_dir().map_err(|e| Error::CurrentDir { source: e })?;
    Ok(discover_project_config_path_in(&current))
}

fn discover_project_config_path_in(start_dir: &Path) -> Option<PathBuf> {
    let mut current = start_dir.to_path_buf();

    loop {
        for name in ["opencode.json", "opencode.jsonc"] {
            let candidate = current.join(name);
            if candidate.exists() {
                return Some(candidate);
            }
        }

        if current.join(".git").exists() {
            return None;
        }

        let parent = current.parent()?;
        current = parent.to_path_buf();
    }
}

fn read_config_if_exists(path: &Path) -> Result<Option<Value>> {
    if !path.exists() {
        return Ok(None);
    }

    let contents = fs::read_to_string(path).map_err(|e| Error::ConfigRead {
        path: path.to_path_buf(),
        source: e,
    })?;
    let value = json5::from_str::<Value>(&contents).map_err(|e| Error::ConfigParse {
        path: path.to_path_buf(),
        source: e,
    })?;
    Ok(Some(value))
}

fn merge_json(base: &mut Value, overlay: Value) {
    match (base, overlay) {
        (Value::Object(base_map), Value::Object(overlay_map)) => {
            for (key, value) in overlay_map {
                match base_map.get_mut(&key) {
                    Some(base_value) => merge_json(base_value, value),
                    None => {
                        base_map.insert(key, value);
                    }
                }
            }
        }
        (base_slot, overlay_value) => {
            *base_slot = overlay_value;
        }
    }
}

fn extract_pricing_overrides(config: &Value) -> BTreeMap<String, ModelPricing> {
    let Some(provider_map) = config.get("provider").and_then(Value::as_object) else {
        return BTreeMap::new();
    };

    let mut result = BTreeMap::new();
    for (provider_id, provider_value) in provider_map {
        let Some(models_root) = provider_value.get("models") else {
            continue;
        };

        let models = map_models_root_to_local(provider_id, models_root);
        for (key, value) in models {
            result.insert(key, value);
        }
    }

    result
}

#[cfg(test)]
mod tests {
    use super::{
        candidate_config_paths, discover_project_config_path_in, extract_pricing_overrides,
        load_pricing_overrides_from_paths, merge_json,
    };
    use crate::test_support::unique_temp_dir;
    use rust_decimal::Decimal;
    use serde_json::json;
    use std::fs;

    #[test]
    fn looks_for_the_global_config_where_opencode_keeps_it() {
        // OpenCode stores its global config under ~/.config/opencode on Windows too,
        // while dirs::config_dir() points at %APPDATA%. A config the user actually has
        // must be among the candidates, whichever directory that is.
        let paths = candidate_config_paths().unwrap();
        let home = dirs::home_dir().unwrap();
        let expected = [
            home.join(".config").join("opencode").join("opencode.json"),
            home.join(".config").join("opencode").join("opencode.jsonc"),
        ];
        for path in expected {
            assert!(
                paths.contains(&path),
                "missing candidate {path:?} in {paths:?}"
            );
        }
    }

    #[test]
    fn candidate_paths_are_unique() {
        // On Linux dirs::config_dir() is ~/.config, so the two sets coincide there.
        let paths = candidate_config_paths().unwrap();
        let mut seen = std::collections::HashSet::new();
        for path in &paths {
            assert!(seen.insert(path.clone()), "duplicate candidate {path:?}");
        }
    }

    #[test]
    fn merges_nested_objects() {
        let mut base = json!({
            "provider": {
                "openai": {
                    "models": {
                        "gpt-5": { "cost": { "input": 1 } }
                    }
                }
            }
        });
        merge_json(
            &mut base,
            json!({
                "provider": {
                    "openai": {
                        "models": {
                            "gpt-5": { "cost": { "output": 2 } },
                            "gpt-5-mini": { "cost": { "input": 3, "output": 4 } }
                        }
                    }
                }
            }),
        );

        let result = extract_pricing_overrides(&base);
        assert_eq!(result.get("openai/gpt-5").unwrap().input, Decimal::ONE);
        assert_eq!(
            result.get("openai/gpt-5").unwrap().output,
            Decimal::new(2, 0)
        );
        assert_eq!(
            result.get("openai/gpt-5-mini").unwrap().input,
            Decimal::new(3, 0)
        );
    }

    #[test]
    fn malformed_project_opencode_jsonc_emits_warning_without_dropping_valid_overrides() {
        let dir = unique_temp_dir("opencode-config-malformed");
        let global_path = dir.join("global-opencode.json");
        let project_dir = dir.join("project");
        let nested_dir = project_dir.join("src");
        fs::create_dir_all(project_dir.join(".git")).unwrap();
        fs::create_dir_all(&nested_dir).unwrap();
        fs::write(
            &global_path,
            r#"{"provider":{"openai":{"models":{"gpt-5":{"cost":{"input":1,"output":2}}}}}}"#,
        )
        .unwrap();
        let project_config = project_dir.join("opencode.jsonc");
        fs::write(&project_config, "{ \"provider\": { broken jsonc ").unwrap();

        let discovered = discover_project_config_path_in(&nested_dir).unwrap();
        assert_eq!(discovered, project_config);

        let loaded = load_pricing_overrides_from_paths(&[global_path, discovered]);

        assert_eq!(
            loaded.models.get("openai/gpt-5").unwrap().input,
            Decimal::ONE
        );
        assert_eq!(loaded.warnings.len(), 1);
        assert!(
            loaded.warnings[0].contains("opencode.jsonc"),
            "unexpected warning: {}",
            loaded.warnings[0]
        );

        let _ = fs::remove_dir_all(dir);
    }
}
