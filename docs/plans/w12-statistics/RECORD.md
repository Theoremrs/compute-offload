# W12: source-dependent conjunctions

The opt-in Rust profile in `src/conjunction.rs` evaluates the conjunction of
the supplied source-labelled assertions. A host explicitly chooses one latent
for all assertions from a source, or independent latents for distinct
assertions. Cross-source independence is separate and explicit. A repeated
`(source, proposition)` with the same prior adds no observation; conflicting
priors are refused. Shared latents require a single common prior.

`Backend::assess` admits bounded input before dispatch. It emits only indexed
facts and a positive conjunction, not caller-provided code or a general
statistical query. A report binds the model, source/data revision, assumptions
and host-attested deployment. The worker compiles with ProbLog 2.3.0 and
PySDD 1.0.7 only; the result is binary64 weighted model counting, not an
exact arithmetic certificate, error interval, or claim about model adequacy.
Priors are declared rather than calibrated. Source ambiguity and statistical
uncertainty are not estimated; there is no Monte Carlo sampling. The worker
refuses a prior its parser changed or a strictly positive model that
underflowed to zero.

## Installed backend evidence

On x86-64 Linux with CPython 3.11.6, the fixture returns 0.9 for a shared
latent and 0.81 with explicitly independent assertions. Repeating an
assertion changes neither the number nor the model identity. A process trace
(`strace -f -e trace=process`) of the independent fixture showed no process
creation inside the worker. Only the direct child is supervised. There is
no OS isolation or hard RSS bound and no guarantee about alternate engines or
deployments.

```sh
export UV_PROJECT_ENVIRONMENT=/absolute/path/problog-env
uv sync --locked --project workers/problog --python 3.11
export OFFLOAD_PROBLOG_PYTHON="$UV_PROJECT_ENVIRONMENT/bin/python"
"$OFFLOAD_PROBLOG_PYTHON" -B -m unittest discover -s workers/problog
cargo test --locked --no-default-features --lib conjunction::
cargo test --locked --no-default-features --test problog_conjunction -- --ignored --test-threads=1
```

No Python interpreter is needed for the default Rust suite. This slice does
not deliver conditioning, negation, correlated sources, causal inference,
adequacy diagnostics, an MCP route, or deployment cost qualification.
