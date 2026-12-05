use std::{collections::HashMap, sync::Mutex};

use super::{ModelRates, PricingCatalog, PricingSupplement, TokenBreakdown};

pub struct ModelPricing {
    pub supplement: PricingSupplement,
    pub primary: PricingCatalog,
    pub secondary: PricingCatalog,
    retained: PricingCatalog,
    memo: Mutex<HashMap<String, Option<ModelRates>>>,
}

impl ModelPricing {
    #[cfg(test)]
    pub fn new(
        supplement: PricingSupplement,
        primary: PricingCatalog,
        secondary: PricingCatalog,
    ) -> Self {
        Self::with_retained(supplement, primary, secondary, PricingCatalog::default())
    }

    pub(crate) fn with_retained(
        supplement: PricingSupplement,
        primary: PricingCatalog,
        secondary: PricingCatalog,
        retained: PricingCatalog,
    ) -> Self {
        Self {
            supplement,
            primary,
            secondary,
            retained,
            memo: Mutex::new(HashMap::new()),
        }
    }

    pub fn resolve(&self, model: &str) -> Option<ModelRates> {
        if let Some(cached) = self
            .memo
            .lock()
            .ok()
            .and_then(|memo| memo.get(model).cloned())
        {
            return cached;
        }
        let resolved = self.resolve_uncached(model);
        if let Ok(mut memo) = self.memo.lock() {
            memo.insert(model.to_owned(), resolved.clone());
        }
        resolved
    }

    pub fn estimated_cost_dollars(
        &self,
        model: &str,
        tokens: TokenBreakdown,
        apply_long_context_rates: bool,
    ) -> Option<f64> {
        Some(
            self.resolve(model)?
                .cost_dollars(tokens, apply_long_context_rates),
        )
    }

    /// Returns the stable display family used for provider exports that contain one slug per model
    /// variant. Alias rules are the same source of truth used for pricing; fast variants fold into
    /// their base family without guessing at otherwise unknown names.
    pub fn display_family(&self, model: &str) -> String {
        let canonical = self.supplement.canonical_name(model).unwrap_or(model);
        canonical
            .strip_suffix("-fast")
            .filter(|base| !base.is_empty())
            .unwrap_or(canonical)
            .to_owned()
    }

    fn resolve_uncached(&self, model: &str) -> Option<ModelRates> {
        let canonical = self.supplement.canonical_name(model).unwrap_or(model);
        let names = [Some(canonical), (canonical != model).then_some(model)];
        let names = names.into_iter().flatten();
        names
            .clone()
            .find_map(|name| self.exact_current(name))
            .or_else(|| {
                names
                    .clone()
                    .find_map(|name| self.retained.find_exact(name).map(|(_, rates)| rates))
            })
            .or_else(|| names.clone().find_map(|name| self.derived_or_fuzzy(name)))
    }

    fn exact_current(&self, name: &str) -> Option<ModelRates> {
        self.supplement.pricing.get(name).cloned().or_else(|| {
            self.primary
                .find_exact(name)
                .or_else(|| self.secondary.find_exact(name))
                .map(|(_, rates)| rates)
        })
    }

    fn derived_or_fuzzy(&self, name: &str) -> Option<ModelRates> {
        if let Some(rates) = self.fast_variant(name) {
            return Some(rates);
        }
        if name.ends_with("-fast") {
            return None;
        }
        self.primary.find_fuzzy(name).map(|(_, rates)| rates)
    }

    fn fast_variant(&self, name: &str) -> Option<ModelRates> {
        let base = name.strip_suffix("-fast")?;
        if base.is_empty() {
            return None;
        }
        let (key, rates) = self.base_entry(base)?;
        let multiplier = if rates.fast_multiplier != 1.0 {
            rates.fast_multiplier
        } else {
            self.supplement
                .fast_multiplier(key)
                .or_else(|| self.supplement.fast_multiplier(base))?
        };
        Some(rates.scaled(multiplier))
    }

    fn base_entry<'a>(&'a self, base: &'a str) -> Option<(&'a str, ModelRates)> {
        if let Some(rates) = self.supplement.pricing.get(base) {
            return Some((base, rates.clone()));
        }
        self.primary
            .find_exact(base)
            .or_else(|| self.secondary.find_exact(base))
            .or_else(|| self.retained.find_exact(base))
            .or_else(|| self.primary.find_fuzzy(base))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::ModelPricing;
    use crate::pricing::{ModelRates, PricingCatalog, PricingSupplement, TokenBreakdown};

    fn rates(input: f64, output: f64) -> ModelRates {
        ModelRates::new(input, output)
    }

    fn pricing(
        supplement: Option<&str>,
        primary: &[(&str, ModelRates)],
        secondary: &[(&str, ModelRates)],
    ) -> ModelPricing {
        ModelPricing::new(
            supplement
                .map(|json| PricingSupplement::decode(json.as_bytes()).unwrap())
                .unwrap_or_default(),
            PricingCatalog {
                entries: primary
                    .iter()
                    .map(|(name, rates)| ((*name).to_owned(), rates.clone()))
                    .collect::<HashMap<_, _>>(),
                retrieved_at: None,
            },
            PricingCatalog {
                entries: secondary
                    .iter()
                    .map(|(name, rates)| ((*name).to_owned(), rates.clone()))
                    .collect::<HashMap<_, _>>(),
                retrieved_at: None,
            },
        )
    }

    #[test]
    fn supplement_alias_and_precedence_follow_contract() {
        let supplement = r#"{
          "pricing":{"auto":{"input_per_million":1.25,"output_per_million":6}},
          "alias_rules":[{"pattern":"^claude-4\\.5-sonnet(?:-thinking)?$","canonical":"claude-sonnet-4-5"}]
        }"#;
        let model_pricing = pricing(
            Some(supplement),
            &[
                ("auto", rates(99.0, 99.0)),
                ("claude-sonnet-4-5", rates(3.0, 15.0)),
            ],
            &[],
        );
        assert_eq!(
            model_pricing.resolve("auto").unwrap().input_per_million,
            1.25
        );
        assert_eq!(
            model_pricing
                .resolve("claude-4.5-sonnet-thinking")
                .unwrap()
                .input_per_million,
            3.0
        );
    }

    #[test]
    fn alias_miss_falls_back_to_raw_name() {
        let supplement =
            r#"{"pricing":{},"alias_rules":[{"pattern":"^gpt-x$","canonical":"missing"}]}"#;
        let model_pricing = pricing(Some(supplement), &[("gpt-x", rates(1.0, 2.0))], &[]);
        assert_eq!(
            model_pricing.resolve("gpt-x").unwrap().input_per_million,
            1.0
        );
    }

    #[test]
    fn current_exact_raw_name_beats_a_retained_alias_target() {
        let supplement =
            r#"{"pricing":{},"alias_rules":[{"pattern":"^raw-model$","canonical":"old-model"}]}"#;
        let mut model_pricing = pricing(Some(supplement), &[("raw-model", rates(2.0, 4.0))], &[]);
        model_pricing
            .retained
            .entries
            .insert("old-model".into(), rates(1.0, 2.0));
        assert_eq!(model_pricing.resolve("raw-model"), Some(rates(2.0, 4.0)));
    }

    #[test]
    fn fast_variant_requires_a_multiplier_or_secondary_exact_rate() {
        let no_multiplier = pricing(None, &[("gpt-9", rates(1.0, 2.0))], &[]);
        assert!(no_multiplier.resolve("gpt-9-fast").is_none());

        let supplement = r#"{"pricing":{},"fast_multipliers":{"gpt-5.5":2.5},"alias_rules":[]}"#;
        let with_multiplier = pricing(
            Some(supplement),
            &[("gpt-5.5-20260423", rates(5.0, 30.0))],
            &[],
        );
        assert_eq!(
            with_multiplier
                .resolve("gpt-5.5-fast")
                .unwrap()
                .input_per_million,
            12.5
        );

        let secondary = pricing(
            None,
            &[("gpt-9", rates(1.0, 2.0))],
            &[("gpt-9-fast", rates(2.5, 5.0))],
        );
        assert_eq!(
            secondary.resolve("gpt-9-fast").unwrap().input_per_million,
            2.5
        );
    }

    #[test]
    fn unknown_model_cost_is_none() {
        let model_pricing = pricing(None, &[], &[]);
        assert!(model_pricing
            .estimated_cost_dollars(
                "mystery",
                TokenBreakdown {
                    input: 100,
                    ..TokenBreakdown::default()
                },
                true,
            )
            .is_none());
    }

    #[test]
    fn secondary_catalog_is_exact_only() {
        let model_pricing = pricing(
            None,
            &[],
            &[("provider/secondary-model-20260715", rates(1.0, 2.0))],
        );
        assert!(model_pricing
            .resolve("provider/secondary-model-20260715")
            .is_some());
        assert!(model_pricing.resolve("secondary-model").is_none());
    }

    #[test]
    fn exact_secondary_model_beats_a_primary_variant() {
        let model_pricing = pricing(
            None,
            &[("gateway/grok-3-mini-fast", rates(0.6, 4.0))],
            &[("grok-3", rates(3.0, 15.0))],
        );
        let resolved = model_pricing.resolve("grok-3").unwrap();
        assert_eq!(
            (resolved.input_per_million, resolved.output_per_million),
            (3.0, 15.0)
        );
    }
}
