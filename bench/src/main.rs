//! Executable cost-test benchmark.
//!
//! Configuration A runs every query end to end on the language model.
//! Configuration B runs the compute-offload planner plus the shipped CPU
//! executors, calling the model only for genuine synthesis. Three buckets:
//! bucket 1 is pure symbolic, bucket 2 is a model-only control with identical
//! prompts in both configs, bucket 3 is mixed. Synthesis output is not graded.
//!
//! Every query is measured once per seed; a published cell is the mean over the
//! seed list and a footnote carries the standard deviation. Dollars are priced
//! two ways from `rates.toml` (GPU-second and token lanes). Wall clock is
//! host-observed end-to-end elapsed time for each config's own path: Config A
//! times its model call, Config B times its bound plan including the one
//! synthesis call and the resume follow-through. The independent oracle is
//! shared reference work, so it is computed before either clock starts and
//! charges neither config. Runs recorded before this seam timed wall clock as
//! a sum of component durations; a results file's `wall_clock_basis` says which
//! applies, and its absence means the older basis. The `curves` command
//! sweeps bucket 1 over hop depth, node count, and branching, emitting
//! `out/curves.csv` and one accuracy-vs-depth PNG per (n, b).
//!
//! Providers: a deterministic `mock` for CI, an OpenAI-compatible client
//! (`runpod`/`openai`, env RUNPOD_ENDPOINT|OPENAI_BASE_URL + _API_KEY + _MODEL),
//! and native `anthropic` (env ANTHROPIC_API_KEY, ANTHROPIC_MODEL). Accuracy from
//! `mock` is programmed, so its output is never evidence about a model.

mod provider;
mod report;

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde_json::{json, Value};

use compute_offload::executors::{execute_operations, ExecutionRun};
use compute_offload::resumable::{
    execute_until_synthesis, resume_plan, ExecutionOutcome, SynthesisResult,
};
use compute_offload::{CostEstimate, Operation, OperationKind, PlannerConfig};

use provider::{
    dollars, AnthropicProvider, MockProvider, OpenAiProvider, Provider, ProviderResponse, Rate,
    RatesTable,
};
use report::{
    config_stats, render_curve_png, render_table, write_curves_csv, BenchResults, BucketResult,
    CurveRow, QueryMetrics, SeedAggregate, WALL_CLOCK_BASIS,
};

const QUERIES_PER_BUCKET: usize = 20;
const DEFAULT_SEEDS: [u64; 5] = [0, 1, 2, 3, 4];

// ----- Oracle: an independent transitive closure and a tolerant pair parser -----

/// An independent transitive closure the CPU executor (Config B) is checked
/// against: a plain BFS from every source. Independent of the shared Datalog engine, so the
/// check is not circular; O(V*E) so it scales to the n=1000 sweep.
fn naive_closure(edges: &[(String, String)]) -> BTreeSet<(String, String)> {
    use std::collections::BTreeMap;
    let mut adjacency: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (a, b) in edges {
        adjacency.entry(a.as_str()).or_default().push(b.as_str());
    }
    let sources: BTreeSet<&str> = edges.iter().map(|(a, _)| a.as_str()).collect();
    let mut reach = BTreeSet::new();
    for &src in &sources {
        let mut seen: BTreeSet<&str> = BTreeSet::new();
        let mut stack = vec![src];
        while let Some(node) = stack.pop() {
            for &next in adjacency.get(node).map(Vec::as_slice).unwrap_or(&[]) {
                reach.insert((src.to_string(), next.to_string()));
                if seen.insert(next) {
                    stack.push(next);
                }
            }
        }
    }
    reach
}

/// Serialize a pair set to the one-per-line `start,end` form the benchmark asks
/// the model to produce, so the oracle and the model output read back through the
/// same parser.
fn pairs_to_lines(pairs: &BTreeSet<(String, String)>) -> String {
    pairs
        .iter()
        .map(|(a, b)| format!("{a},{b}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Parse a model completion into a set of pairs. Tolerant: lines without a comma
/// are skipped (prose, headers), non-alphanumeric edges are trimmed so
/// `(n0, n3)`, `- n0,n3`, and `n0,n3` all read as `(n0, n3)`, and tokens that
/// still contain non-alphanumerics (a prose clause with a comma) are rejected.
fn parse_pairs(text: &str) -> BTreeSet<(String, String)> {
    text.lines()
        .filter_map(|line| {
            let (a, b) = line.split_once(',')?;
            let norm = |s: &str| s.trim_matches(|c: char| !c.is_alphanumeric()).to_string();
            let (a, b) = (norm(a), norm(b));
            let ok = |s: &str| !s.is_empty() && s.chars().all(char::is_alphanumeric);
            (ok(&a) && ok(&b)).then_some((a, b))
        })
        .collect()
}

/// Grader handed to the real providers: exact set-equality of the model's listed
/// pairs against the oracle closure.
fn grade_pairs(text: &str, known: &str) -> bool {
    !known.is_empty() && parse_pairs(text) == parse_pairs(known)
}

fn chain_edges(length: usize) -> Vec<(String, String)> {
    (0..length)
        .map(|i| (format!("n{i}"), format!("n{}", i + 1)))
        .collect()
}

/// A graph with a depth-`k` reachability backbone grown to `n` nodes with
/// branching `b`. Depth sets reasoning difficulty; n and b scale the prompt.
fn sweep_edges(k: usize, n: usize, b: usize) -> Vec<(String, String)> {
    let mut edges = chain_edges(k);
    let mut parents: Vec<usize> = (0..=k).collect();
    let mut next = k + 1;
    let mut pi = 0;
    while next < n {
        let parent = parents[pi % parents.len()];
        for _ in 0..b.max(1) {
            if next >= n {
                break;
            }
            edges.push((format!("n{parent}"), format!("n{next}")));
            parents.push(next);
            next += 1;
        }
        pi += 1;
    }
    edges
}

// ----- Queries -----

struct QuerySpec {
    id: String,
    bucket: u8,
    edges: Vec<(String, String)>,
    full_prompt: String,
    synthesis_prompt: String,
    model_symbolic_right: bool,
}

fn generate_queries() -> Vec<QuerySpec> {
    let mut queries = Vec::new();
    for i in 0..QUERIES_PER_BUCKET {
        let length = 2 + (i % 6); // 2..7 hop chains
        let edges = chain_edges(length);
        let edges_desc = format!("{edges:?}");
        let model_right = length <= 3;

        queries.push(QuerySpec {
            id: format!("b1-q{i}"),
            bucket: 1,
            edges: edges.clone(),
            full_prompt: format!(
                "List every reachable pair (including multi-hop) for the directed edges \
                 {edges_desc}. Output only the pairs, one per line as start,end, nothing else."
            ),
            synthesis_prompt: String::new(),
            model_symbolic_right: model_right,
        });

        let topic = format!("finding number {i}");
        queries.push(QuerySpec {
            id: format!("b2-q{i}"),
            bucket: 2,
            edges: Vec::new(),
            full_prompt: format!("Write a one-paragraph summary of {topic}."),
            synthesis_prompt: format!("Write a one-paragraph summary of {topic}."),
            model_symbolic_right: true,
        });

        queries.push(QuerySpec {
            id: format!("b3-q{i}"),
            bucket: 3,
            edges: edges.clone(),
            full_prompt: format!(
                "Given directed edges {edges_desc}, first list every reachable pair, one per \
                 line as start,end; then add a one-sentence summary of the connectivity."
            ),
            synthesis_prompt: "Summarize the connectivity of the reachable pairs.".to_string(),
            model_symbolic_right: model_right,
        });
    }
    queries
}

// ----- Execution -----

fn datalog_op(id: &str, edges: &[(String, String)]) -> Operation {
    let edge_json: Vec<Value> = edges.iter().map(|(a, b)| json!([a, b])).collect();
    Operation {
        input_key: json!({ "edges": edge_json }),
        ..Operation::new(id, OperationKind::DatalogDerivation)
    }
}

fn bound_synthesis_op(id: &str, producer_id: &str, instruction: &str) -> Operation {
    Operation {
        description: instruction.to_string(),
        input_key: json!({
            "instruction": instruction,
            "reachable_pair_count": {"$from": producer_id, "path": "/derived_count"}
        }),
        quality_floor: 0.7,
        ..Operation::new(id, OperationKind::NeuralSynthesis)
    }
}

/// The closure one completed run actually derived, read from its own Datalog
/// receipt. Correctness and CPU coverage are taken from the run the measurement
/// path finished, never from a second evaluation of the same work.
fn closure_from_receipts(run: &ExecutionRun) -> BTreeSet<(String, String)> {
    run.receipts
        .iter()
        .find(|receipt| receipt.kind == OperationKind::DatalogDerivation)
        .and_then(|r| r.output["closure"].as_array())
        .map(|pairs| {
            pairs
                .iter()
                .filter_map(|p| {
                    let p = p.as_array()?;
                    Some((
                        p.first()?.as_str()?.to_string(),
                        p.get(1)?.as_str()?.to_string(),
                    ))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Host-observed elapsed milliseconds for one measurement window.
fn elapsed_ms(started: Instant) -> f64 {
    started.elapsed().as_secs_f64() * 1000.0
}

/// Fold one provider response into the config's measured model cost. Wall clock
/// is deliberately absent: it is timed by the caller around the whole config
/// path rather than accumulated from per-call components.
fn charge(response: &ProviderResponse, rate: &Rate, into: &mut QueryMetrics) {
    let d = dollars(rate, response);
    into.prompt_tokens += response.prompt_tokens;
    into.completion_tokens += response.completion_tokens;
    into.cached_prompt_tokens += response.cached_prompt_tokens;
    into.gpu_seconds += response.gpu_seconds;
    into.dollars_gpu += d.gpu;
    into.dollars_tokens += d.tokens;
    into.tokens_estimated |= response.tokens_estimated;
}

/// The Config B exact path: plan and run the query's bound operations once, then
/// answer a synthesis frontier with exactly one provider call and follow through
/// with `resume_plan`, so the run handed back is the completed one whose
/// receipts carry the measurement. A plan with no model operation finishes in
/// the same call and returns no synthesis response.
fn run_bound_plan(
    query: &QuerySpec,
    provider: &dyn Provider,
    seed: u64,
) -> (ExecutionRun, Option<ProviderResponse>) {
    let producer_id = format!("{}-symbolic", query.id);
    let mut operations = vec![datalog_op(&producer_id, &query.edges)];
    if !query.synthesis_prompt.is_empty() {
        operations.push(bound_synthesis_op(
            &format!("{}-synthesis", query.id),
            &producer_id,
            &query.synthesis_prompt,
        ));
    }
    let pending = match execute_until_synthesis(operations, None, PlannerConfig::default()) {
        ExecutionOutcome::Complete(run) => return (run, None),
        ExecutionOutcome::PendingSynthesis(pending) => pending,
        ExecutionOutcome::Failed(failure) => {
            panic!("bound Config B plan failed: {:?}", failure.error)
        }
        ExecutionOutcome::Blocked(failure) => {
            panic!("bound Config B plan blocked: {:?}", failure.error)
        }
    };
    let [request] = pending.requests.as_slice() else {
        panic!(
            "the bound mixed plan has exactly one synthesis request, got {}",
            pending.requests.len()
        )
    };
    let response = provider.complete(&request.prompt, false, true, "", seed);
    let reply = SynthesisResult {
        operation_id: request.operation_id.clone(),
        // This seam's provider reports usage, not the completion text, and
        // synthesis output is ungraded by design here, so the reply carries the
        // measured telemetry of the call the host actually made and claims no
        // output content or quality score.
        output: json!({ "captured": "usage_only" }),
        cost: CostEstimate {
            prompt_tokens: response.prompt_tokens,
            completion_tokens: response.completion_tokens,
            gpu_seconds: response.gpu_seconds,
            // The model leg is a remote service: it claims no host CPU, and the
            // exact leg's receipt keeps this run's CPU unobserved.
            cpu_ms: 0.0,
            latency_ms: response.wall_clock_ms,
            quality: 0.0,
        },
        raw_confidence: None,
        observed_success: None,
        model_id: Some(provider.served_label()),
    };
    let run = match resume_plan(&pending.request_state, vec![reply]) {
        Ok(ExecutionOutcome::Complete(run)) => run,
        Ok(ExecutionOutcome::PendingSynthesis(further)) => panic!(
            "one synthesis reply must complete the bound mixed plan, but {} request(s) stayed pending",
            further.requests.len()
        ),
        Ok(ExecutionOutcome::Failed(failure)) => {
            panic!("resumed Config B plan failed: {:?}", failure.error)
        }
        Ok(ExecutionOutcome::Blocked(failure)) => {
            panic!("resumed Config B plan blocked: {:?}", failure.error)
        }
        Err(error) => panic!("resuming the bound Config B plan was refused: {error}"),
    };
    (run, Some(response))
}

fn run_query(
    query: &QuerySpec,
    provider: &dyn Provider,
    rate: &Rate,
    seed: u64,
) -> (QueryMetrics, QueryMetrics) {
    let has_symbolic = !query.edges.is_empty();
    // The oracle is shared reference work for both configs, so it is evaluated
    // outside both timing windows and excluded from every wall-clock figure.
    let oracle = has_symbolic.then(|| naive_closure(&query.edges));
    let known = oracle.as_ref().map_or_else(String::new, pairs_to_lines);

    // Configuration A: the model does everything.
    let started = Instant::now();
    let ra = provider.complete(
        &query.full_prompt,
        has_symbolic,
        query.model_symbolic_right,
        &known,
        seed,
    );
    // Config A's path is the one model call, so its window closes there.
    let a_wall_clock_ms = elapsed_ms(started);
    let mut config_a = QueryMetrics::default();
    charge(&ra, rate, &mut config_a);
    config_a.symbolic_correct = ra.symbolic_correct;
    config_a.wall_clock_ms = a_wall_clock_ms;

    // Configuration B: CPU executors for the symbolic part, model for synthesis,
    // one bound plan run once and followed through to completion. The window
    // covers preparation, execution, the synthesis call, the resume, and the
    // check against the oracle: a faster executor cannot hide cost paid elsewhere.
    let started = Instant::now();
    let mut config_b = QueryMetrics {
        symbolic_correct: true,
        ..QueryMetrics::default()
    };
    if has_symbolic {
        let (run, synthesis) = run_bound_plan(query, provider, seed);
        config_b.cpu_seconds_observed = !run.receipts.is_empty()
            && run
                .receipts
                .iter()
                .all(|r| r.cpu_time_observation.is_observed());
        config_b.cpu_seconds = run
            .receipts
            .iter()
            .filter(|r| r.cpu_time_observation.is_observed())
            .map(|r| r.cost.cpu_ms / 1000.0)
            .sum();
        config_b.symbolic_correct = closure_from_receipts(&run)
            == *oracle
                .as_ref()
                .expect("a symbolic query carries its oracle");
        if let Some(response) = synthesis.as_ref() {
            charge(response, rate, &mut config_b);
        }
    } else if !query.synthesis_prompt.is_empty() {
        // The control bucket has no exact work to bind, so both configs send the
        // same prompt to the model.
        let response = provider.complete(&query.synthesis_prompt, false, true, "", seed);
        charge(&response, rate, &mut config_b);
    }
    config_b.wall_clock_ms = elapsed_ms(started);

    (config_a, config_b)
}

fn run_benchmark(
    provider: &dyn Provider,
    seeds: &[u64],
    date: &str,
    invocation: &str,
    git_sha: &str,
    small_n_watermark: bool,
) -> BenchResults {
    let rates = RatesTable::load();
    let pricing_model = provider.pricing_model();
    let rate = rates.rate(&pricing_model).clone(); // fails loudly if absent
    let queries = generate_queries();

    let mut buckets = Vec::new();
    for bucket in 1..=3u8 {
        let bqs: Vec<&QuerySpec> = queries.iter().filter(|q| q.bucket == bucket).collect();
        let mut seed_a: Vec<SeedAggregate> = Vec::new();
        let mut seed_b: Vec<SeedAggregate> = Vec::new();
        for &seed in seeds {
            let mut ma = Vec::with_capacity(bqs.len());
            let mut mb = Vec::with_capacity(bqs.len());
            for q in &bqs {
                let (a, b) = run_query(q, provider, &rate, seed);
                ma.push(a);
                mb.push(b);
            }
            seed_a.push(SeedAggregate::of(&ma));
            seed_b.push(SeedAggregate::of(&mb));
        }
        let config_a = config_stats(&seed_a);
        let config_b = config_stats(&seed_b);
        buckets.push(BucketResult {
            bucket,
            query_count: bqs.len(),
            seeds: seeds.len(),
            total_dollars_saved: (config_a.mean.total_dollars() - config_b.mean.total_dollars())
                .max(0.0),
            gpu_seconds_saved: (config_a.mean.gpu_seconds - config_b.mean.gpu_seconds).max(0.0),
            symbolic_correct_gain: config_b.mean.symbolic_correct_rate
                - config_a.mean.symbolic_correct_rate,
            config_a,
            config_b,
        });
    }

    BenchResults {
        provider: provider.name().to_string(),
        date: date.to_string(),
        pricing_model,
        served_model: provider.served_label(),
        rate_retrieved_on: rate.retrieved_on.clone(),
        invocation: invocation.to_string(),
        git_sha: git_sha.to_string(),
        seeds: seeds.to_vec(),
        small_n_watermark,
        cold_start_ms: provider.cold_start_ms(),
        wall_clock_basis: WALL_CLOCK_BASIS.to_string(),
        buckets,
    }
}

// ----- Difficulty curves -----

fn run_curves(
    provider: &dyn Provider,
    ks: &[usize],
    ns: &[usize],
    bs: &[usize],
    seeds: &[u64],
    out_dir: &Path,
) -> Vec<CurveRow> {
    let rates = RatesTable::load();
    let rate = rates.rate(&provider.pricing_model()).clone();
    let model = provider.served_label();
    let mut rows = Vec::new();

    for &n in ns {
        for &b in bs {
            let mut series_a: Vec<(usize, f64)> = Vec::new();
            let mut series_b: Vec<(usize, f64)> = Vec::new();
            for &k in ks {
                let edges = sweep_edges(k, n, b);
                let known = pairs_to_lines(&naive_closure(&edges));

                // Config B executor exactness at this sweep point (B2 acceptance).
                let run = execute_operations(
                    vec![datalog_op(&format!("sweep-{k}-{n}-{b}"), &edges)],
                    None,
                    PlannerConfig::default(),
                );
                assert_eq!(
                    closure_from_receipts(&run),
                    naive_closure(&edges),
                    "executor must be exact at k={k} n={n} b={b}"
                );

                let prompt = format!(
                    "List every reachable pair (including multi-hop) for the directed edges \
                     {edges:?}. Output only the pairs, one per line as start,end, nothing else."
                );
                let mut acc_sum = 0.0;
                for &seed in seeds {
                    let ra = provider.complete(&prompt, true, k <= 3, &known, seed);
                    let da = dollars(&rate, &ra);
                    let acc = if ra.symbolic_correct { 1.0 } else { 0.0 };
                    acc_sum += acc;
                    rows.push(CurveRow {
                        config: "A pure-LLM".to_string(),
                        model: model.clone(),
                        k,
                        n,
                        b,
                        seed,
                        accuracy: acc,
                        tokens: ra.prompt_tokens + ra.completion_tokens,
                        dollars: da.gpu + da.tokens,
                    });
                    rows.push(CurveRow {
                        config: "B offload".to_string(),
                        model: model.clone(),
                        k,
                        n,
                        b,
                        seed,
                        accuracy: 1.0,
                        tokens: 0.0,
                        dollars: 0.0,
                    });
                }
                series_a.push((k, acc_sum / seeds.len().max(1) as f64));
                series_b.push((k, 1.0));
            }
            let png = out_dir.join(format!("curve_n{n}_b{b}.png"));
            render_curve_png(
                &png,
                n,
                b,
                &[
                    ("A pure-LLM".to_string(), series_a),
                    ("B offload".to_string(), series_b),
                ],
            )
            .expect("render curve png");
        }
    }
    rows
}

// ----- Environment helpers -----

fn git_sha() -> String {
    std::process::Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_string())
}

fn parse_u64_list(text: &str, fallback: &[u64]) -> Vec<u64> {
    let parsed: Vec<u64> = text
        .split(',')
        .filter_map(|s| s.trim().parse().ok())
        .collect();
    if parsed.is_empty() {
        fallback.to_vec()
    } else {
        parsed
    }
}

fn parse_usize_list(text: &str, fallback: &[usize]) -> Vec<usize> {
    let parsed: Vec<usize> = text
        .split(',')
        .filter_map(|s| s.trim().parse().ok())
        .collect();
    if parsed.is_empty() {
        fallback.to_vec()
    } else {
        parsed
    }
}

fn build_provider(name: &str) -> Box<dyn Provider> {
    match name {
        "runpod" | "openai" => {
            let endpoint = std::env::var("RUNPOD_ENDPOINT")
                .ok()
                .or_else(|| std::env::var("OPENAI_BASE_URL").ok())
                .unwrap_or_default();
            if endpoint.is_empty() {
                eprintln!(
                    "openai-compatible provider needs an endpoint. Set RUNPOD_ENDPOINT or \
                     OPENAI_BASE_URL (e.g. http://localhost:11434/v1), plus _API_KEY and _MODEL. \
                     Or use --provider mock."
                );
                std::process::exit(2);
            }
            let api_key = std::env::var("RUNPOD_API_KEY")
                .ok()
                .or_else(|| std::env::var("OPENAI_API_KEY").ok())
                .unwrap_or_default();
            let model = std::env::var("RUNPOD_MODEL")
                .ok()
                .or_else(|| std::env::var("OPENAI_MODEL").ok())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "moe-small-active-runpod".to_string());
            Box::new(OpenAiProvider {
                endpoint,
                api_key,
                model,
                grader: grade_pairs,
            })
        }
        "anthropic" => {
            let api_key = std::env::var("ANTHROPIC_API_KEY").unwrap_or_default();
            if api_key.is_empty() {
                eprintln!("anthropic provider needs ANTHROPIC_API_KEY. Or use --provider mock.");
                std::process::exit(2);
            }
            let model = std::env::var("ANTHROPIC_MODEL")
                .ok()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "claude-haiku-4-5".to_string());
            Box::new(AnthropicProvider {
                api_key,
                model,
                grader: grade_pairs,
            })
        }
        "mock" => Box::new(MockProvider),
        _ => {
            eprintln!("unsupported provider {name:?}; choose mock, runpod, openai, or anthropic");
            std::process::exit(2);
        }
    }
}

/// A non-mock table needs at least 5 seeds unless
/// --allow-small-n is passed, which watermarks the header. Returns the watermark
/// flag or exits.
fn small_n_gate(provider_name: &str, seeds: &[u64], allow_small_n: bool) -> bool {
    if provider_name != "mock" && seeds.len() < 5 {
        if !allow_small_n {
            eprintln!(
                "refusing to emit a non-mock table with {} seeds (< 5). Pass --allow-small-n to \
                 watermark and proceed.",
                seeds.len()
            );
            std::process::exit(2);
        }
        return true;
    }
    false
}

fn manifest_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn results_path(date: &str) -> PathBuf {
    manifest_dir().join("results").join(format!("{date}.json"))
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let command = args.get(1).map(String::as_str).unwrap_or("run");
    // Record the logical command (argv[0] normalized to `bench`) so the header is
    // reproducible and does not embed a local build path.
    let invocation = std::iter::once("bench")
        .chain(args.iter().skip(1).map(String::as_str))
        .collect::<Vec<_>>()
        .join(" ");

    let flag = |name: &str, default: &str| -> String {
        args.iter()
            .position(|a| a == name)
            .and_then(|i| args.get(i + 1))
            .cloned()
            .unwrap_or_else(|| default.to_string())
    };
    let has = |name: &str| -> bool { args.iter().any(|a| a == name) };
    let provider_name = || match args.iter().position(|arg| arg == "--provider") {
        Some(index) => args.get(index + 1).map_or("", String::as_str),
        None => "mock",
    };

    match command {
        "run" => {
            let provider_name = provider_name();
            let provider = build_provider(provider_name);
            let date = flag("--date", "mock");
            let seeds = parse_u64_list(&flag("--seeds", ""), &DEFAULT_SEEDS);
            let watermark = small_n_gate(provider_name, &seeds, has("--allow-small-n"));
            let results = run_benchmark(
                provider.as_ref(),
                &seeds,
                &date,
                &invocation,
                &git_sha(),
                watermark,
            );
            let value = serde_json::to_value(&results).expect("serialize results");
            let path = results_path(&date);
            fs::create_dir_all(path.parent().unwrap()).expect("create results dir");
            fs::write(&path, serde_json::to_string_pretty(&value).unwrap()).expect("write results");
            println!("wrote {}", path.display());
            println!("\n{}", render_table(&value));
        }
        "curves" => {
            let provider_name = provider_name();
            let provider = build_provider(provider_name);
            let seeds = parse_u64_list(&flag("--seeds", ""), &DEFAULT_SEEDS);
            let ks = parse_usize_list(&flag("--ks", ""), &[2, 3, 4, 6, 8]);
            let ns = parse_usize_list(&flag("--ns", ""), &[50, 200, 1000]);
            let bs = parse_usize_list(&flag("--bs", ""), &[2, 4]);
            let _ = small_n_gate(provider_name, &seeds, has("--allow-small-n"));
            let out_dir = manifest_dir().join("out");
            let rows = run_curves(provider.as_ref(), &ks, &ns, &bs, &seeds, &out_dir);
            let csv = out_dir.join("curves.csv");
            write_curves_csv(&rows, &csv).expect("write curves csv");
            println!(
                "wrote {} ({} rows) and {} PNG(s) under {}",
                csv.display(),
                rows.len(),
                ns.len() * bs.len(),
                out_dir.display()
            );
        }
        "render" => {
            let input = flag("--input", "results/mock.json");
            let path = if PathBuf::from(&input).is_absolute() {
                PathBuf::from(&input)
            } else {
                manifest_dir().join(&input)
            };
            let value: Value =
                serde_json::from_str(&fs::read_to_string(&path).expect("read results")).unwrap();
            let rendered = render_table(&value);
            let readme = flag("--readme", "");
            if readme.is_empty() {
                print!("{rendered}");
            } else {
                let readme_path = if PathBuf::from(&readme).is_absolute() {
                    PathBuf::from(&readme)
                } else {
                    manifest_dir().join(readme)
                };
                let source = fs::read_to_string(&readme_path).expect("read README");
                let start = source
                    .find("<!-- BENCHMARK-TABLE:")
                    .expect("README benchmark start marker");
                let end_marker = "<!-- /BENCHMARK-TABLE -->";
                let end = source[start..]
                    .find(end_marker)
                    .map(|offset| start + offset + end_marker.len())
                    .expect("README benchmark end marker");
                let generated = format!(
                    "<!-- BENCHMARK-TABLE: generated by `bench render --input {input}` -->\n```text\n{rendered}```\n{end_marker}"
                );
                let mut updated = String::with_capacity(source.len() + generated.len());
                updated.push_str(&source[..start]);
                updated.push_str(&generated);
                updated.push_str(&source[end..]);
                fs::write(&readme_path, updated).expect("write README");
                println!("updated {}", readme_path.display());
            }
        }
        other => {
            eprintln!(
                "unknown command '{other}'. Use: bench run [--provider mock|runpod|openai|anthropic] \
                 [--date LABEL] [--seeds 0,1,2,3,4] [--allow-small-n] | bench curves [...] | \
                 bench render [--input PATH] [--readme PATH]"
            );
            std::process::exit(2);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use compute_offload::ExecutorKind;

    use super::*;

    /// A provider that records the prompts it is handed and delegates every cost
    /// figure to the deterministic mock. Call counts and input paths are exact
    /// facts a test can pin; timing is not, so nothing here compares durations.
    #[derive(Default)]
    struct RecordingProvider {
        calls: RefCell<Vec<String>>,
    }

    impl RecordingProvider {
        fn prompts(&self) -> Vec<String> {
            self.calls.borrow().clone()
        }
    }

    impl Provider for RecordingProvider {
        fn name(&self) -> &str {
            "recording"
        }
        fn served_label(&self) -> String {
            MockProvider.served_label()
        }
        fn pricing_model(&self) -> String {
            MockProvider.pricing_model()
        }
        fn cold_start_ms(&self) -> f64 {
            MockProvider.cold_start_ms()
        }
        fn complete(
            &self,
            prompt: &str,
            symbolic: bool,
            symbolic_truth: bool,
            known: &str,
            seed: u64,
        ) -> ProviderResponse {
            self.calls.borrow_mut().push(prompt.to_string());
            MockProvider.complete(prompt, symbolic, symbolic_truth, known, seed)
        }
    }

    fn mixed_query() -> QuerySpec {
        generate_queries()
            .into_iter()
            .find(|query| query.bucket == 3)
            .expect("the grid includes mixed queries")
    }

    #[test]
    fn the_mixed_bound_plan_evaluates_once_and_calls_the_provider_once() {
        let query = mixed_query();
        let provider = RecordingProvider::default();
        let (run, synthesis) = run_bound_plan(&query, &provider, 0);

        // One model call answers the frontier; there is no second call.
        let prompts = provider.prompts();
        assert_eq!(prompts.len(), 1, "mixed path made calls: {prompts:?}");
        assert!(synthesis.is_some(), "a mixed query needs the model leg");

        // The bound plan ran once and followed through: one exact receipt plus
        // the synthesis receipt the resume recorded, all sealed.
        let arms: Vec<(&str, &OperationKind)> = run
            .receipts
            .iter()
            .map(|receipt| (receipt.operation_id.as_str(), &receipt.kind))
            .collect();
        assert_eq!(run.receipts.len(), 2, "completed run arms: {arms:?}");
        assert_eq!(
            run.receipts
                .iter()
                .filter(|receipt| receipt.kind == OperationKind::DatalogDerivation)
                .count(),
            1,
            "the Datalog leg must not be evaluated twice"
        );
        assert!(run.receipts.iter().any(|receipt| matches!(
            receipt.executor,
            ExecutorKind::CheapModel | ExecutorKind::ExpensiveModel
        )));
        assert!(run.receipts.iter().all(|receipt| receipt.verify_hash()));

        // The exact leg still received the query's own edge list.
        let expected_input = json!({
            "edges": query.edges.iter().map(|(a, b)| json!([a, b])).collect::<Vec<_>>()
        });
        assert_eq!(
            run.resolved_inputs[&format!("{}-symbolic", query.id)],
            expected_input
        );

        // Correctness is read from the completed run's receipts.
        assert_eq!(
            closure_from_receipts(&run),
            naive_closure(&query.edges),
            "the completed run's own receipt must hold the exact closure"
        );

        // The model saw the plan's bound prompt: the instruction pushed down
        // with the derived exact facts, never the raw edge list Config A sends.
        let prompt = &prompts[0];
        assert_ne!(
            prompt, &query.synthesis_prompt,
            "the frontier prompt is bound"
        );
        assert!(
            prompt.contains(&query.synthesis_prompt),
            "the instruction survives binding: {prompt}"
        );
        assert!(
            !prompt.contains(&format!("{:?}", query.edges)),
            "the raw edge list must not be resent to the model: {prompt}"
        );
    }

    #[test]
    fn a_mixed_query_costs_one_provider_call_per_config() {
        let query = mixed_query();
        let provider = RecordingProvider::default();
        let rate = RatesTable::load().rate(&provider.pricing_model()).clone();

        let (config_a, config_b) = run_query(&query, &provider, &rate, 0);

        let prompts = provider.prompts();
        assert_eq!(prompts.len(), 2, "both configs together: {prompts:?}");
        assert_eq!(prompts[0], query.full_prompt, "A keeps the whole query");
        assert_ne!(prompts[1], query.full_prompt, "B sends the bound plan");

        // The mixed run's quality and CPU claims come from the completed run, so
        // an unobserved exact leg stays unobserved rather than reporting zero.
        assert!(config_b.symbolic_correct);
        assert!(!config_b.cpu_seconds_observed);
        assert_eq!(config_b.cpu_seconds, 0.0);
        // One call per config: each holds exactly one leg's worth of mock
        // completion, so neither config ran the model twice.
        assert_eq!(config_a.completion_tokens, 80.0);
        assert_eq!(config_b.completion_tokens, 80.0);
    }

    #[test]
    fn wall_clock_basis_is_disclosed_additively_and_legacy_files_render_unchanged() {
        let results = run_benchmark(&MockProvider, &[0], "test", "inv", "sha", false);
        assert_eq!(results.wall_clock_basis, WALL_CLOCK_BASIS);
        let rendered = render_table(&serde_json::to_value(&results).unwrap());
        assert!(
            rendered.contains("Wall clock basis: host-observed"),
            "{rendered}"
        );

        // A run recorded before the seam carries no field and no note, so its
        // published table still renders byte-for-byte as it did.
        let legacy = render_table(&json!({
            "served_model": "qwen2.5:0.5b",
            "buckets": [{"bucket": 1, "config_a": {"mean": {}}, "config_b": {"mean": {}}}]
        }));
        assert!(!legacy.contains("Wall clock basis"), "{legacy}");
    }

    #[test]
    fn mock_run_flips_bucket3_and_keeps_bucket2_control_flat() {
        let results = run_benchmark(
            &MockProvider,
            &DEFAULT_SEEDS,
            "test",
            "bench run --provider mock",
            "testsha",
            false,
        );
        let value = serde_json::to_value(&results).unwrap();

        assert_eq!(value["buckets"].as_array().unwrap().len(), 3);
        for bucket in value["buckets"].as_array().unwrap() {
            assert_eq!(
                bucket["query_count"].as_u64().unwrap(),
                QUERIES_PER_BUCKET as u64
            );
        }

        // Bucket 2 is the control: identical A and B synthesis, so the delta is 0.
        assert_eq!(results.buckets[1].total_dollars_saved, 0.0);
        // Bucket 1 saves money and gains correctness; Config B is always exact.
        assert!(results.buckets[0].total_dollars_saved > 0.0);
        assert!(results.buckets[0].symbolic_correct_gain > 0.0);
        assert_eq!(results.buckets[0].config_b.mean.symbolic_correct_rate, 1.0);
        assert!(!results.buckets[0].config_b.mean.cpu_seconds_observed);
        assert!(results.buckets[0].config_b.mean.wall_clock_ms > 0.0);
        // Bucket 3 uses the live result binding. The synthesis prompt contains
        // only the pushed-down exact facts, so B is cheaper and remains exact.
        assert!(
            results.buckets[2].config_b.mean.prompt_tokens
                < results.buckets[2].config_a.mean.prompt_tokens
        );
        assert_eq!(results.buckets[2].config_b.mean.symbolic_correct_rate, 1.0);
        assert!(results.buckets[2].total_dollars_saved > 0.0);
        // The exact leg ships without CPU-time observation, so the run must not
        // claim a CPU total for the mixed path either.
        assert!(!results.buckets[2].config_b.mean.cpu_seconds_observed);
        assert_eq!(results.buckets[2].config_b.mean.cpu_seconds, 0.0);
        // Both configs' wall ms is host-observed elapsed for the config's own
        // path, so the mixed run no longer sums the mock's programmed per-call
        // latency into it.
        assert!(results.buckets[2].config_b.mean.wall_clock_ms > 0.0);
        // Deterministic mock over 5 seeds: zero variance.
        assert_eq!(results.buckets[0].config_a.sd.gpu_seconds, 0.0);
    }

    #[test]
    fn cpu_closure_matches_the_independent_oracle() {
        let edges = chain_edges(4);
        let run = execute_operations(
            vec![datalog_op("t", &edges)],
            None,
            PlannerConfig::default(),
        );
        assert_eq!(closure_from_receipts(&run), naive_closure(&edges));
    }

    #[test]
    fn parse_pairs_reads_pairs_and_ignores_prose() {
        let oracle = naive_closure(&chain_edges(4));
        assert_eq!(parse_pairs(&pairs_to_lines(&oracle)), oracle);

        let got = parse_pairs(
            "Reachable pairs:\n(n0, n1)\nn0,n2\n- n1 , n2\nIn summary, all nodes connect.\nDone.",
        );
        let want: BTreeSet<(String, String)> = [("n0", "n1"), ("n0", "n2"), ("n1", "n2")]
            .iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect();
        assert_eq!(got, want);
    }

    #[test]
    fn render_table_is_byte_stable() {
        let results = serde_json::to_value(run_benchmark(
            &MockProvider,
            &DEFAULT_SEEDS,
            "test",
            "inv",
            "sha",
            false,
        ))
        .unwrap();
        assert_eq!(render_table(&results), render_table(&results));
    }

    #[test]
    fn small_n_run_is_watermarked() {
        let results = run_benchmark(&MockProvider, &[0], "test", "inv", "sha", true);
        assert!(results.small_n_watermark);
        let rendered = render_table(&serde_json::to_value(&results).unwrap());
        assert!(rendered.contains("WATERMARK"));
    }

    #[test]
    fn curves_executor_is_exact_and_row_count_is_full_grid() {
        let out = std::env::temp_dir().join("compute-offload-bench-curves-test");
        let ks = [2usize, 3];
        let ns = [50usize];
        let bs = [2usize];
        let seeds = [0u64, 1];
        // The exactness assertion lives inside run_curves; reaching the end proves it.
        let rows = run_curves(&MockProvider, &ks, &ns, &bs, &seeds, &out);
        assert_eq!(rows.len(), ks.len() * ns.len() * bs.len() * 2 * seeds.len());
        assert!(out.join("curve_n50_b2.png").exists());
    }
}
