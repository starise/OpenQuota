use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use thiserror::Error;

use super::{ModelRates, PricingCatalog, RateTier};

#[derive(Debug, Error)]
pub enum PricingCodecError {
    #[error("Pricing feed is not a JSON object.")]
    NotAnObject,
    #[error("Pricing feed contained no usable model entries.")]
    NoUsableEntries,
    #[error("Pricing feed is invalid JSON.")]
    InvalidJson(#[from] serde_json::Error),
}

pub fn catalog_from_litellm(data: &[u8]) -> Result<PricingCatalog, PricingCodecError> {
    let root = serde_json::from_slice::<Value>(data)?;
    let root = root.as_object().ok_or(PricingCodecError::NotAnObject)?;
    let mut entries = HashMap::new();
    for (key, value) in root {
        let Some(entry) = value.as_object() else {
            continue;
        };
        let (Some(input), Some(output)) = (
            number(entry.get("input_cost_per_token")),
            number(entry.get("output_cost_per_token")),
        ) else {
            continue;
        };
        let mut rates = ModelRates::new(input * 1_000_000.0, output * 1_000_000.0);
        rates.cache_write_per_million =
            number(entry.get("cache_creation_input_token_cost")).unwrap_or(input) * 1_000_000.0;
        let cache_read = number(entry.get("cache_read_input_token_cost"));
        rates.cache_read_per_million = cache_read.unwrap_or(input * 0.1) * 1_000_000.0;
        rates.cache_read_is_explicit = cache_read.is_some();
        rates = rates.with_tiers(litellm_tiers(entry));
        rates.fast_multiplier = entry
            .get("provider_specific_entry")
            .and_then(Value::as_object)
            .and_then(|specific| number(specific.get("fast")))
            .unwrap_or(1.0);
        entries.insert(key.clone(), rates);
    }
    if entries.is_empty() {
        return Err(PricingCodecError::NoUsableEntries);
    }
    Ok(PricingCatalog {
        entries,
        retrieved_at: None,
    })
}

pub fn catalog_from_models_dev(data: &[u8]) -> Result<PricingCatalog, PricingCodecError> {
    let root = serde_json::from_slice::<Value>(data)?;
    let root = root.as_object().ok_or(PricingCodecError::NotAnObject)?;
    let mut providers = root.keys().collect::<Vec<_>>();
    providers.sort();
    let mut entries = HashMap::new();
    for provider_name in providers {
        let Some(models) = root[provider_name].get("models").and_then(Value::as_object) else {
            continue;
        };
        for (model_id, value) in models {
            if entries.contains_key(model_id) {
                continue;
            }
            let Some(cost) = value.get("cost").and_then(Value::as_object) else {
                continue;
            };
            let (Some(input), Some(output)) =
                (number(cost.get("input")), number(cost.get("output")))
            else {
                continue;
            };
            let mut rates = ModelRates::new(input, output);
            rates.cache_write_per_million = number(cost.get("cache_write")).unwrap_or(input);
            let cache_read = number(cost.get("cache_read"));
            rates.cache_read_per_million = cache_read.unwrap_or(input * 0.1);
            rates.cache_read_is_explicit = cache_read.is_some();
            let rates = rates.with_tiers(models_dev_tiers(cost));
            entries.insert(model_id.clone(), rates);
        }
    }
    if entries.is_empty() {
        return Err(PricingCodecError::NoUsableEntries);
    }
    Ok(PricingCatalog {
        entries,
        retrieved_at: None,
    })
}

/// Reads LiteLLM keys such as `input_cost_per_token_above_100k_tokens`. Keys with a further
/// suffix (`_batches`, `_priority`, `_above_1hr`, ...) describe other service tiers and are skipped.
fn litellm_tiers(entry: &Map<String, Value>) -> Vec<RateTier> {
    const BUCKETS: [&str; 4] = [
        "input_cost_per_token",
        "output_cost_per_token",
        "cache_creation_input_token_cost",
        "cache_read_input_token_cost",
    ];
    let mut tiers = BTreeMap::<u64, RateTier>::new();
    for (key, value) in entry {
        let Some((bucket, threshold)) = BUCKETS.iter().enumerate().find_map(|(bucket, name)| {
            let thousands = key
                .strip_prefix(name)?
                .strip_prefix("_above_")?
                .strip_suffix("k_tokens")?;
            if thousands.is_empty() || !thousands.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            Some((bucket, thousands.parse::<u64>().ok()?.checked_mul(1_000)?))
        }) else {
            continue;
        };
        let Some(rate) = number(Some(value)).map(|rate| rate * 1_000_000.0) else {
            continue;
        };
        let tier = tiers
            .entry(threshold)
            .or_insert_with(|| RateTier::new(threshold));
        *match bucket {
            0 => &mut tier.input_per_million,
            1 => &mut tier.output_per_million,
            2 => &mut tier.cache_write_per_million,
            _ => &mut tier.cache_read_per_million,
        } = Some(rate);
    }
    tiers.into_values().collect()
}

/// Reads models.dev `cost.tiers` entries of type `context`, whose `size` is the prompt size the
/// tier applies above.
fn models_dev_tiers(cost: &Map<String, Value>) -> Vec<RateTier> {
    let Some(tiers) = cost.get("tiers").and_then(Value::as_array) else {
        return Vec::new();
    };
    tiers
        .iter()
        .filter_map(|tier| {
            let condition = tier.get("tier")?;
            if condition.get("type").and_then(Value::as_str) != Some("context") {
                return None;
            }
            Some(RateTier {
                input_per_million: number(tier.get("input")),
                output_per_million: number(tier.get("output")),
                cache_write_per_million: number(tier.get("cache_write")),
                cache_read_per_million: number(tier.get("cache_read")),
                ..RateTier::new(condition.get("size")?.as_u64()?)
            })
        })
        .collect()
}

fn number(value: Option<&Value>) -> Option<f64> {
    value?.as_f64()
}

#[derive(Debug, Serialize, Deserialize)]
struct CompactCatalog {
    #[serde(default)]
    retrieved_at: Option<String>,
    models: BTreeMap<String, CompactModel>,
}

#[derive(Debug, Serialize, Deserialize)]
struct CompactModel {
    i: f64,
    o: f64,
    cw: f64,
    cr: f64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    t: Vec<CompactTier>,
    // Cache files written before `t` held only the 200k tier in these fields.
    #[serde(default, skip_serializing)]
    ia: Option<f64>,
    #[serde(default, skip_serializing)]
    oa: Option<f64>,
    #[serde(default, skip_serializing)]
    cwa: Option<f64>,
    #[serde(default, skip_serializing)]
    cra: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fast: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cre: Option<bool>,
}

#[derive(Debug, Serialize, Deserialize)]
struct CompactTier {
    a: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    i: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    o: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cw: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cr: Option<f64>,
}

pub fn catalog_from_compact(data: &[u8]) -> Result<PricingCatalog, PricingCodecError> {
    let file = serde_json::from_slice::<CompactCatalog>(data)?;
    let entries = file
        .models
        .into_iter()
        .map(|(key, model)| {
            let legacy_tier = RateTier {
                input_per_million: model.ia,
                output_per_million: model.oa,
                cache_write_per_million: model.cwa,
                cache_read_per_million: model.cra,
                ..RateTier::new(200_000)
            };
            let tiers = model.t.into_iter().map(|tier| RateTier {
                above_prompt_tokens: tier.a,
                input_per_million: tier.i,
                output_per_million: tier.o,
                cache_write_per_million: tier.cw,
                cache_read_per_million: tier.cr,
            });
            let rates = ModelRates {
                input_per_million: model.i,
                output_per_million: model.o,
                cache_write_per_million: model.cw,
                cache_read_per_million: model.cr,
                tiers: Vec::new(),
                cache_read_is_explicit: model.cre.unwrap_or(true),
                fast_multiplier: model.fast.unwrap_or(1.0),
            }
            .with_tiers(std::iter::once(legacy_tier).chain(tiers));
            (key, rates)
        })
        .collect::<HashMap<_, _>>();
    Ok(PricingCatalog {
        entries,
        retrieved_at: file.retrieved_at,
    })
}

pub fn compact_data(catalog: &PricingCatalog) -> Result<Vec<u8>, PricingCodecError> {
    let models = catalog
        .entries
        .iter()
        .map(|(key, rates)| {
            (
                key.clone(),
                CompactModel {
                    i: rates.input_per_million,
                    o: rates.output_per_million,
                    cw: rates.cache_write_per_million,
                    cr: rates.cache_read_per_million,
                    t: rates
                        .tiers
                        .iter()
                        .map(|tier| CompactTier {
                            a: tier.above_prompt_tokens,
                            i: tier.input_per_million,
                            o: tier.output_per_million,
                            cw: tier.cache_write_per_million,
                            cr: tier.cache_read_per_million,
                        })
                        .collect(),
                    ia: None,
                    oa: None,
                    cwa: None,
                    cra: None,
                    fast: (rates.fast_multiplier != 1.0).then_some(rates.fast_multiplier),
                    cre: (!rates.cache_read_is_explicit).then_some(false),
                },
            )
        })
        .collect::<BTreeMap<_, _>>();
    Ok(serde_json::to_vec(&CompactCatalog {
        retrieved_at: catalog.retrieved_at.clone(),
        models,
    })?)
}

#[cfg(test)]
mod tests {
    use super::{catalog_from_litellm, catalog_from_models_dev, compact_data};
    use crate::pricing::TokenBreakdown;

    #[test]
    fn parses_litellm_defaults_and_round_trips_compact_data() {
        let feed = br#"{"model":{"input_cost_per_token":0.000003,"output_cost_per_token":0.000015,"provider_specific_entry":{"fast":6}}}"#;
        let catalog = catalog_from_litellm(feed).unwrap();
        let rates = &catalog.entries["model"];
        assert_eq!(rates.input_per_million, 3.0);
        assert_eq!(rates.cache_write_per_million, 3.0);
        assert!((rates.cache_read_per_million - 0.3).abs() < 0.000_001);
        assert!(!rates.cache_read_is_explicit);
        assert_eq!(rates.fast_multiplier, 6.0);
        let compact = compact_data(&catalog).unwrap();
        assert_eq!(super::catalog_from_compact(&compact).unwrap(), catalog);
    }

    #[test]
    fn models_dev_uses_first_provider_in_name_order() {
        let feed = br#"{"z":{"models":{"shared":{"cost":{"input":9,"output":9}}}},"a":{"models":{"shared":{"cost":{"input":1,"output":2}}}}}"#;
        let catalog = catalog_from_models_dev(feed).unwrap();
        assert_eq!(catalog.entries["shared"].input_per_million, 1.0);
        assert!(!catalog.entries["shared"].cache_read_is_explicit);
    }

    const HAIKU_5_5_LITELLM: &[u8] = br#"{"claude-haiku-5-5":{
        "input_cost_per_token":1e-07,"output_cost_per_token":5e-07,
        "cache_creation_input_token_cost":1.25e-07,"cache_read_input_token_cost":1e-08,
        "input_cost_per_token_above_100k_tokens":5e-07,
        "output_cost_per_token_above_100k_tokens":2.5e-06,
        "cache_creation_input_token_cost_above_100k_tokens":6.25e-07,
        "cache_read_input_token_cost_above_100k_tokens":5e-08,
        "input_cost_per_token_above_100k_tokens_batches":2.5e-07}}"#;
    const HAIKU_5_5_MODELS_DEV: &[u8] = br#"{"anthropic":{"models":{"claude-haiku-5-5":{
        "cost":{"input":0.1,"output":0.5,"cache_read":0.01,"cache_write":0.125,
        "tiers":[{"input":0.5,"output":2.5,"cache_read":0.05,"cache_write":0.625,
        "tier":{"type":"context","size":100000}}]}}}}}"#;

    fn uncached_input_cost(catalog: &super::PricingCatalog, model: &str, input: u64) -> f64 {
        catalog.entries[model].cost_dollars(
            TokenBreakdown {
                input,
                ..TokenBreakdown::default()
            },
            true,
        )
    }

    #[test]
    fn haiku_5_5_prompt_above_100k_uses_the_published_tier_in_both_catalogs() {
        // Claude Haiku 5.5 overview: $0.10 / MTok up to 100,000 prompt tokens, $0.50 above.
        for catalog in [
            catalog_from_litellm(HAIKU_5_5_LITELLM).unwrap(),
            catalog_from_models_dev(HAIKU_5_5_MODELS_DEV).unwrap(),
        ] {
            let round_tripped =
                super::catalog_from_compact(&compact_data(&catalog).unwrap()).unwrap();
            for catalog in [&catalog, &round_tripped] {
                let below = uncached_input_cost(catalog, "claude-haiku-5-5", 100_000);
                let above = uncached_input_cost(catalog, "claude-haiku-5-5", 150_000);
                assert!((below - 0.01).abs() < 0.000_001, "{below}");
                assert!((above - 0.075).abs() < 0.000_001, "{above}");
            }
        }
    }

    #[test]
    fn several_tiers_select_the_highest_threshold_below_the_prompt() {
        let litellm = br#"{"m":{"input_cost_per_token":1e-06,"output_cost_per_token":2e-06,
            "input_cost_per_token_above_32k_tokens":2e-06,
            "input_cost_per_token_above_256k_tokens":4e-06}}"#;
        let models_dev = br#"{"p":{"models":{"m":{"cost":{"input":1,"output":2,"tiers":[
            {"input":4,"output":2,"tier":{"type":"context","size":256000}},
            {"input":2,"output":2,"tier":{"type":"context","size":32000}}]}}}}}"#;
        for catalog in [
            catalog_from_litellm(litellm).unwrap(),
            catalog_from_models_dev(models_dev).unwrap(),
        ] {
            let catalog = super::catalog_from_compact(&compact_data(&catalog).unwrap()).unwrap();
            assert!((uncached_input_cost(&catalog, "m", 32_000) - 0.032).abs() < 0.000_001);
            assert!((uncached_input_cost(&catalog, "m", 100_000) - 0.2).abs() < 0.000_001);
            assert!((uncached_input_cost(&catalog, "m", 300_000) - 1.2).abs() < 0.000_001);
        }
    }

    #[test]
    fn legacy_compact_200k_fields_load_as_a_200k_tier() {
        let legacy = br#"{"models":{"m":{"i":3,"o":15,"cw":3.75,"cr":0.3,"ia":6,"oa":22.5}}}"#;
        let catalog = super::catalog_from_compact(legacy).unwrap();

        assert!((uncached_input_cost(&catalog, "m", 200_000) - 0.6).abs() < 0.000_001);
        assert!((uncached_input_cost(&catalog, "m", 200_001) - 1.200_006).abs() < 0.000_001);
    }

    #[test]
    fn legacy_compact_catalog_treats_unmarked_cache_read_as_explicit() {
        let legacy = br#"{"models":{"gpt-test":{"i":5,"o":30,"cw":5,"cr":0.5}}}"#;
        let catalog = super::catalog_from_compact(legacy).unwrap();

        assert!(catalog.entries["gpt-test"].cache_read_is_explicit);
    }
}
