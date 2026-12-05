#[derive(Debug, Clone, PartialEq)]
pub struct ModelRates {
    pub input_per_million: f64,
    pub output_per_million: f64,
    pub cache_write_per_million: f64,
    pub cache_read_per_million: f64,
    /// Long-context tiers in ascending threshold order. A request whose prompt exceeds a tier's
    /// threshold pays that tier's rates; a bucket the tier omits keeps the next lower rate.
    pub tiers: Vec<RateTier>,
    pub cache_read_is_explicit: bool,
    pub fast_multiplier: f64,
}

/// Rates that apply when the whole prompt is larger than `above_prompt_tokens`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RateTier {
    pub above_prompt_tokens: u64,
    pub input_per_million: Option<f64>,
    pub output_per_million: Option<f64>,
    pub cache_write_per_million: Option<f64>,
    pub cache_read_per_million: Option<f64>,
}

impl RateTier {
    pub fn new(above_prompt_tokens: u64) -> Self {
        Self {
            above_prompt_tokens,
            input_per_million: None,
            output_per_million: None,
            cache_write_per_million: None,
            cache_read_per_million: None,
        }
    }

    pub fn has_rates(&self) -> bool {
        self.input_per_million.is_some()
            || self.output_per_million.is_some()
            || self.cache_write_per_million.is_some()
            || self.cache_read_per_million.is_some()
    }

    fn scaled(self, factor: f64) -> Self {
        let scale = |rate: Option<f64>| rate.map(|rate| rate * factor);
        Self {
            above_prompt_tokens: self.above_prompt_tokens,
            input_per_million: scale(self.input_per_million),
            output_per_million: scale(self.output_per_million),
            cache_write_per_million: scale(self.cache_write_per_million),
            cache_read_per_million: scale(self.cache_read_per_million),
        }
    }
}

impl ModelRates {
    pub fn new(input_per_million: f64, output_per_million: f64) -> Self {
        Self {
            input_per_million,
            output_per_million,
            cache_write_per_million: input_per_million,
            cache_read_per_million: input_per_million * 0.1,
            tiers: Vec::new(),
            cache_read_is_explicit: true,
            fast_multiplier: 1.0,
        }
    }

    /// Sets the tiers, keeping only those with a rate, in ascending threshold order. When a
    /// catalog lists one threshold twice, the last entry wins.
    pub fn with_tiers(mut self, tiers: impl IntoIterator<Item = RateTier>) -> Self {
        let mut tiers = tiers
            .into_iter()
            .filter(RateTier::has_rates)
            .collect::<Vec<_>>();
        tiers.reverse();
        tiers.sort_by_key(|tier| tier.above_prompt_tokens);
        tiers.dedup_by_key(|tier| tier.above_prompt_tokens);
        self.tiers = tiers;
        self
    }

    pub fn scaled(&self, factor: f64) -> Self {
        Self {
            input_per_million: self.input_per_million * factor,
            output_per_million: self.output_per_million * factor,
            cache_write_per_million: self.cache_write_per_million * factor,
            cache_read_per_million: self.cache_read_per_million * factor,
            tiers: self.tiers.iter().map(|tier| tier.scaled(factor)).collect(),
            cache_read_is_explicit: self.cache_read_is_explicit,
            fast_multiplier: 1.0,
        }
    }

    /// Charges cache reads at the input rate of the base price and of every tier.
    pub fn without_cache_discount(&mut self) {
        self.cache_read_per_million = self.input_per_million;
        for tier in &mut self.tiers {
            tier.cache_read_per_million = tier.input_per_million;
        }
    }

    pub fn cost_dollars(&self, tokens: TokenBreakdown, apply_long_context_rates: bool) -> f64 {
        let prompt_tokens = tokens.prompt_tokens();
        let applicable = self
            .tiers
            .iter()
            .filter(|tier| apply_long_context_rates && prompt_tokens > tier.above_prompt_tokens);
        let mut input_rate = self.input_per_million;
        let mut output_rate = self.output_per_million;
        let mut cache_write_rate = self.cache_write_per_million;
        let mut cache_read_rate = self.cache_read_per_million;
        for tier in applicable {
            input_rate = tier.input_per_million.unwrap_or(input_rate);
            output_rate = tier.output_per_million.unwrap_or(output_rate);
            cache_write_rate = tier.cache_write_per_million.unwrap_or(cache_write_rate);
            cache_read_rate = tier.cache_read_per_million.unwrap_or(cache_read_rate);
        }
        let cache_write_1h_rate = input_rate * 2.0;
        let cost = tokens.input as f64 * input_rate
            + tokens.output as f64 * output_rate
            + tokens.cache_write_5m as f64 * cache_write_rate
            + tokens.cache_write_1h as f64 * cache_write_1h_rate
            + tokens.cache_read as f64 * cache_read_rate;
        cost / 1_000_000.0
            * if tokens.is_fast {
                self.fast_multiplier
            } else {
                1.0
            }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TokenBreakdown {
    pub input: u64,
    pub cache_write_5m: u64,
    pub cache_write_1h: u64,
    pub cache_read: u64,
    pub output: u64,
    pub is_fast: bool,
}

impl TokenBreakdown {
    pub fn prompt_tokens(self) -> u64 {
        self.input
            .saturating_add(self.cache_write_5m)
            .saturating_add(self.cache_write_1h)
            .saturating_add(self.cache_read)
    }

    pub fn total_tokens(self) -> u64 {
        self.prompt_tokens().saturating_add(self.output)
    }
}

#[cfg(test)]
mod tests {
    use super::{ModelRates, RateTier, TokenBreakdown};

    #[test]
    fn cost_uses_all_buckets_and_one_hour_cache_rate() {
        let mut rates = ModelRates::new(3.0, 15.0);
        rates.cache_write_per_million = 3.75;
        rates.cache_read_per_million = 0.3;
        let tokens = TokenBreakdown {
            input: 1_000_000,
            cache_write_5m: 1_000_000,
            cache_write_1h: 1_000_000,
            cache_read: 1_000_000,
            output: 1_000_000,
            is_fast: false,
        };
        assert!((rates.cost_dollars(tokens, true) - 28.05).abs() < 0.000_001);
    }

    #[test]
    fn combined_prompt_selects_request_wide_long_context_rates() {
        let mut rates = ModelRates::new(3.0, 15.0);
        rates.cache_write_per_million = 3.75;
        rates.cache_read_per_million = 0.3;
        let rates = rates.with_tiers([RateTier {
            input_per_million: Some(6.0),
            output_per_million: Some(22.5),
            cache_write_per_million: Some(7.5),
            cache_read_per_million: Some(0.6),
            ..RateTier::new(200_000)
        }]);
        let tokens = TokenBreakdown {
            input: 100_000,
            cache_write_5m: 60_000,
            cache_read: 50_000,
            output: 20_000,
            ..TokenBreakdown::default()
        };
        assert!((rates.cost_dollars(tokens, true) - 1.53).abs() < 0.000_001);
        assert!(rates.cost_dollars(tokens, false) < 1.53);
    }

    #[test]
    fn exactly_200k_keeps_base_rates_and_fast_scales_cost() {
        let mut rates = ModelRates::new(3.0, 15.0).with_tiers([RateTier {
            input_per_million: Some(6.0),
            ..RateTier::new(200_000)
        }]);
        rates.fast_multiplier = 2.5;
        let tokens = TokenBreakdown {
            input: 200_000,
            output: 10_000,
            is_fast: true,
            ..TokenBreakdown::default()
        };
        assert!((rates.cost_dollars(tokens, true) - 1.875).abs() < 0.000_001);
    }

    #[test]
    fn large_output_alone_does_not_select_long_context_rates() {
        let rates = ModelRates::new(3.0, 15.0).with_tiers([RateTier {
            input_per_million: Some(6.0),
            output_per_million: Some(22.5),
            ..RateTier::new(200_000)
        }]);
        let tokens = TokenBreakdown {
            input: 10_000,
            output: 300_000,
            ..TokenBreakdown::default()
        };
        assert!((rates.cost_dollars(tokens, true) - 4.53).abs() < 0.000_001);
    }
}
