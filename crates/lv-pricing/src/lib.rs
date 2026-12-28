//! The price catalog and cost calculation (ARCHITECTURE.md §9, ADR-008, ADR-014).
//!
//! The catalog ships inside each release (`config/pricing/catalog.json`) and never changes at
//! runtime: `scripts/update-pricing.py` refreshes it as a reviewed step, and operators adjust prices
//! explicitly through overrides. Every amount is an exact decimal, because budgets must be exact.

use std::{
    collections::{BTreeMap, HashMap},
    str::FromStr,
    sync::{Arc, OnceLock},
};

use lv_types::Usage;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

const CATALOG: &str = include_str!("../../../config/pricing/catalog.json");
const SOURCE: &str = include_str!("../../../config/pricing/catalog.source.json");

/// Provider ids here and their names in the catalog, where they differ.
const PROVIDER_FAMILIES: [(&str, &[&str]); 6] = [
    ("bedrock", &["bedrock", "bedrock_converse", "amazon_nova"]),
    ("cohere", &["cohere", "cohere_chat"]),
    ("azure", &["azure", "azure_text"]),
    ("openai", &["openai", "text-completion-openai", "chatgpt"]),
    ("mistral", &["mistral", "codestral", "text-completion-codestral"]),
    ("fireworks_ai", &["fireworks_ai", "fireworks_ai-embedding-models"]),
];

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PriceTier {
    pub from: u64,
    pub to: u64,
    pub prices: BTreeMap<String, Decimal>,
}

/// What one model costs. Field names follow the catalog, such as `input_cost_per_token`, or
/// `input_cost_per_token_above_200k_tokens_priority` for a threshold and service tier.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PriceEntry {
    #[serde(default)]
    pub provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u64>,
    #[serde(default)]
    pub prices: BTreeMap<String, Decimal>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub search_context_cost_per_query: BTreeMap<String, Decimal>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tiers: Vec<PriceTier>,
    /// Prices by how many results a search asks for.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub result_tiers: Vec<PriceTier>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub supports: Vec<String>,
}

/// Everything a request consumed, beyond the tokens in its usage.
#[derive(Debug, Clone, Default)]
pub struct CostContext<'a> {
    /// `priority`, `flex`, `batches` and so on; `None` or an unlisted tier pays the standard rate.
    pub service_tier: Option<&'a str>,
    pub images: u64,
    /// Such as `1K`, or `1024`, where a model prices image sizes separately.
    pub image_size: Option<&'a str>,
    pub seconds: Decimal,
    pub characters: u64,
    pub queries: u64,
    /// `low`, `medium` or `high`, with `web_searches` the number of searches made.
    pub search_context: Option<&'a str>,
    pub web_searches: u64,
    pub pages: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CostBreakdown {
    pub input: Decimal,
    pub output: Decimal,
    pub cache_read: Decimal,
    pub cache_write: Decimal,
    pub reasoning: Decimal,
    pub media: Decimal,
    pub tools: Decimal,
    /// What was added or taken off by `pricing.margins` and `pricing.discounts`.
    pub adjustment: Decimal,
    pub total: Decimal,
    /// What reading the prompt from the provider's cache saved, against paying for it as input.
    /// Not part of `total`.
    #[serde(default, skip_serializing_if = "Decimal::is_zero")]
    pub cache_saved: Decimal,
}

fn thresholds_of(prices: &BTreeMap<String, Decimal>) -> Vec<u64> {
    let mut found: Vec<u64> = prices
        .keys()
        .filter_map(|k| {
            let rest = k.split("_above_").nth(1)?;
            rest.split('k').next()?.parse::<u64>().ok().filter(|_| rest.contains("k_tokens"))
        })
        .map(|n| n * 1000)
        .collect();
    found.sort_unstable();
    found.dedup();
    found
}

impl PriceEntry {
    /// The rate for `field` given how large the prompt was and which tier was asked for, trying the
    /// most specific name first. Above a threshold, a rate applies to the whole request.
    fn rate(
        &self,
        prices: &BTreeMap<String, Decimal>,
        field: &str,
        above: Option<u64>,
        tier: Option<&str>,
    ) -> Option<Decimal> {
        let suffix = above.map(|n| format!("_above_{}k_tokens", n / 1000));
        if let (Some(suffix), Some(tier)) = (&suffix, tier)
            && let Some(rate) = prices.get(&format!("{field}{suffix}_{tier}"))
        {
            return Some(*rate);
        }
        if let Some(suffix) = &suffix
            && let Some(rate) = prices.get(&format!("{field}{suffix}"))
        {
            return Some(*rate);
        }
        if let Some(tier) = tier
            && let Some(rate) = prices.get(&format!("{field}_{tier}"))
        {
            return Some(*rate);
        }
        prices.get(field).copied()
    }

    /// Whether anything about this entry can be charged for.
    pub fn is_priced(&self) -> bool {
        !self.prices.is_empty() || !self.tiers.is_empty()
    }

    /// Works out what a request cost.
    pub fn cost(&self, usage: &Usage, ctx: &CostContext<'_>) -> CostBreakdown {
        // A tier by prompt size replaces the prices for its range.
        let tiered = self
            .tiers
            .iter()
            .find(|t| usage.prompt_tokens >= t.from && usage.prompt_tokens < t.to)
            .or(self.tiers.last());
        let prices = tiered.map_or(&self.prices, |t| if t.prices.is_empty() { &self.prices } else { &t.prices });
        let above = thresholds_of(prices).into_iter().rfind(|n| usage.prompt_tokens > *n);
        let rate = |field: &str| self.rate(prices, field, above, ctx.service_tier);
        let per = |n: u64, rate: Option<Decimal>| rate.unwrap_or_default() * Decimal::from(n);

        let input_rate = rate("input_cost_per_token");
        // Audio and images are part of the input, at their own rates where there are any.
        let cached_audio = usage.cache_read_audio_tokens.min(usage.cache_read_tokens);
        let audio_in = usage.audio_input_tokens.saturating_sub(cached_audio);
        let images_in = usage.image_input_tokens;
        let uncached = usage
            .prompt_tokens
            .saturating_sub(usage.cache_read_tokens)
            .saturating_sub(usage.cache_write_tokens)
            .saturating_sub(audio_in)
            .saturating_sub(images_in);
        let cache_5m = usage.cache_write_tokens.saturating_sub(usage.cache_write_1h_tokens);
        let write_rate = rate("cache_creation_input_token_cost").or(input_rate);
        let write_1h_rate = rate("cache_creation_input_token_cost_above_1hr").or(write_rate);

        let output_rate = rate("output_cost_per_token");
        let reasoning = usage.reasoning_tokens.min(usage.completion_tokens);
        let audio_out = usage.audio_output_tokens.min(usage.completion_tokens - reasoning);
        let cache_read_rate = rate("cache_read_input_token_cost").or(input_rate);
        let reasoning_rate = rate("output_cost_per_reasoning_token").or(output_rate);

        let mut media = Decimal::ZERO;
        if ctx.images > 0 {
            let sized = ctx.image_size.and_then(|s| prices.get(&format!("output_cost_per_image_{s}")).copied());
            let image_rate = sized.or_else(|| rate("output_cost_per_image")).or_else(|| rate("input_cost_per_image"));
            media += per(ctx.images, image_rate);
        }
        if ctx.seconds > Decimal::ZERO {
            // Transcription models list `output_cost_per_second: 0` beside their real input rate,
            // and generated video the reverse: a zero rate counts only when no other is set.
            let nonzero = |r: Option<Decimal>| r.filter(|r| !r.is_zero());
            let seconds_rate = nonzero(rate("output_cost_per_second"))
                .or_else(|| nonzero(rate("input_cost_per_second")))
                .or_else(|| rate("cost_per_second"))
                .or_else(|| rate("output_cost_per_second"))
                .or_else(|| rate("input_cost_per_second"));
            media += seconds_rate.unwrap_or_default() * ctx.seconds;
        }
        if ctx.characters > 0 {
            let nonzero = |r: Option<Decimal>| r.filter(|r| !r.is_zero());
            let character_rate = nonzero(rate("input_cost_per_character"))
                .or_else(|| rate("output_cost_per_character"))
                .or_else(|| rate("input_cost_per_character"));
            media += per(ctx.characters, character_rate);
        }
        if ctx.pages > 0 {
            media += per(ctx.pages, rate("ocr_cost_per_page").or_else(|| rate("annotation_cost_per_page")));
        }

        let mut tools = per(ctx.queries, rate("input_cost_per_query"));
        if ctx.web_searches > 0 {
            let size = format!("search_context_size_{}", ctx.search_context.unwrap_or("medium"));
            tools += per(ctx.web_searches, self.search_context_cost_per_query.get(&size).copied());
        }
        let call = rate("input_cost_per_request").unwrap_or_default();

        let cache_read = per(usage.cache_read_tokens - cached_audio, cache_read_rate)
            + per(cached_audio, rate("cache_read_input_audio_token_cost").or(cache_read_rate));
        let as_input = per(usage.cache_read_tokens - cached_audio, input_rate)
            + per(cached_audio, rate("input_cost_per_audio_token").or(input_rate));
        let mut out = CostBreakdown {
            input: per(uncached, input_rate)
                + per(audio_in, rate("input_cost_per_audio_token").or(input_rate))
                + per(images_in, rate("input_cost_per_image_token").or(input_rate))
                + call,
            output: per(usage.completion_tokens - reasoning - audio_out, output_rate)
                + per(audio_out, rate("output_cost_per_audio_token").or(output_rate)),
            cache_read,
            cache_write: per(cache_5m, write_rate) + per(usage.cache_write_1h_tokens, write_1h_rate),
            reasoning: per(reasoning, reasoning_rate),
            media,
            tools,
            adjustment: Decimal::ZERO,
            total: Decimal::ZERO,
            cache_saved: (as_input - cache_read).max(Decimal::ZERO),
        };
        out.total = out.input + out.output + out.cache_read + out.cache_write + out.reasoning + out.media + out.tools;
        out
    }

    /// This entry with some prices replaced.
    pub fn overridden(mut self, overrides: &BTreeMap<String, Decimal>) -> Self {
        self.prices.extend(overrides.iter().map(|(k, v)| (k.clone(), *v)));
        // Explicit prices win over ranges that would otherwise replace them.
        if !overrides.is_empty() {
            self.tiers.clear();
        }
        self
    }
}

impl CostBreakdown {
    /// The same amounts with no trailing zeros, as people should read them.
    pub fn normalized(self) -> Self {
        Self {
            input: self.input.normalize(),
            output: self.output.normalize(),
            cache_read: self.cache_read.normalize(),
            cache_write: self.cache_write.normalize(),
            reasoning: self.reasoning.normalize(),
            media: self.media.normalize(),
            tools: self.tools.normalize(),
            adjustment: self.adjustment.normalize(),
            total: self.total.normalize(),
            cache_saved: self.cache_saved.normalize(),
        }
    }

    /// Applies a margin (0.1 adds 10%) and a discount (0.1 takes 10% off), the discount first.
    pub fn adjusted(mut self, discount: Decimal, margin: Decimal) -> Self {
        let discounted = self.total * (Decimal::ONE - discount);
        let charged = discounted * (Decimal::ONE + margin);
        self.adjustment = charged - self.total;
        self.total = charged;
        self
    }
}

/// Where this release's prices came from.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CatalogSource {
    pub upstream_commit: String,
    pub upstream_commit_date: String,
    pub retrieved: String,
}

pub struct Catalog {
    entries: HashMap<String, Arc<PriceEntry>>,
    source: CatalogSource,
}

impl Catalog {
    /// The catalog in this release, parsed once.
    pub fn builtin() -> &'static Catalog {
        static BUILTIN: OnceLock<Catalog> = OnceLock::new();
        BUILTIN.get_or_init(|| {
            let raw: HashMap<String, PriceEntry> = serde_json::from_str(CATALOG).expect("the vendored catalog parses");
            let source = serde_json::from_str(SOURCE).expect("the vendored catalog source parses");
            Catalog { entries: raw.into_iter().map(|(k, v)| (k, Arc::new(v))).collect(), source }
        })
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn source(&self) -> &CatalogSource {
        &self.source
    }

    pub fn get(&self, key: &str) -> Option<&Arc<PriceEntry>> {
        self.entries.get(key)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&String, &Arc<PriceEntry>)> {
        self.entries.iter()
    }

    /// The price of a provider's model. A name listed under a different provider does not match,
    /// because one provider's price says nothing about another's.
    pub fn find(&self, provider: &str, model: &str) -> Option<Arc<PriceEntry>> {
        if let Some(entry) = self.entries.get(&format!("{provider}/{model}")) {
            return Some(entry.clone());
        }
        let entry = self.entries.get(model)?;
        Self::same_provider(provider, &entry.provider).then(|| entry.clone())
    }

    fn same_provider(ours: &str, listed: &str) -> bool {
        if ours == listed || (ours == "vertex_ai" && listed.starts_with("vertex_ai")) {
            return true;
        }
        PROVIDER_FAMILIES.iter().any(|(id, family)| *id == ours && family.contains(&listed))
    }
}

/// Parses a price given in config: a decimal string or a plain number's text.
pub fn parse_price(text: &str) -> Option<Decimal> {
    Decimal::from_str(text).ok().or_else(|| Decimal::from_scientific(text).ok()).filter(|d| !d.is_sign_negative())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(text: &str) -> Decimal {
        parse_price(text).unwrap()
    }

    fn usage(prompt: u64, completion: u64) -> Usage {
        Usage::new(prompt, completion)
    }

    fn listed(provider: &str, model: &str) -> Arc<PriceEntry> {
        Catalog::builtin().find(provider, model).unwrap_or_else(|| panic!("{provider}/{model} is in the catalog"))
    }

    #[test]
    fn the_vendored_catalog_is_whole_and_sane() {
        let catalog = Catalog::builtin();
        assert!(catalog.len() > 4000, "{}", catalog.len());
        assert!(catalog.source().upstream_commit.len() == 40);
        assert!(catalog.get("sample_spec").is_none());
        let mut priced = 0;
        for (name, entry) in catalog.iter() {
            assert!(!entry.provider.is_empty() || entry.mode.is_some() || !entry.is_priced(), "{name}");
            for (field, price) in &entry.prices {
                assert!(!price.is_sign_negative(), "{name}.{field}");
                // A token priced above $1 would be a unit mistake in the data.
                assert!(!(field.ends_with("per_token") && *price > Decimal::ONE), "{name}.{field} = {price}");
            }
            priced += usize::from(entry.is_priced());
        }
        assert!(priced > 3500, "{priced}");
    }

    #[test]
    fn prices_keep_their_exact_value() {
        let entry = listed("openai", "gpt-4o-mini");
        assert_eq!(entry.prices["input_cost_per_token"], d("0.00000015"));
        assert_eq!(entry.prices["output_cost_per_token"], d("0.0000006"));
    }

    /// $0.15 and $0.60 per million, as OpenAI publishes for this model.
    #[test]
    fn tokens_cost_what_the_price_list_says() {
        let cost = listed("openai", "gpt-4o-mini").cost(&usage(1_000_000, 1_000_000), &CostContext::default());
        assert_eq!((cost.input, cost.output, cost.total), (d("0.15"), d("0.6"), d("0.75")));
        // No float drift, however small the amounts or however many are added up.
        let one = listed("openai", "gpt-4o-mini").cost(&usage(1, 0), &CostContext::default()).total;
        assert_eq!((0..1_000_000).fold(Decimal::ZERO, |sum, _| sum + one), d("0.15"));
    }

    #[test]
    fn cached_tokens_are_charged_at_their_own_rates() {
        let entry = listed("anthropic", "claude-haiku-4-5");
        let used = Usage {
            prompt_tokens: 1_000_000,
            completion_tokens: 0,
            total_tokens: 1_000_000,
            cache_read_tokens: 200_000,
            cache_write_tokens: 300_000,
            cache_write_1h_tokens: 100_000,
            ..Default::default()
        };
        let cost = entry.cost(&used, &CostContext::default());
        assert_eq!(cost.input, d("0.5"), "500k uncached at $1");
        assert_eq!(cost.cache_read, d("0.02"), "200k at $0.10");
        assert_eq!(cost.cache_write, d("0.25") + d("0.2"), "200k at $1.25 and 100k at $2");
        assert_eq!(cost.cache_saved, d("0.18"), "200k read at $0.10 rather than $1");
        assert_eq!(cost.total, d("0.97"), "what was saved is not charged");
        // A model with no cache prices charges cached tokens as ordinary input, saving nothing.
        let plain =
            PriceEntry { prices: [("input_cost_per_token".to_string(), d("0.000001"))].into(), ..Default::default() };
        let plain = plain.cost(&used, &CostContext::default());
        assert_eq!((plain.total, plain.cache_saved), (d("1"), Decimal::ZERO));
        assert!(serde_json::to_value(&plain).unwrap().get("cache_saved").is_none(), "left out when nothing");
    }

    /// gpt-realtime: text in $4, audio in $32, cached either $0.40, text out $16, audio out $64, per million.
    #[test]
    fn audio_and_images_are_charged_at_their_own_rates() {
        let entry = listed("openai", "gpt-realtime");
        let used = Usage {
            prompt_tokens: 1_000_000,
            completion_tokens: 500_000,
            total_tokens: 1_500_000,
            cache_read_tokens: 300_000,
            audio_input_tokens: 600_000,
            cache_read_audio_tokens: 100_000,
            audio_output_tokens: 400_000,
            ..Default::default()
        };
        let cost = entry.cost(&used, &CostContext::default());
        assert_eq!(cost.input, d("16.8"), "200k text at $4 and 500k uncached audio at $32");
        assert_eq!(cost.cache_read, d("0.12"), "200k text and 100k audio at $0.40");
        assert_eq!(cost.cache_saved, d("0.8") + d("3.2") - d("0.12"), "200k text at $4 and 100k audio at $32");
        assert_eq!(cost.output, d("27.2"), "100k text at $16 and 400k audio at $64");
        assert_eq!(cost.total, d("44.12"));
        // Images in, at their own rate.
        let images = Usage { prompt_tokens: 1000, image_input_tokens: 1000, ..Default::default() };
        assert_eq!(entry.cost(&images, &CostContext::default()).input, d("0.005"));
        // A model with no audio prices charges audio as text, and the total is what it was.
        let plain = PriceEntry {
            prices: [
                ("input_cost_per_token".to_string(), d("0.000001")),
                ("output_cost_per_token".to_string(), d("0.000002")),
            ]
            .into(),
            ..Default::default()
        };
        let as_text = Usage { prompt_tokens: 1_000_000, completion_tokens: 500_000, ..Default::default() };
        assert_eq!(
            plain.cost(&used, &CostContext::default()).total,
            plain.cost(&as_text, &CostContext::default()).total
        );
    }

    #[test]
    fn reasoning_is_not_charged_twice() {
        let entry = PriceEntry {
            prices: [
                ("output_cost_per_token".to_string(), d("0.00001")),
                ("output_cost_per_reasoning_token".to_string(), d("0.00002")),
            ]
            .into(),
            ..Default::default()
        };
        let used = Usage { completion_tokens: 100, reasoning_tokens: 40, ..Default::default() };
        let cost = entry.cost(&used, &CostContext::default());
        assert_eq!((cost.output, cost.reasoning), (d("0.0006"), d("0.0008")));
        // Without its own rate, reasoning pays the output rate, and the total is unchanged.
        let simple =
            PriceEntry { prices: [("output_cost_per_token".to_string(), d("0.00001"))].into(), ..Default::default() };
        assert_eq!(simple.cost(&used, &CostContext::default()).total, d("0.001"));
    }

    #[test]
    fn long_prompts_pay_the_higher_rate_on_everything() {
        let entry = listed("gemini", "gemini-2.5-pro");
        let short = entry.cost(&usage(200_000, 1000), &CostContext::default());
        assert_eq!(short.input, entry.prices["input_cost_per_token"] * Decimal::from(200_000));
        let long = entry.cost(&usage(200_001, 1000), &CostContext::default());
        assert_eq!(long.input, entry.prices["input_cost_per_token_above_200k_tokens"] * Decimal::from(200_001));
        assert_eq!(long.output, entry.prices["output_cost_per_token_above_200k_tokens"] * Decimal::from(1000));
    }

    #[test]
    fn service_tiers_change_the_rate() {
        let entry = listed("openai", "gpt-4o-mini");
        let priority = CostContext { service_tier: Some("priority"), ..Default::default() };
        assert_eq!(
            entry.cost(&usage(1_000_000, 0), &priority).total,
            entry.prices["input_cost_per_token_priority"] * Decimal::from(1_000_000)
        );
        let batch = CostContext { service_tier: Some("batches"), ..Default::default() };
        assert_eq!(
            entry.cost(&usage(1_000_000, 0), &batch).total,
            entry.prices["input_cost_per_token_batches"] * Decimal::from(1_000_000)
        );
        let unknown = CostContext { service_tier: Some("no-such-tier"), ..Default::default() };
        assert_eq!(
            entry.cost(&usage(1000, 0), &unknown).total,
            entry.cost(&usage(1000, 0), &CostContext::default()).total
        );
    }

    #[test]
    fn ranges_by_prompt_size_replace_the_prices() {
        let entry = PriceEntry {
            tiers: vec![
                PriceTier { from: 0, to: 1000, prices: [("input_cost_per_token".to_string(), d("0.001"))].into() },
                PriceTier { from: 1000, to: 5000, prices: [("input_cost_per_token".to_string(), d("0.002"))].into() },
            ],
            ..Default::default()
        };
        assert_eq!(entry.cost(&usage(999, 0), &CostContext::default()).total, d("0.999"));
        assert_eq!(entry.cost(&usage(1000, 0), &CostContext::default()).total, d("2"));
        assert_eq!(
            entry.cost(&usage(9000, 0), &CostContext::default()).total,
            d("18"),
            "beyond the last range, its rate"
        );
        assert!(listed("dashscope", "qwen-flash").is_priced());
    }

    #[test]
    fn media_tools_and_requests_have_their_own_units() {
        let entry = PriceEntry {
            prices: [
                ("output_cost_per_image".to_string(), d("0.04")),
                ("output_cost_per_image_1K".to_string(), d("0.05")),
                ("input_cost_per_second".to_string(), d("0.0001")),
                ("input_cost_per_character".to_string(), d("0.000015")),
                ("input_cost_per_query".to_string(), d("0.002")),
                ("input_cost_per_request".to_string(), d("0.01")),
                ("ocr_cost_per_page".to_string(), d("0.001")),
            ]
            .into(),
            search_context_cost_per_query: [
                ("search_context_size_low".to_string(), d("0.03")),
                ("search_context_size_medium".to_string(), d("0.035")),
            ]
            .into(),
            ..Default::default()
        };
        let zero = Usage::default();
        let cost = |ctx: CostContext<'_>| entry.cost(&zero, &ctx);
        assert_eq!(cost(CostContext { images: 2, ..Default::default() }).media, d("0.08"));
        assert_eq!(cost(CostContext { images: 2, image_size: Some("1K"), ..Default::default() }).media, d("0.1"));
        assert_eq!(cost(CostContext { seconds: d("90"), ..Default::default() }).media, d("0.009"));
        assert_eq!(cost(CostContext { characters: 1000, ..Default::default() }).media, d("0.015"));
        assert_eq!(cost(CostContext { pages: 3, ..Default::default() }).media, d("0.003"));
        assert_eq!(cost(CostContext { queries: 5, ..Default::default() }).tools, d("0.01"));
        assert_eq!(
            cost(CostContext { web_searches: 2, ..Default::default() }).tools,
            d("0.07"),
            "medium unless told otherwise"
        );
        assert_eq!(
            cost(CostContext { web_searches: 1, search_context: Some("low"), ..Default::default() }).tools,
            d("0.03")
        );
        assert_eq!(cost(CostContext::default()).total, d("0.01"), "a price per request is charged once");

        // Transcription models list a zero output rate beside the input rate they charge.
        let listed_zero = PriceEntry {
            prices: [("input_cost_per_second".to_string(), d("0.01")), ("output_cost_per_second".to_string(), d("0"))]
                .into(),
            ..Default::default()
        };
        assert_eq!(listed_zero.cost(&zero, &CostContext { seconds: d("3"), ..Default::default() }).media, d("0.03"));
        assert!(
            listed("deepgram", "nova-3").cost(&zero, &CostContext { seconds: d("60"), ..Default::default() }).media
                > d("0")
        );
    }

    #[test]
    fn a_long_prompt_in_a_tier_pays_the_rate_for_both() {
        let entry = PriceEntry {
            prices: [
                ("input_cost_per_token".to_string(), d("1")),
                ("input_cost_per_token_priority".to_string(), d("2")),
                ("input_cost_per_token_above_200k_tokens".to_string(), d("3")),
                ("input_cost_per_token_above_200k_tokens_priority".to_string(), d("4")),
                ("output_cost_per_token".to_string(), d("10")),
                ("output_cost_per_token_priority".to_string(), d("20")),
            ]
            .into(),
            ..Default::default()
        };
        let priority = CostContext { service_tier: Some("priority"), ..Default::default() };
        assert_eq!(entry.cost(&usage(200_001, 0), &priority).input, d("800004"));
        assert_eq!(entry.cost(&usage(100, 0), &priority).input, d("200"));
        assert_eq!(entry.cost(&usage(200_001, 0), &CostContext::default()).input, d("600003"));
        // With no long-prompt rate of its own, output in a tier pays the tier's rate.
        assert_eq!(entry.cost(&usage(200_001, 1), &priority).output, d("20"));
    }

    #[test]
    fn every_part_counts_in_the_total_and_a_dearer_cache_saves_nothing() {
        let entry = PriceEntry {
            prices: [
                ("input_cost_per_token".to_string(), d("1")),
                ("cache_read_input_token_cost".to_string(), d("2")),
                ("cache_creation_input_token_cost".to_string(), d("3")),
                ("output_cost_per_token".to_string(), d("5")),
                ("output_cost_per_image".to_string(), d("7")),
                ("input_cost_per_query".to_string(), d("11")),
            ]
            .into(),
            ..Default::default()
        };
        let used = Usage {
            prompt_tokens: 10,
            cache_read_tokens: 4,
            cache_write_tokens: 2,
            completion_tokens: 1,
            ..Default::default()
        };
        let cost = entry.cost(&used, &CostContext { images: 1, queries: 1, ..Default::default() });
        assert_eq!((cost.input, cost.cache_read, cost.cache_write, cost.output), (d("4"), d("8"), d("6"), d("5")));
        assert_eq!((cost.media, cost.tools), (d("7"), d("11")));
        assert_eq!(cost.total, d("41"));
        assert_eq!(cost.cache_saved, d("0"), "reading the cache cost more than input would have");
    }

    #[test]
    fn another_providers_price_does_not_apply() {
        let catalog = Catalog::builtin();
        assert!(catalog.find("openai", "gpt-4o-mini").is_some());
        assert!(catalog.find("groq", "gpt-4o-mini").is_none());
        assert!(catalog.find("openai", "no-such-model").is_none());
        assert!(catalog.find("azure", "gpt-4o-mini").is_some(), "listed as azure/gpt-4o-mini");
        assert!(catalog.find("vertex_ai", "claude-haiku-4-5@20251001").is_some(), "vertex_ai-anthropic_models");
        assert!(catalog.find("bedrock", "us.anthropic.claude-haiku-4-5-20251001-v1:0").is_some());
    }

    #[test]
    fn overrides_win_and_margins_apply_after_discounts() {
        let entry = (*listed("openai", "gpt-4o-mini"))
            .clone()
            .overridden(&[("input_cost_per_token".to_string(), d("0.000001"))].into());
        let cost = entry.cost(&usage(1_000_000, 0), &CostContext::default());
        assert_eq!(cost.total, d("1"));
        let adjusted = cost.adjusted(d("0.2"), d("0.5"));
        assert_eq!((adjusted.total, adjusted.adjustment), (d("1.2"), d("0.2")));
    }

    #[test]
    fn prices_in_config_are_checked() {
        assert_eq!(parse_price("1.5e-7"), Some(d("0.00000015")));
        assert_eq!(parse_price("0.5"), Some(d("0.5")));
        assert!(parse_price("-1").is_none() && parse_price("free").is_none());
    }
}
