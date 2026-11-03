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
//! two ways from `rates.toml` (GPU-second and token lanes). The `curves` command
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

use serde_json::{json, Value};

use compute_offload::executors::execute_operations;
use compute_offload::resumable::{execute_until_synthesis, ExecutionOutcome};
use compute_offload::{Operation, OperationKind, PlannerConfig};

use provider::{
    dollars, AnthropicProvider, MockProvider, OpenAiProvider, Provider, Rate, RatesTable,
};
use report::{
    config_stats, render_curve_png, render_table, write_curves_csv, BenchResults, BucketResult,
    CurveRow, QueryMetrics, SeedAggregate,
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

fn closure_from_receipts(
    run: &compute_offload::executors::ExecutionRun,
) -> BTreeSet<(String, String)> {
    run.receipts
        .first()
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

fn run_query(
    query: &QuerySpec,
    provider: &dyn Provider,
    rate: &Rate,
    seed: u64,
) -> (QueryMetrics, QueryMetrics) {
    let has_symbolic = !query.edges.is_empty();
    let known = if has_symbolic {
        pairs_to_lines(&naive_closure(&query.edges))
    } else {
        String::new()
    };

    // Configuration A: the model does everything.
    let ra = provider.complete(
        &query.full_prompt,
        has_symbolic,
        query.model_symbolic_right,
        &known,
        seed,
    );
    let da = dollars(rate, &ra);
    let config_a = QueryMetrics {
        prompt_tokens: ra.prompt_tokens,
        completion_tokens: ra.completion_tokens,
        cached_prompt_tokens: ra.cached_prompt_tokens,
        gpu_seconds: ra.gpu_seconds,
        cpu_seconds: 0.0,
        cpu_seconds_observed: false,
        dollars_gpu: da.gpu,
        dollars_tokens: da.tokens,
        symbolic_correct: ra.symbolic_correct,
        wall_clock_ms: ra.wall_clock_ms,
        tokens_estimated: ra.tokens_estimated,
    };

    // Configuration B: CPU executors for the symbolic part, model for synthesis.
    let mut config_b = QueryMetrics {
        symbolic_correct: true,
        ..QueryMetrics::default()
    };
    if has_symbolic {
        let run = execute_operations(
            vec![datalog_op(&query.id, &query.edges)],
            None,
            PlannerConfig::default(),
        );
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
        config_b.wall_clock_ms += run.receipts.iter().map(|r| r.cost.latency_ms).sum::<f64>();
        config_b.symbolic_correct = closure_from_receipts(&run) == naive_closure(&query.edges);
    }
    if !query.synthesis_prompt.is_empty() {
        let prompt = if has_symbolic {
            let producer_id = format!("{}-symbolic", query.id);
            let outcome = execute_until_synthesis(
                vec![
                    datalog_op(&producer_id, &query.edges),
                    bound_synthesis_op(
                        &format!("{}-synthesis", query.id),
                        &producer_id,
                        &query.synthesis_prompt,
                    ),
                ],
                None,
                PlannerConfig::default(),
            );
            let ExecutionOutcome::PendingSynthesis(pending) = outcome else {
                panic!("bucket 3 binding pipeline must stop at synthesis")
            };
            pending
                .requests
                .first()
                .expect("one synthesis request")
                .prompt
                .clone()
        } else {
            query.synthesis_prompt.clone()
        };
        let rb = provider.complete(&prompt, false, true, "", seed);
        let db = dollars(rate, &rb);
        config_b.prompt_tokens += rb.prompt_tokens;
        config_b.completion_tokens += rb.completion_tokens;
        config_b.cached_prompt_tokens += rb.cached_prompt_tokens;
        config_b.gpu_seconds += rb.gpu_seconds;
        config_b.dollars_gpu += db.gpu;
        config_b.dollars_tokens += db.tokens;
        config_b.wall_clock_ms += rb.wall_clock_ms;
        config_b.tokens_estimated |= rb.tokens_estimated;
    }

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
        _ => Box::new(MockProvider),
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

    match command {
        "run" => {
            let provider_name = flag("--provider", "mock");
            let date = flag("--date", "mock");
            let seeds = parse_u64_list(&flag("--seeds", ""), &DEFAULT_SEEDS);
            let watermark = small_n_gate(&provider_name, &seeds, has("--allow-small-n"));
            let provider = build_provider(&provider_name);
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
            let provider_name = flag("--provider", "mock");
            let seeds = parse_u64_list(&flag("--seeds", ""), &DEFAULT_SEEDS);
            let ks = parse_usize_list(&flag("--ks", ""), &[2, 3, 4, 6, 8]);
            let ns = parse_usize_list(&flag("--ns", ""), &[50, 200, 1000]);
            let bs = parse_usize_list(&flag("--bs", ""), &[2, 4]);
            let _ = small_n_gate(&provider_name, &seeds, has("--allow-small-n"));
            let provider = build_provider(&provider_name);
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
    use super::*;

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
