//! Metrics, statistical aggregation, table rendering, and difficulty curves.
//!
//! A run measures every query once per seed. A published cell is the mean over
//! the seed list; a footnote block carries the standard deviation. The
//! table shows dual dollars (GPU-second and token lanes) plus token counts, and
//! its header embeds the invocation line, git SHA, and seed list. Curves
//! sweep bucket 1 over hop depth, node count, and branching, emitting a CSV and
//! one PNG per (n, b). Curves from the mock provider show its programmed accuracy
//! and only exercise the plotting path.

use std::fs;
use std::path::Path;

use plotters::prelude::*;
use serde::Serialize;
use serde_json::Value;

/// One query's measured cost, for one config.
#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct QueryMetrics {
    pub prompt_tokens: f64,
    pub completion_tokens: f64,
    pub cached_prompt_tokens: f64,
    pub gpu_seconds: f64,
    pub cpu_seconds: f64,
    /// False means the numeric total is incomplete, including legacy artifacts
    /// with no observation field. Measured zero is represented by true + 0.
    pub cpu_seconds_observed: bool,
    pub dollars_gpu: f64,
    pub dollars_tokens: f64,
    pub symbolic_correct: bool,
    /// Host-observed end-to-end elapsed time for this config's own path, with
    /// the shared oracle excluded. Runs predating that seam reported the sum of
    /// their components' durations instead; a results file's `wall_clock_basis`
    /// says which basis applies, and its absence means the older one.
    pub wall_clock_ms: f64,
    pub tokens_estimated: bool,
}

/// A bucket's summed cost and mean quality for one seed.
#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct SeedAggregate {
    pub prompt_tokens: f64,
    pub completion_tokens: f64,
    pub cached_prompt_tokens: f64,
    pub gpu_seconds: f64,
    pub cpu_seconds: f64,
    /// False means the numeric total is incomplete, including legacy artifacts
    /// with no observation field. Measured zero is represented by true + 0.
    pub cpu_seconds_observed: bool,
    pub dollars_gpu: f64,
    pub dollars_tokens: f64,
    pub symbolic_correct_rate: f64,
    /// Summed `QueryMetrics::wall_clock_ms` over a bucket's queries; see the
    /// basis note there.
    pub wall_clock_ms: f64,
}

impl SeedAggregate {
    pub fn of(metrics: &[QueryMetrics]) -> Self {
        let n = metrics.len().max(1) as f64;
        let mut a = SeedAggregate {
            cpu_seconds_observed: !metrics.is_empty()
                && metrics.iter().all(|metric| metric.cpu_seconds_observed),
            ..SeedAggregate::default()
        };
        for m in metrics {
            a.prompt_tokens += m.prompt_tokens;
            a.completion_tokens += m.completion_tokens;
            a.cached_prompt_tokens += m.cached_prompt_tokens;
            a.gpu_seconds += m.gpu_seconds;
            a.cpu_seconds += m.cpu_seconds;
            a.dollars_gpu += m.dollars_gpu;
            a.dollars_tokens += m.dollars_tokens;
            a.symbolic_correct_rate += if m.symbolic_correct { 1.0 } else { 0.0 };
            a.wall_clock_ms += m.wall_clock_ms;
        }
        a.symbolic_correct_rate /= n;
        a
    }

    pub fn total_dollars(&self) -> f64 {
        self.dollars_gpu + self.dollars_tokens
    }
}

/// Mean and standard deviation of a cell over the seed list.
#[derive(Clone, Debug, Default, Serialize)]
pub struct ConfigStats {
    pub mean: SeedAggregate,
    pub sd: SeedAggregate,
    pub seeds: usize,
}

/// Sample mean and standard deviation (n-1); sd is 0 for a single sample.
fn mean_sd(values: &[f64]) -> (f64, f64) {
    let n = values.len();
    if n == 0 {
        return (0.0, 0.0);
    }
    let mean = values.iter().sum::<f64>() / n as f64;
    let sd = if n < 2 {
        0.0
    } else {
        let var = values.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / (n as f64 - 1.0);
        var.sqrt()
    };
    (mean, sd)
}

macro_rules! field_stats {
    ($seeds:expr, $mean:expr, $sd:expr, $($field:ident),+ $(,)?) => {
        $(
            let vals: Vec<f64> = $seeds.iter().map(|s| s.$field).collect();
            let (m, d) = mean_sd(&vals);
            $mean.$field = m;
            $sd.$field = d;
        )+
    };
}

pub fn config_stats(seeds: &[SeedAggregate]) -> ConfigStats {
    let mut mean = SeedAggregate::default();
    let mut sd = SeedAggregate::default();
    field_stats!(
        seeds,
        mean,
        sd,
        prompt_tokens,
        completion_tokens,
        cached_prompt_tokens,
        gpu_seconds,
        cpu_seconds,
        dollars_gpu,
        dollars_tokens,
        symbolic_correct_rate,
        wall_clock_ms,
    );
    mean.cpu_seconds_observed =
        !seeds.is_empty() && seeds.iter().all(|seed| seed.cpu_seconds_observed);
    sd.cpu_seconds_observed = mean.cpu_seconds_observed;
    ConfigStats {
        mean,
        sd,
        seeds: seeds.len(),
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct BucketResult {
    pub bucket: u8,
    pub query_count: usize,
    pub seeds: usize,
    pub config_a: ConfigStats,
    pub config_b: ConfigStats,
    pub total_dollars_saved: f64,
    pub gpu_seconds_saved: f64,
    pub symbolic_correct_gain: f64,
}

#[derive(Clone, Debug, Serialize)]
pub struct BenchResults {
    pub provider: String,
    pub date: String,
    /// The rates.toml key the dollars are priced against.
    pub pricing_model: String,
    /// What actually generated the tokens.
    pub served_model: String,
    pub rate_retrieved_on: String,
    /// The exact command line that produced this run.
    pub invocation: String,
    pub git_sha: String,
    pub seeds: Vec<u64>,
    pub small_n_watermark: bool,
    pub cold_start_ms: f64,
    /// How this run timed the wall-clock column. Additive: artifacts written
    /// before the host-observed seam have no field, and their wall ms is the sum
    /// of component durations. Rendering stays byte-identical for those files.
    pub wall_clock_basis: String,
    pub buckets: Vec<BucketResult>,
}

fn f(value: &Value, key: &str) -> f64 {
    value[key].as_f64().unwrap_or(0.0)
}

/// How a run written by this harness times its wall-clock column. Recorded in
/// every new results file so a reader can tell it apart from the older
/// sum-of-components basis, which left no field at all.
pub const WALL_CLOCK_BASIS: &str =
    "host-observed end-to-end elapsed per config, shared oracle evaluation excluded";

/// Render the README benchmark table from a results JSON. Byte-stable for a
/// given results file so the README is generated, not hand-written.
pub fn render_table(results: &Value) -> String {
    let mut out = String::new();
    let served = results["served_model"]
        .as_str()
        .unwrap_or_else(|| results["model"].as_str().unwrap_or("?"));
    let pricing = results["pricing_model"]
        .as_str()
        .or_else(|| results["model"].as_str())
        .unwrap_or("?");
    let seeds: Vec<i64> = results["seeds"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default();

    out.push_str(&format!(
        "Benchmark: served by {}, priced at the {} {} rate (retrieved {}), cold start {:.0} ms.\n",
        served,
        pricing,
        results["provider"].as_str().unwrap_or("?"),
        results["rate_retrieved_on"].as_str().unwrap_or("?"),
        f(results, "cold_start_ms"),
    ));
    out.push_str(&format!(
        "Invocation: {} | git {} | seeds {:?}\n",
        results["invocation"].as_str().unwrap_or("?"),
        results["git_sha"].as_str().unwrap_or("unknown"),
        seeds,
    ));
    if results["small_n_watermark"].as_bool().unwrap_or(false) {
        out.push_str("WATERMARK: small-n run (fewer than 5 seeds); not publishable.\n");
    }
    // Disclosed only when the run recorded it, so historic tables render exactly
    // as before: their basis is the older sum-of-components one.
    if let Some(basis) = results["wall_clock_basis"].as_str() {
        out.push_str(&format!("Wall clock basis: {basis}.\n"));
    }
    out.push('\n');

    out.push_str(
        "| Bucket | Config | $ gpu-s | $ tok | prompt tok | completion tok | GPU s | CPU s | wall ms | symbolic |\n",
    );
    out.push_str("|---|---|---:|---:|---:|---:|---:|---:|---:|---:|\n");
    let labels = ["", "1 symbolic", "2 control", "3 mixed"];
    let empty = Vec::new();
    for bucket in results["buckets"].as_array().unwrap_or(&empty) {
        let idx = bucket["bucket"].as_u64().unwrap_or(0) as usize;
        let label = labels.get(idx).copied().unwrap_or("?");
        for (config, key) in [("A pure-LLM", "config_a"), ("B offload", "config_b")] {
            let m = &bucket[key]["mean"];
            let cpu = if m["cpu_seconds_observed"].as_bool().unwrap_or(false) {
                format!("{:.3}", f(m, "cpu_seconds"))
            } else {
                "unobserved".to_string()
            };
            out.push_str(&format!(
                "| {label} | {config} | {:.6} | {:.6} | {:.0} | {:.0} | {:.3} | {} | {:.0} | {:.0}% |\n",
                f(m, "dollars_gpu"),
                f(m, "dollars_tokens"),
                f(m, "prompt_tokens"),
                f(m, "completion_tokens"),
                f(m, "gpu_seconds"),
                cpu,
                f(m, "wall_clock_ms"),
                f(m, "symbolic_correct_rate") * 100.0,
            ));
        }
    }

    // Standard-deviation footnote for the dollar columns.
    out.push_str("\nStandard deviation over seeds ($ gpu-s / $ tok):\n");
    for bucket in results["buckets"].as_array().unwrap_or(&empty) {
        let idx = bucket["bucket"].as_u64().unwrap_or(0) as usize;
        let label = labels.get(idx).copied().unwrap_or("?");
        for (config, key) in [("A", "config_a"), ("B", "config_b")] {
            let sd = &bucket[key]["sd"];
            out.push_str(&format!(
                "  {label} {config}: {:.6} / {:.6}\n",
                f(sd, "dollars_gpu"),
                f(sd, "dollars_tokens"),
            ));
        }
    }

    // Bucket 2 sends identical prompts in both configs, so its delta is model
    // output variance rather than an offload effect.
    if let Some(control) = results["buckets"].as_array().and_then(|b| b.get(1)) {
        let total = |m: &Value| f(m, "dollars_gpu") + f(m, "dollars_tokens");
        out.push_str(&format!(
            "\nBucket 2 control $ delta: {:.6} (identical prompts; the difference is model output variance).\n",
            (total(&control["config_a"]["mean"]) - total(&control["config_b"]["mean"])).abs()
        ));
    }
    out
}

// ----- Difficulty curves -----

/// One point on the difficulty sweep. `config`/`model`/`k`/`n`/`b`/`accuracy`/
/// `tokens`/`dollars` are the named columns; `seed` is carried so the row count
/// equals the full cartesian product times the seed list.
#[derive(Clone, Debug, Serialize)]
pub struct CurveRow {
    pub config: String,
    pub model: String,
    pub k: usize,
    pub n: usize,
    pub b: usize,
    pub seed: u64,
    pub accuracy: f64,
    pub tokens: f64,
    pub dollars: f64,
}

pub fn write_curves_csv(rows: &[CurveRow], path: &Path) -> std::io::Result<()> {
    let mut out = String::from("config,model,k,n,b,seed,accuracy,tokens,dollars\n");
    for r in rows {
        out.push_str(&format!(
            "{},{},{},{},{},{},{:.4},{:.1},{:.6}\n",
            r.config, r.model, r.k, r.n, r.b, r.seed, r.accuracy, r.tokens, r.dollars
        ));
    }
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    fs::write(path, out)
}

/// Render an accuracy-vs-depth PNG for one (n, b): one line per config. Headless
/// bitmap backend, no display required.
pub fn render_curve_png(
    path: &Path,
    n: usize,
    b: usize,
    series: &[(String, Vec<(usize, f64)>)],
) -> Result<(), Box<dyn std::error::Error>> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let root = BitMapBackend::new(path, (720, 480)).into_drawing_area();
    root.fill(&WHITE)?;
    let max_k = series
        .iter()
        .flat_map(|(_, pts)| pts.iter().map(|(k, _)| *k))
        .max()
        .unwrap_or(8)
        .max(1);
    let min_k = series
        .iter()
        .flat_map(|(_, pts)| pts.iter().map(|(k, _)| *k))
        .min()
        .unwrap_or(2);
    let mut chart = ChartBuilder::on(&root)
        .caption(
            format!("Accuracy vs hop depth (n={n}, b={b})"),
            ("sans-serif", 24),
        )
        .margin(16)
        .x_label_area_size(40)
        .y_label_area_size(50)
        .build_cartesian_2d(min_k..max_k, 0.0f64..1.05)?;
    chart
        .configure_mesh()
        .x_desc("hop depth k")
        .y_desc("symbolic accuracy")
        .draw()?;
    let palette = [RED, BLUE, GREEN, MAGENTA];
    for (i, (name, pts)) in series.iter().enumerate() {
        let color = palette[i % palette.len()];
        chart
            .draw_series(LineSeries::new(pts.iter().map(|(k, a)| (*k, *a)), color))?
            .label(name.clone())
            .legend(move |(x, y)| PathElement::new(vec![(x, y), (x + 20, y)], color));
        chart.draw_series(
            pts.iter()
                .map(|(k, a)| Circle::new((*k, *a), 3, color.filled())),
        )?;
    }
    chart
        .configure_series_labels()
        .background_style(WHITE.mix(0.8))
        .border_style(BLACK)
        .draw()?;
    root.present()?;
    Ok(())
}

#[cfg(test)]
mod observation_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn cpu_observation_distinguishes_unobserved_from_measured_zero() {
        let unobserved = QueryMetrics::default();
        let observed_zero = QueryMetrics {
            cpu_seconds_observed: true,
            ..QueryMetrics::default()
        };
        let missing = config_stats(&[SeedAggregate::of(&[unobserved])]);
        let measured = config_stats(&[SeedAggregate::of(&[observed_zero])]);
        assert_eq!(missing.mean.cpu_seconds, measured.mean.cpu_seconds);
        assert!(!missing.mean.cpu_seconds_observed);
        assert!(measured.mean.cpu_seconds_observed);
        assert!(!SeedAggregate::of(&[observed_zero, unobserved]).cpu_seconds_observed);
        assert!(!config_stats(&[]).mean.cpu_seconds_observed);
        let table = render_table(&json!({
            "buckets": [{"bucket": 1, "config_a": missing, "config_b": measured}]
        }));
        let a = table
            .lines()
            .find(|line| line.contains("A pure-LLM"))
            .unwrap();
        let b = table
            .lines()
            .find(|line| line.contains("B offload"))
            .unwrap();
        assert!(a.contains("unobserved"));
        assert!(!b.contains("unobserved"));
        assert!(b.contains("0.000"));
        let legacy = render_table(&json!({
            "buckets": [{"bucket": 1, "config_a": {"mean": {"cpu_seconds": 0.0}}}]
        }));
        assert!(legacy
            .lines()
            .find(|line| line.contains("A pure-LLM"))
            .unwrap()
            .contains("unobserved"));
    }
}
