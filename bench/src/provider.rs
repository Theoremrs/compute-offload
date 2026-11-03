//! Providers and the dual-pricing rate table (B1, B3).
//!
//! A provider completes a prompt and reports token usage plus wall time. Three
//! shipped providers: a deterministic mock for CI, an OpenAI-compatible client
//! (RunPod serverless vLLM or a local Ollama/vLLM), and a native Anthropic
//! Messages client that captures the cache token fields. Dollars are priced two
//! ways from `bench/rates.toml`: by GPU-second (self-hosted serverless) and by
//! token (API-billed), both shown so the reader sees which lane a cost lives in.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{json, Value};

/// The rate table is baked in so CI is deterministic and offline; the file is
/// still the single source of truth (no hardcoded rates in code).
const RATES_TOML: &str = include_str!("../rates.toml");

const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_TOKENS: u64 = 256;

/// One pricing row. Token rates are US dollars per 1,000,000 tokens;
/// `gpu_second_rate` is US dollars per GPU-second. The `provider` and `source`
/// keys in rates.toml are informative and ignored here (serde skips unmodeled
/// keys).
#[derive(Clone, Debug, Deserialize)]
pub struct Rate {
    pub in_rate: f64,
    pub out_rate: f64,
    #[serde(default)]
    pub cached_in_rate: f64,
    pub gpu_second_rate: f64,
    pub retrieved_on: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct RatesTable {
    pub rates: BTreeMap<String, Rate>,
}

impl RatesTable {
    pub fn load() -> Self {
        toml::from_str(RATES_TOML).expect("bench/rates.toml parses")
    }

    /// Look up a pricing model. Absent model is a hard error: rates are never
    /// hardcoded and a run priced against an unknown model would be a silent
    /// fabrication.
    pub fn rate(&self, model: &str) -> &Rate {
        self.rates.get(model).unwrap_or_else(|| {
            panic!(
                "pricing model '{model}' is absent from bench/rates.toml; add a rate row \
                 (rates come from rates.toml, never hardcoded)"
            )
        })
    }
}

/// Dual dollar cost for one response: the GPU-second lane and the token lane.
#[derive(Clone, Copy, Debug, Default)]
pub struct Dollars {
    pub gpu: f64,
    pub tokens: f64,
}

pub fn dollars(rate: &Rate, response: &ProviderResponse) -> Dollars {
    let non_cached = (response.prompt_tokens - response.cached_prompt_tokens).max(0.0);
    Dollars {
        gpu: response.gpu_seconds * rate.gpu_second_rate,
        tokens: non_cached / 1_000_000.0 * rate.in_rate
            + response.cached_prompt_tokens / 1_000_000.0 * rate.cached_in_rate
            + response.completion_tokens / 1_000_000.0 * rate.out_rate,
    }
}

pub struct ProviderResponse {
    pub prompt_tokens: f64,
    pub completion_tokens: f64,
    /// Cache-hit portion of `prompt_tokens` (0 when the server does not report
    /// it, e.g. Ollama).
    pub cached_prompt_tokens: f64,
    pub gpu_seconds: f64,
    pub wall_clock_ms: f64,
    pub symbolic_correct: bool,
    /// True when token counts were estimated client-side (server did not return
    /// a usage block) rather than reported by the provider.
    pub tokens_estimated: bool,
}

pub trait Provider {
    fn name(&self) -> &str;
    /// Honest label for what generated the tokens (the served model).
    fn served_label(&self) -> String;
    /// The `rates.toml` key the run's dollars are priced against.
    fn pricing_model(&self) -> String;
    fn cold_start_ms(&self) -> f64;
    /// Complete a prompt. `symbolic` marks a prompt whose exact answer is graded;
    /// `symbolic_truth` is the mock's canned correctness; `known` is the oracle
    /// answer the real providers are graded against. `seed` makes a real
    /// provider's sampling reproducible per run.
    fn complete(
        &self,
        prompt: &str,
        symbolic: bool,
        symbolic_truth: bool,
        known: &str,
        seed: u64,
    ) -> ProviderResponse;
}

// ----- Mock: deterministic, offline -----

pub struct MockProvider;

impl Provider for MockProvider {
    fn name(&self) -> &str {
        "mock"
    }
    fn served_label(&self) -> String {
        "mock (deterministic)".to_string()
    }
    fn pricing_model(&self) -> String {
        "moe-small-active-runpod".to_string()
    }
    fn cold_start_ms(&self) -> f64 {
        8000.0
    }
    fn complete(
        &self,
        prompt: &str,
        symbolic: bool,
        symbolic_truth: bool,
        _known: &str,
        _seed: u64,
    ) -> ProviderResponse {
        let prompt_tokens = (prompt.len() as f64 / 4.0).max(1.0);
        let completion_tokens = 80.0;
        ProviderResponse {
            prompt_tokens,
            completion_tokens,
            cached_prompt_tokens: 0.0,
            gpu_seconds: 0.02 + prompt_tokens * 0.0004,
            wall_clock_ms: 250.0 + prompt_tokens,
            symbolic_correct: if symbolic { symbolic_truth } else { true },
            tokens_estimated: false,
        }
    }
}

// ----- OpenAI-compatible: RunPod serverless vLLM or local Ollama/vLLM -----

pub struct OpenAiProvider {
    pub endpoint: String,
    pub api_key: String,
    pub model: String,
    pub grader: fn(&str, &str) -> bool,
}

impl Provider for OpenAiProvider {
    fn name(&self) -> &str {
        "openai"
    }
    fn served_label(&self) -> String {
        self.model.clone()
    }
    fn pricing_model(&self) -> String {
        self.model.clone()
    }
    fn cold_start_ms(&self) -> f64 {
        self.complete("warmup", false, true, "", 0).wall_clock_ms
    }
    fn complete(
        &self,
        prompt: &str,
        symbolic: bool,
        _symbolic_truth: bool,
        known: &str,
        seed: u64,
    ) -> ProviderResponse {
        let started = Instant::now();
        let body = json!({
            "model": self.model,
            "messages": [{ "role": "user", "content": prompt }],
            "temperature": 0.0,
            "seed": seed,
            "max_tokens": MAX_TOKENS
        });
        let response = ureq::post(&format!("{}/chat/completions", self.endpoint))
            .timeout(REQUEST_TIMEOUT)
            .set("Authorization", &format!("Bearer {}", self.api_key))
            .send_json(body);
        let wall_clock_ms = started.elapsed().as_secs_f64() * 1000.0;
        let value = match response {
            Ok(r) => r.into_json::<Value>().unwrap_or(Value::Null),
            Err(_) => Value::Null,
        };
        let text = value["choices"][0]["message"]["content"]
            .as_str()
            .unwrap_or("")
            .to_string();
        let usage = &value["usage"];
        let reported = usage["prompt_tokens"].as_f64();
        let prompt_tokens = reported.unwrap_or((prompt.len() as f64 / 4.0).max(1.0));
        let completion_tokens = usage["completion_tokens"]
            .as_f64()
            .unwrap_or((text.len() as f64 / 4.0).max(1.0));
        ProviderResponse {
            prompt_tokens,
            completion_tokens,
            // Ollama omits cached_tokens; vLLM populates it when prefix cache is on.
            cached_prompt_tokens: usage["prompt_tokens_details"]["cached_tokens"]
                .as_f64()
                .unwrap_or(0.0),
            gpu_seconds: wall_clock_ms / 1000.0,
            wall_clock_ms,
            // Non-symbolic prompts (the control bucket) have no exact answer to
            // grade, so they are trivially correct: the symbolic column only
            // measures the symbolic buckets.
            symbolic_correct: if symbolic {
                !known.is_empty() && (self.grader)(&text, known)
            } else {
                true
            },
            tokens_estimated: reported.is_none(),
        }
    }
}

// ----- Anthropic Messages: token-billed, captures cache fields -----

pub struct AnthropicProvider {
    pub api_key: String,
    pub model: String,
    pub grader: fn(&str, &str) -> bool,
}

impl Provider for AnthropicProvider {
    fn name(&self) -> &str {
        "anthropic"
    }
    fn served_label(&self) -> String {
        self.model.clone()
    }
    fn pricing_model(&self) -> String {
        self.model.clone()
    }
    fn cold_start_ms(&self) -> f64 {
        self.complete("warmup", false, true, "", 0).wall_clock_ms
    }
    fn complete(
        &self,
        prompt: &str,
        symbolic: bool,
        _symbolic_truth: bool,
        known: &str,
        _seed: u64,
    ) -> ProviderResponse {
        let started = Instant::now();
        let body = json!({
            "model": self.model,
            "max_tokens": MAX_TOKENS,
            "temperature": 0.0,
            "messages": [{ "role": "user", "content": prompt }]
        });
        let response = ureq::post("https://api.anthropic.com/v1/messages")
            .timeout(REQUEST_TIMEOUT)
            .set("x-api-key", &self.api_key)
            .set("anthropic-version", "2023-06-01")
            .set("content-type", "application/json")
            .send_json(body);
        let wall_clock_ms = started.elapsed().as_secs_f64() * 1000.0;
        let value = match response {
            Ok(r) => r.into_json::<Value>().unwrap_or(Value::Null),
            Err(_) => Value::Null,
        };
        let text = value["content"][0]["text"]
            .as_str()
            .unwrap_or("")
            .to_string();
        let usage = &value["usage"];
        let reported = usage["input_tokens"].as_f64();
        let cache_read = usage["cache_read_input_tokens"].as_f64().unwrap_or(0.0);
        // Anthropic input_tokens excludes cached; add cache_read back so the
        // prompt-token column is the full prompt and cached is a subset of it.
        let prompt_tokens = reported.unwrap_or((prompt.len() as f64 / 4.0).max(1.0)) + cache_read;
        let completion_tokens = usage["output_tokens"]
            .as_f64()
            .unwrap_or((text.len() as f64 / 4.0).max(1.0));
        ProviderResponse {
            prompt_tokens,
            completion_tokens,
            cached_prompt_tokens: cache_read,
            // Token-billed: GPU-seconds are not the cost axis, so they are 0 and
            // the dollar-by-token column carries the real cost.
            gpu_seconds: 0.0,
            wall_clock_ms,
            // Non-symbolic prompts (the control bucket) have no exact answer to
            // grade, so they are trivially correct: the symbolic column only
            // measures the symbolic buckets.
            symbolic_correct: if symbolic {
                !known.is_empty() && (self.grader)(&text, known)
            } else {
                true
            },
            tokens_estimated: reported.is_none(),
        }
    }
}
