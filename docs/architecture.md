# Compute Offload Architecture and Technical Requirements

Language-independent computation, evidence and capability support for Theorem and other hosts

Version 2.1 • 21 November 2026

Status: revised architecture and implementation requirements. This document supersedes the supplied 13 November v1 baseline while preserving its 68 requirement identifiers, 20 acceptance cases and required integrations. New requirements describe target behavior, not implemented features. Implementation owners are roles, not assigned individuals. Document version 2.0 does not itself change any wire-schema version.

The [implementation record](plans/offload-v2-runtime/RECORD.md) and
[requirements ledger](requirements.json) track work after the inspected baseline.

## Revision summary

The primary objective is to increase the set of tasks a model-driven system can complete correctly under an explicit budget. Compute Offload supplies computation, problem preparation, evidence, verification and actionable feedback before, between and after model calls. Cost and latency remain measured objectives alongside correctness, coverage and uncertainty.

This revision makes six changes, with an ownership clarification in v2.1:

1. Generalizes the architecture to language-independent contracts and polyglot engines. Rust is the existing coordinator implementation; it is not a requirement for engines, hosts or user tasks.
2. Preserves direct LOTUS and Palimpzest/Abacus integration and the upstream Aries migration. Kani/Verus move to optional language-agent profiles rather than the shared general-purpose runtime.
3. Corrects the equality-saturation ownership boundary: Theorem embeds `theorem-egraph` with a direct egglog dependency; standalone Compute Offload uses a distinct, RustyRedDB-hosted Datalog dependency that transitively reaches egglog but exposes no general-purpose equality operation. RustyRedDB separately hosts an egg-based query optimizer. The required work is an explicit upstream integration or migration, not merely enabling an existing Compute Offload capability.
4. Adds incremental derived-view maintenance and cvc5 syntax-guided synthesis with explicit provenance, completeness, candidate-validation and invalidation contracts.
5. Expands the capability catalog across Go, C/C++, JavaScript, Julia, R, Python, Lean and other compatible ecosystems, including CUE, HiGHS, FLINT/Arb and scientific/statistical workers.
6. Updates the implementation baseline for merged W1 work and adds delivery gates for polyglot semantics, mathematical assurance, verification feedback and capability improvement.

**Reading guide:** Sections 1–11 retain and update the core design; Section 12 is the capability catalog; Sections 13–17 specify new engine/feedback/runtime behavior; Sections 18–20 cover migration, delivery and retained decisions; Section 21 is the source register.

**Scope discipline:** capability families in the catalog remain visible even when their backend is optional or selected later. A selected profile is a deliverable to qualify through the public entry point; optional installation does not mean a name-only adapter is sufficient. Alternative backends are recorded choices, not a mandate to deploy duplicate engines.

## 1 Purpose and architectural decisions

Compute Offload is the standalone execution and evidence layer around model reasoning. Theorem and other hosts submit known procedures or model-proposed typed problems. The module prepares inputs, computes or searches, checks applicable obligations, and returns compact results with evidence and recoverable detail. It can perform work before an initial model call when the procedure is known, between calls during investigation, and after a candidate or answer requires checking.

The capability hypothesis is that a model can solve more tasks when the environment performs reliable subcomputations and exposes useful feedback. The model must still interpret the task and use the result correctly. The system therefore treats formalization, execution, verification and final interpretation as separate responsibilities. A solver result is conditional on the encoded problem; source extraction and learned judgments retain their uncertainty.

The environment keeps large corpora, intermediate relations, state and artifacts addressable without repeatedly injecting them into context. It can prepare query-specific evidence, preserve conflicting interpretations, search for assignments or small functions, verify a proposed result and maintain conclusions as sources change. End users are not required to write an implementation language or a formal DSL.

Nine decisions govern the design.

1. **Standalone ownership.** The reusable runtime, adapters and canonical interfaces belong in Compute Offload or reusable upstream packages. Theorem owns application policy, user interaction and host integrations.
2. **Language-independent public semantics.** Contracts and conformance determine compatibility. Engines may be libraries, local/remote workers or compatible Wasm components written in any suitable language.
3. **Preserved direct integrations.** Actual LOTUS and Palimpzest with Abacus remain required project deliverables and optional deployment dependencies. Porting selected algorithms does not replace those commitments.
4. **Preserved Aries migration.** The existing Theorem scheduling/assignment behavior must be migrated with parity before its embedded implementation is retired. General action/HTN planning is a distinct extension.
5. **Migrate or integrate equality machinery into standalone Compute Offload.** Theorem owns embedded `theorem-egraph`/egglog integration; RustyRedDB hosts reusable equality crates, including a separate egg-based query optimizer. Neither repository location implies standalone Compute Offload has a first-class general equality capability. Qualify an upstream public adapter instead of duplicating or silently relying on Theorem internals.
6. **One enclosing authority.** Run identities, budgets, capabilities, evidence, checkpoints and final acceptance remain coherent. An inner optimizer owns only its admitted fragment.
7. **Actionable evidence and feedback.** Results retain what was asked, input interpretation, assumptions, scope and available witnesses/counterexamples/diagnostics. Integrity, feasibility, learned support and formal proof remain different claims.
8. **Versioned maintenance and reuse.** Derived views, generated routines and checked results carry applicability conditions and invalidation dependencies. Freshness does not increase semantic certainty.
9. **Complete scope with staged delivery.** Existing requirements remain identifiable. New capabilities have explicit profiles, owners and acceptance gates; an optional backend is never advertised as installed or accepted without evidence.

General research, document analysis, allocation, planning, quantitative work and context preparation are first-class uses. Mott-oriented research and Theorem context management are demonstrations of the shared system, not domain rules embedded in the core. The architecture does not depend on training a new foundation model.

In this document, **MUST** defines an acceptance obligation. **SHOULD** permits an explicit, recorded exception. **MAY** identifies an extension. Profile-specific obligations apply when that profile is delivered or advertised; all selected profiles retain a delivery disposition. Proposed interfaces are design contracts, not claims about APIs already present.

## 2 Verified implementation baseline

This revision checked standalone Compute Offload at **dcec31bb9d73124997b3f98750b3535c7f6fdd02**, including its manifest and merged W1 execution record. It traced the standalone Datalog dependency to RustyRedDB at **bf6e58ef633de88ae6e0816a9ac43db0bce6b942**, and independently inspected the embedded `compute-offload`, `datalog`, and `egraph` manifests plus the symbolic-engine ownership record in Theorem. Theorem and standalone are **different package graphs**, not interchangeable checkouts. These are source observations; this update did not execute a new build, benchmark, solver integration or deployment. W1 test/CI results are reported by the repository record, not rerun here. [S29–S31, S64]

The original v1 inspected Compute Offload at fe791d696af99c33418ca57175ec320d85c71688 and Theorem at 0b6e97d34d8de94f1cff133d61c9c93c8c8b66d2. Theorem's embedded Aries behavior and the pinned upstream-library details remain historical migration inputs from that inspection, not a new claim about Theorem's current deployed head. Recheck both repositories at the cutover gate. [S01–S15]

| Area | Source-backed position at this revision | Remaining acceptance boundary |
| --- | --- | --- |
| Planning and exact execution | Typed operations/candidates; Datalog, graph/set, discovered SMT backends and Pumpkin templates. | Polyglot/specialist profiles, richer lowering and full observed plan coordination. |
| Mixed bindings/context | W1 consumes resolved typed input; evidence/quality and omission handles are present. | Actual target-token accounting, richer evidence bundles and durable corpus recovery. |
| Quality admission | Explicit require/permit-degraded policies are admitted before dispatch; raw confidence does not substitute for quality. | Calibration authenticity, domain validity and end-to-end task acceptance. Legacy exploratory behavior remains explicit. |
| Budget and evidence | In-process reservation/reconciliation and typed receipt evidence are implemented in W1. | Shared recursive/process-wide admission, live provider leases and complete optimizer/helper accounting. |
| Cache | Producing evidence/quality/coverage are preserved; interpretation dependencies enter identity when declared. | Durable dependency invalidation, corrected entity identities and supported incremental maintenance. |
| Resumption | Initial execution and resume can receive injected registry/planner services; state carries references and budget snapshots. | Real process restart with corpus, inference and worker services; stale/duplicate attempt recovery. |
| Equality family | Theorem embeds `theorem-egraph` (direct egglog) behind `theorem-datalog`; standalone Compute Offload instead depends on RustyRedDB `rustyred-datalog` (transitive egglog), with no first-class general equality operation. RustyRedDB hosts a separate egg-based query optimizer that standalone does not import. | Port or integrate explicit, supported expression/query-rewrite adapters through the standalone public runtime; prove parity and assurance. |
| Aries | Existing embedded Theorem scheduling adapter is a preserved migration input; W1 did not migrate it. | W3 native parity, public standalone execution and downstream adoption. |
| LOTUS/Palimpzest | W1 explicitly leaves real semantic workers to W4. | Actual pinned libraries through the public runtime with accounting and failure semantics. |
| Generic execution | CodeExec is a host executor seam; no generic executor is shipped in the inspected core. | An actual qualified execution profile, recovery and resource/capability enforcement. |

### Equality machinery: ownership versus reachability

| Repository | Inspected ownership and dependency path | Standalone Compute Offload status |
| --- | --- | --- |
| Theorem | Embedded `compute-offload` depends on `theorem-datalog`, which depends on the local `theorem-egraph` crate with `egglog = 2.0.0`. Theorem's symbolic-engine record names these as discoverable homes. | **Not inherited** merely by importing or cloning the standalone repository. Migration/parity target. |
| RustyRedDB | Public `rustyred-datalog` depends on `rustyred-egraph` (egglog); a **separate** `rustyred-query-saturate` crate uses a vendored egg implementation for query-plan rewrites. | Datalog is a direct dependency; the egglog evaluator is transitive. Query saturation is **not** a direct Compute Offload dependency. |
| Standalone Compute Offload | Ships a Datalog executor, but no first-class general equality/saturation operation or import of `rustyred-query-saturate`. | **Integration pending**: explicit adapter, supported IR lowering, runtime registration, receipts and tests. |

This is a repository/feature ownership distinction, not a claim that no egglog code runs while an existing Datalog operation executes. The Datalog evaluator may use egglog internally, but that does not make it a general-purpose equality optimization API. The RustyRedDB pure engine exposes content-addressed rule packs, bounded saturation/extraction and typed relational witnesses; its invocation-oriented API is not, by itself, a durable live retraction service. The separate query optimizer accepts Rusty Red query IR, registries and graph revision, with explanations and replay checks. Presence of those implementations in Theorem or RustyRedDB must not be reported as completed upstream Compute Offload integration. [S29–S31, S64]

After the baseline inspection, standalone Compute Offload added a direct `rustyred-egraph` dependency for one [pure expression profile](../spec/decompose-contract.md#equality-rewrite). The query-specific optimizer is not integrated. See the [W9 delivery record](plans/w9-equality/RECORD.md) for evidence and remaining gates.

### Historical correctness gaps and present disposition

The original gap IDs remain regression obligations; describing all of them as still unfixed would be inaccurate.

| Gap | W1/source position | Still required |
| --- | --- | --- |
| G01 Mixed dependency loss | Resolved typed context addresses the inspected injection loss. | Preserve it through real worker restart and richer context packing; T02. |
| G02 Advisory quality floors | Explicit policy/admission blocks or labels degradation; confidence substitution removed in the W1 slice. | Genuine calibration/evaluation and compatibility policy; T03. |
| G03 Cache inflates certainty | Receipt evidence/quality/coverage and declared interpretation identity are retained. | Complete host dependency declarations and durable invalidation; T04. |
| G04 Resume loses services | Injected registry/planner can be passed to continuation. | Cross-process reopening of actual services; T05. |
| G05 Replan/fusion overstatement | Bound filter counts revise the ready synthesis route; fusion is proposal-only and does not discount admission. [W5 evidence](plans/w5-measured-planning/RECORD.md). | General measured revisions, live leases and combined-invocation evidence; T12/T13. |
| G06 String-based packing | Typed evidence and omission handles are present; character-based token estimate remains. | Actual token fit, support/contradiction bundles and richer constraints; T14. |
| G07 Structural evidence overstatement | W1 adds typed evidence and evidence-aware MCP instructions. | Textual entailment/support, profile-specific assurance and downstream truthful interpretation. |
| G08 Preprocessing/accounting | In-process admission/reservations are implemented. | Deliberate scheduling, recursive/worker/provider accounting and measured total outcomes. |

Existing source and reported checks justify the implemented slices, not automatic completion of all 68 v1 requirements. Sections 19 and 20 preserve remaining obligations and add the v2 capabilities.

## 3 Component ownership and system boundaries

| Component | Responsibility | Boundary |
| --- | --- | --- |
| Compute Offload core | Canonical contracts, mixed operation graph, delegated fragments, admission, execution state, results and receipts. | Independent of Theorem UI, business workflows and provider SDK choices. |
| Exact and structured executors | Queries, set/graph operations, Datalog, SMT, constraints, mathematics and other admitted profiles. | Implemented in any suitable language; guarantees are relative to inputs, interpretation and engine semantics. |
| Rewrite and synthesis adapters | Reuse equality engines; search for equivalent representations or constrained functions. | Supported pure IRs, fixed specifications, versioned rules and validation. |
| Incremental maintenance adapter | Apply source changes to supported derived views and invalidate affected results. | Source authority and historical evidence remain in corpus/state adapters. |
| Verification/repair controller | Dispatch checks and return usable evidence to bounded candidate revision. | Does not weaken the task, invent checker evidence or override the host. |
| LOTUS worker | Supported semantic operators, lazy pipeline rewrites, candidate operations and calibrated cascades. | Owns physical decisions inside its admitted fragment. |
| Palimpzest worker with Abacus | Sample implementations, estimate quality/cost/latency, select and execute a supported semantic plan. | Abacus is implemented within Palimpzest; it is not assumed to optimize arbitrary LOTUS or Rust internals. |
| Aries adapter | Joint assignment and temporal/resource feasibility for a declared task graph; current objective is makespan. | Does not invent the research strategy or judge prose correctness. |
| Pumpkin adapter | Context packing and other supported typed combinatorial problems. | Optimality concerns the supplied objective and constraints. |
| Agent or RLM controller | Inspect results, decide the next inquiry, submit additional bounded fragments and synthesize conclusions. | Uses the same capability scope and aggregate budget as its parent run. |
| Corpus and state adapters | Read source revisions, query relations, persist results, resolve evidence and reopen checkpoints. | Rusty Red is first class; file and in-memory adapters establish portability. |
| Theorem or another host | Credentials, application policy, actual resource leases, task acceptance and user-facing workflow. | Consumes the standalone implementation rather than duplicating planners and adapters. |

The request path is a loop. A host submits a known procedure or an agent proposes a typed fragment. Compute Offload validates it, resolves its source handles, selects an execution route and reserves budget. A semantic worker may optimize and execute its delegated region. Aries is used when placement, calendars or resource interactions justify temporal scheduling. Results become versioned evidence and bounded context; the agent can then answer or propose another fragment. Adaptive inquiry surrounds planned fragments rather than being hidden inside arbitrary optimizer code.

**CO-OWN-01 Standalone ownership.** The reusable runtime, solver adapters, semantic adapters and canonical schemas MUST be owned upstream. Acceptance: an independent host executes a representative mixed workload using the same public package and protocol that Theorem consumes, with no imports from Theorem application internals.

**CO-OWN-02 One public contract.** Library, MCP and worker entry points MUST share request, result, identity, error and receipt semantics. Acceptance: equivalent requests through two entry points preserve typed outcomes, lineage and version negotiation; unsupported schema versions fail explicitly.

**CO-OWN-03 Explicit deployment profiles.** Exact-only, scheduling, semantic-worker and specialist profiles MUST advertise their installed capabilities. Acceptance: the initial exact-only reference profile requires no Python runtime; requesting an absent backend returns a typed unavailable result before work is dispatched.

**CO-OWN-04 Single authority per decision.** Each plan revision MUST identify the owner of backend selection, inner physical choices, scheduling, resource admission and final task acceptance. Acceptance: a delegated optimizer cannot change unrelated operations, exceed its allowance or create an unapproved effect.

The current Rust coordinator remains a reference implementation. Package canonical schemas and protocol conformance separately from language bindings, host adapters and independently locked workers. A Go, Erlang/Elixir, JavaScript, Julia, R, Python, C/C++ or Lean worker can participate without moving application policy into that language. Another coordinator implementation must pass the same conformance obligations. Creating a crate or service for every logical interface is not required.

| Moment in a task | Environment work | What the model receives |
| --- | --- | --- |
| Before a model call | Relevant queries, unit/identity normalization, known derivations, consistency checks. | Prepared results, source scope, missing inputs and compact evidence. |
| Between calls | Solver/search execution, alternative candidates, discriminating checks and bounded repair. | Witnesses, counterexamples, unresolved obligations and available next operations. |
| After a proposal/draft | Applicable exact checks, source support, constraint validation and proof/test obligations. | Targeted feedback or an accepted result with its assurance scope. |
| Between user turns | Versioned updates, dependency invalidation and recomputation of supported views. | Changed conclusions and recoverable historical context. |

Known procedures may begin without inference; open-ended requests can require an interpretation call. This lifecycle does not claim universal inference-free planning.

## 4 Corpus and operation contracts

### Canonical objects

The public representation should be portable and serializable. Small control messages can use versioned JSON; large relations should use handles and, where measured benefit warrants it, a declared columnar transport such as Arrow IPC. Arrow support is proposed adapter work. Backend Python objects and pickle files are not the canonical interchange format.

| Object | Required information |
| --- | --- |
| Run request | Run and parent IDs, objective, corpus scope, policy profile, budget, deadline and capability references. |
| Corpus handle | Adapter identity, immutable snapshot, authorized scope, schema, source and extraction revisions, estimated size and supported reads. |
| Source reference | Source ID, content revision/hash, extraction version and typed locator such as byte range, page region or table cells. |
| Logical operation | Stable ID, operation/version, input bindings, schemas, natural-language predicate where applicable, dependencies, effects and quality policy. |
| Semantic fragment | Operation subgraph, source handles, allowed models/tools, objective, coverage mode, calibration allowance and materialization boundary. |
| Physical proposal | Backend and version, mapping from logical operations, estimates with units and provenance, supported guarantees, opaque regions and resource profile. |
| Schedule result | Plan/input revision, task assignments and intervals, time unit/horizon, duration-estimate provenance, resource snapshot, solver status, objective and evidence. |
| Result envelope | Value or relation handle, output schema, status, evidence class, source lineage, uncertainty, coverage, omissions and receipt references. |
| Context packet | Selected evidence bundles, exact and semantic values, citations, qualifications, omitted handles, token accounting and residual task. |
| Checkpoint | Schema and plan revision, completed receipts, pending operation/call IDs, authorized handle references, remaining reservations and recovery state. |
| Problem contract | Objective, interpretation/source mapping, variables, domains, units, constraints, uncertainty and immutable acceptance conditions. |
| Engine manifest | Adapter/protocol/runtime identities, admitted operation versions/theories, effects, checkpoint/cancellation and resource/evidence capabilities. |
| Witness or diagnostic | Checked obligation, assignment/constraint/source location, validator identity, scope and unresolved conditions. |
| Generated artifact | Specification/grammar/rule identities, candidate program/expression, validation result, imports and applicability/invalidation conditions. |
| Incremental view | Base snapshot, rule/query revision, update identities, completed frontier and provenance references. |

**CO-DATA-01 Lazy corpus access.** Corpus adapters MUST support bounded metadata inspection, source-range reads, batch reads, filtering/querying and explicit materialization. Acceptance: a corpus larger than the model context can be investigated without injecting the full corpus or embedding it in every checkpoint.

**CO-DATA-02 Stable evidence locations.** Sources MUST have immutable revisions and locators tied to extraction and segmentation versions. Acceptance: each citation resolves to the exact revision used by its run; later source edits do not silently change historical evidence.

**CO-DATA-03 Multiple representations.** Text, raw documents, tables and graph projections MUST coexist. Graph-derived candidates MUST retain links to underlying evidence. Acceptance: a relevant statement absent from the graph remains discoverable through source access, and a missing edge cannot be reported as an exhaustive negative finding.

**CO-DATA-04 Scoped handles and bounded transfer.** Handle resolution MUST enforce the current authorized scope, size limits and snapshot identity. Acceptance: inaccessible or expired handles fail explicitly; a worker cannot resolve a handle outside its granted scope, and cross-run reuse requires explicit delegation; large results remain addressable without uncontrolled copying.

**CO-DATA-05 Identity and revision changes.** Entity linking and deduplication MUST retain their supporting evidence and uncertainty. Acceptance: correcting an entity merge or extraction creates new derived identities or revisions, invalidates affected results and preserves the provenance of prior runs.

### Logical operations and semantic scope

The canonical intermediate representation describes what the computation means. The physical proposal describes how a supported backend will perform it. This separation allows the same logical request to use exact code, a learned specialist, a LOTUS fragment, a Palimpzest fragment or a host model request when those routes actually implement the declared semantics.

The semantic vocabulary includes filter, map, structured extraction, join, ranking/top-k, grouping/aggregation and candidate generation. Existing exact operations remain useful both before and after semantic work. For example, a model can extract typed dates, exact code can compare them, and a later model can explain the result. Similarity scores and graph neighborhoods are candidates or signals; they do not by themselves establish mission fit or eligibility.

**CO-IR-01 Typed operations.** Each operation MUST declare input/output schemas, version, dependencies, effect class, capability needs and quality/coverage policy. Acceptance: invalid types, undeclared dependencies and unsupported operation versions fail before execution; operator-specific output validation occurs before a result enters the graph.

**CO-IR-02 Binding preservation.** Nested and array bindings MUST resolve without losing false, zero, null or earlier semantic outputs. Acceptance: mixed exact and neural parents survive context injection, truncation and a persisted resume; missing paths and failed producers remain distinct typed errors.

**CO-IR-03 Honest lowering.** Backend compilation MUST preserve the requested operator semantics or reject the unsupported construct. Acceptance: join kind, grouping, ordering, approximation and output cardinality have explicit capability checks; no silent substitution changes the question being answered.

**CO-IR-04 Declared materialization.** Lazy fragments MUST identify where results become visible to the agent or another backend. Acceptance: the optimizer can rewrite supported internal operations, but cannot optimize across arbitrary agent code, external effects or unmodeled callbacks as if their semantics were known.

**CO-IR-05 Explicit effects.** Pure computation, scoped reads, writes and external actions MUST be distinguished. Acceptance: retries, caching and speculative work follow the effect class; a model-generated payload cannot execute a new effect merely because it parses as JSON.

## 5 Runtime and recursive investigation

RLM-style access treats the corpus as an external object that the model can inspect and compute over. The model sees metadata and selected observations, uses tools or sandboxed code to request operations, and can delegate bounded subquestions. Large intermediates stay in the environment. The published RLM mechanism motivates this interface; lazy Rusty Red relations and Compute Offload fragments are our proposed adaptation. [S16, S17]

A known context-preparation procedure can run before the first model call. An open-ended research question usually needs at least one interpretation or planning call. Thereafter, the runtime can alternate exact operations, semantic workers and model synthesis. The objective is to place each part of the work appropriately and measure the total outcome, not to promise that useful planning always happens without inference.

The outer investigator can submit another fragment when a result exposes a missing source, contradiction or new question. The existing fixed DAG remains a useful execution unit. Adding adaptive fragments is separate from selecting a cheaper implementation for an already declared operation.

**CO-RUN-01 Injectable services.** Initial execution, continuation, retry and restart MUST receive the same runtime-services contract for corpus access, executors, inference, checkpoints, leases and telemetry. Acceptance: real custom native and worker backends execute after process restart; serialized state contains references rather than credentials or live pointers.

**CO-RUN-02 Durable continuation.** Checkpoints MUST bind snapshot, plan revision, pending request identities and completed outputs. Acceptance: duplicate, missing, unknown or schema-invalid synthesis replies cannot silently advance a run; old checkpoint versions are migrated or explicitly rejected.

**CO-RUN-03 Bounded adaptive fragments.** An investigator MUST be able to append or supersede unstarted fragments through validation. Acceptance: a discovered contradiction can trigger a new source query without rebuilding completed work; stale plan revisions cannot overwrite newer decisions.

**CO-RUN-04 Recursive budgets and capabilities.** Child inquiries MUST inherit narrower or equal scopes and share the parent's cumulative budget. Acceptance: recursion depth, call count, output size, wall time and concurrent work are bounded across the entire tree; spawning children cannot reset limits.

**CO-RUN-05 Deliberate scheduling.** The executor MUST schedule ready work according to dependencies, priorities, resources and useful overlap. Acceptance: it can run independent preprocessing while waiting for inference, without claiming that every CPU task must precede every model call or delaying a critical model request behind irrelevant work.

**CO-RUN-06 Cancellation and recovery.** Cancellation and deadlines MUST propagate to workers and model admission. Acceptance: completed results are retained, new calls stop, and already dispatched calls are reconciled as completed, failed or uncertain; unknown external outcomes are not automatically replayed.

**CO-RUN-07 Controlled code execution.** Any RLM REPL, agentic semantic operator or CodeExec route MUST use a declared execution environment and host capabilities. Acceptance: code cannot escape its source, network, tool or resource scope; a missing CodeExec executor is reported explicitly. The current standalone core does not ship a general CodeExec engine. [S01]

A REPL in a supported language can be an agent-facing environment while canonical state remains in versioned contracts and storage adapters. Direct use of the upstream RLM implementation is compatible with this design if it obeys these interfaces. It does not replace the common budget, evidence or recovery contract.

## 6 Direct LOTUS and Palimpzest integrations

### Integration decision

Use the real libraries. LOTUS provides a public lazy pipeline interface with optimization and execution; its operator surface includes semantic transformations and retrieval-related operations. Palimpzest's public `optimize_and_run()` workflow invokes Abacus to sample candidate implementations, estimate their performance, choose a physical plan and execute it. These are useful capabilities to integrate rather than independently reproduce. [S18–S23]

The adapters are peers. Compute Offload selects which backend owns a supported fragment. LOTUS can optimize its fragment; Abacus can optimize a Palimpzest fragment. Running both optimizers over the same hidden decisions is not the default architecture. Making Abacus optimize LOTUS implementations would require explicit physical operator adapters and compatible measurements; it is a retained extension with a separate decision gate.

### LOTUS adapter

The adapter constructs a LazyFrame from canonical operations, binds authorized input relations and maps results back to stable row and evidence identities. It can use lazy rewrites and cascades where supported. Cascade calibration can itself execute models, so its work must consume a reserved calibration allowance. Saved Python pipelines may be trusted backend-specific auxiliary artifacts, but the durable source of truth is neutral IR plus pinned configuration. [S18–S20]

Cascade precision and recall targets are relative to the configured oracle's decisions, subject to sampling assumptions and a declared failure probability. They do not guarantee the truth of source claims or preserve accuracy under arbitrary domain shift. [S19]

LOTUS supports scoped settings through `settings.context`; direct `configure` mutates shared configuration. The adapter must test configuration propagation through library-created threads and avoid cross-run state leakage. Main, helper, retrieval and reranking models are separate paths that need explicit provider and budget coverage. Usage checks after responses are useful accounting but do not enforce a strict global pre-call cap. [S20]

### Palimpzest and Abacus adapter

The initial adapter can delegate a whole semantic fragment through `optimize_and_run()`, while retaining the enclosing budget and receipts. Source code contains separable internal optimizer and execution methods, but a stable portable public physical-plan export is not assumed. If the backend cannot expose every decision, the receipt must mark the internal region opaque and report only measurements actually available. [S21, S23]

Use an explicit, version-tested configuration object. At the inspected pin, not all high-level keyword arguments are forwarded uniformly. Provider paths also differ: most use LiteLLM, while a direct Gemini path exists. An endpoint-compatible broker can support selected routes, but universal routing requires adapter work and conformance tests. Endpoint-backed local model metadata currently assigns zero token dollar prices; proxying paid models through that route requires corrected estimates. [S23]

At the inspected v1 Palimpzest pin, provider exceptions can become false filter/join decisions or null extraction fields. This is a material research correctness issue. The adapter must preserve failed or unknown execution state and prevent service failures from becoming evidence that a document is irrelevant. If the chosen upstream API does not expose enough information, a narrow pinned adapter or upstream change is required before that route passes acceptance. [S23]

### Worker protocol and operator capabilities

Each worker advertises its library, adapter and protocol versions; supported operators; input/output shapes; model features; global-operation requirements; checkpoint ability; and cancellation limits. The host submits a typed fragment with source handles, constraints and allowance. The worker reports planning/calibration and execution events, then returns canonical results and lineage. Every invocation is correlated to the enclosing run.

| Operation family | Adapter obligation |
| --- | --- |
| Map and filter | Preserve input row identity and distinguish rejection from failed evaluation. |
| Extraction and splitting | Retain one-to-many lineage, schema validation and source spans for each extracted claim. |
| Semantic join | Declare supported join kinds and candidate scope; LOTUS semantic joins at the inspected v1 pin support inner joins, not unrestricted SQL join semantics. |
| Rank and top-k | State whether ranking covers the full relation or a candidate subset; preserve global ordering semantics across partitions. |
| Aggregate and grouping | Link the aggregate to its member evidence and report omitted or failed members. |
| Deduplication and entity matching | Preserve uncertainty and reversible identity decisions. |
| Search and candidate generation | Separate retrieval recall from the accuracy of subsequent semantic judgments. |
| Agentic per-record work | Inherit parent model/tool capabilities and budgets; expose nested work and effects. |

Partitioning is an execution choice, not permission to change semantics. Concatenating independent batch aggregates or batch top-k outputs is insufficient without a correct global combination step. A join over retrieved candidates is not an exhaustive corpus join.

**CO-SEM-01 Real LOTUS route.** A pinned LOTUS library MUST execute supported fragments through Compute Offload's public entry point. Acceptance: a real library run returns schemas, identities, lineage, model-call accounting and explicit unsupported outcomes; a class with the backend's name or a stub does not satisfy this requirement.

**CO-SEM-02 Real Abacus route.** A pinned Palimpzest library with Abacus MUST compare multiple physical implementations on a supported workload. Acceptance: measurements, sampling expense, selected route and held-out evaluation are retained; prior-only execution is distinguished from measured optimization.

**CO-SEM-03 Isolated environments.** LOTUS and Palimpzest MUST have separate locked environments at the inspected dependency pins. Acceptance: independently reproducible installs and worker version handshakes succeed; the initial exact-only deployment remains independent of both Python environments. LOTUS requires NumPy below 2 and sentence-transformers below 4, while Palimpzest pins NumPy 2.0.2 and sentence-transformers 5.0.0. [S24, S25]

**CO-SEM-04 Complete inference mediation.** Supported completion, helper, judge, embedding, reranking and agent-tool paths MUST obey the host's inference and capability boundary. Acceptance: instrumented runs prove every path is accounted for and authorized; required log probabilities, structured output and modalities are verified, and unsupported or silently dropped parameters cannot qualify a route as supported.

**CO-SEM-05 Failure preservation.** Worker, provider, parsing and schema failures MUST remain failed, partial or unknown results. Acceptance: injected provider outages cannot become negative semantic labels or successful empty extractions, including the Palimpzest failure path described above.

**CO-SEM-06 Neutral durable plans.** Persisted cross-process plans MUST use canonical contracts and pinned dependencies. Acceptance: no untrusted pickle is required to reopen a run; a worker restart either resumes a declared checkpoint or explicitly restarts a bounded fragment with duplicate-call accounting.

**CO-SEM-07 Honest capability and lineage mapping.** Each advertised operator MUST have a tested lowering, lineage recipe and coverage contract. Acceptance: joins, aggregates, ranking and one-to-many extraction preserve source identity under empty, duplicate, partial and partitioned inputs; unsupported global semantics are refused.

## 7 Aries migration and temporal scheduling

The v1 inspection found that Theorem embeds `aries-solver` at revision `fd5d0d41f66f12060156edcbb224b6c9f4d37176`. Its temporal adapter jointly assigns declared tasks to eligible agents and selects start times. It supports precedence, pins, calendars, cumulative agent capacity, shared resource limits and disjunctive groups, with a finite horizon and makespan objective. The host invokes it alongside Pumpkin context packing. This is existing source functionality to move upstream. [S10–S14]

That inspected adapter is a scheduling model over a fixed task graph. It does not select arbitrary semantic implementations, invent research methods or expose a general hierarchical planner. The upstream Aries solver and its higher-level planning components are separate; the imported README marks older planning components deprecated and the newer engine experimental. A general HTN/PDDL integration requires its own contract and evidence. [S15]

Scheduling follows semantic plan selection or an explicitly bounded iteration between selection and feasibility. A delegated worker exposes schedulable granularity: a whole opaque fragment, declared batches, or individual tasks where supported. Aries schedules only what the adapter actually exposes. The host still admits work through live leases and rate limits because estimated durations and relative start positions do not reserve real resources.

**CO-ARI-01 Upstream native adapter.** Standalone Compute Offload MUST receive Theorem's temporal types, dispatch, pinned dependency, evidence behavior and relevant tests. Acceptance: a standalone public call invokes real Aries; disabling the feature returns unavailable rather than substituting another solver; Theorem consumes the upstream API.

**CO-ARI-02 Constraint parity.** Migration MUST preserve task identity, eligibility, assignments, time units, pins, calendars, precedence, exclusivity, cumulative capacities and horizon validation. Acceptance: existing fixtures and a bounded exhaustive oracle agree, and an independent schedule validator rejects invalid returned assignments or intervals.

**CO-ARI-03 Typed solver outcomes.** Optimal, feasible, infeasible, unknown, invalid and unavailable outcomes MUST remain distinct. Acceptance: a timeout without an incumbent cannot be labeled infeasible or dispatched; accepting a feasible incumbent is an explicit policy choice.

**CO-ARI-04 Evidence distinctions.** Solver status, schedule validation, objective optimality, receipt integrity and mathematical proof MUST be separate fields. Acceptance: Aries receipts retain their solver-result classification and do not acquire proof claims or semantic-quality success labels from generic numeric mappings.

**CO-ARI-05 Live admission and replanning.** Scheduling MUST compose with host leases and versioned replan state. Acceptance: actual latency cannot oversubscribe protected capacity; started or accepted work remains pinned; completed effects are not repeated; measured milliseconds are never substituted into relative-unit schedules.

**CO-ARI-06 Bounded and explicit models.** Solve size, integer domain, horizon, timeout and cancellation behavior MUST be bounded and advertised. Acceptance: unsupported combined objectives or optional implementation alternatives are rejected or represented by a separately versioned extension, not implied by the existing makespan adapter.

The CP receipt quality constants observed at the v1 Theorem pin for optimal, feasible and unknown outcomes must not train semantic calibration. Similarly, Aries elapsed wall time must not be relabeled measured CPU time when CPU consumption is unobserved. [S12]

## 8 Planning capability, cost and quality

The runtime separates three decisions: what inquiry to perform, how to implement a declared computation, and when/where to execute admitted work. The agent or stored procedure owns the first; Compute Offload and a delegated semantic optimizer own the second at explicit boundaries; the scheduler and host admission own the third.

The current planner's per-operation choices remain useful for native operations and known alternatives. They are not equivalent to Abacus's measured search over a semantic pipeline. The standalone baseline does not establish a general e-graph planner through its public operation interface. Rusty Red already supplies pure equality and query-saturation engines; Section 13 defines their supported integration. That outer rewrite stage respects the boundaries owned by LOTUS and Abacus. [S22, S30, S31]

Task acceptance and required assurance constrain eligible routes before cost/latency optimization. A more expensive check or search is appropriate when it enables a task to meet its declared acceptance conditions. Quality is multidimensional. Candidate recall, extraction accuracy, citation support, solver feasibility and source reliability answer different questions. A single scalar may be useful within a specified optimizer objective, but the result envelope must retain the underlying measures and their scope. Confidence estimates, oracle agreement and human-labeled correctness must not be collapsed into one unqualified probability.

**CO-PLAN-01 Explicit quality policy.** Every quality-sensitive request MUST select require, permit-degraded or exploratory behavior. Acceptance: when no eligible route meets the declared evidence-backed threshold, the runtime returns blocked or an explicitly authorized degraded outcome; it cannot silently report ordinary success.

**CO-PLAN-02 Full-run budget.** One ledger MUST account for interpretation, optimizer sampling, cascade calibration, judges, embeddings, semantic work, recursive calls, retries, failures and final synthesis. Acceptance: nested events reconcile once, with separate estimated, observed, priced and unobserved fields and versioned pricing inputs.

**CO-PLAN-03 Admission before spending.** Budget and concurrency reservations MUST precede dispatch, including optimizer calls. Acceptance: concurrent workers cannot independently spend the same remaining allowance; cancellation exposes unresolved in-flight exposure. Where providers cannot bound a charge in advance, the deployment profile must state the bound it can actually enforce.

**CO-PLAN-04 Measured plan revision.** Replanning MUST use per-input cardinality, cost, latency and quality observations appropriate to each operator. Acceptance: an unrelated branch cannot supply another operator's row estimate; a new plan revision explains its changed choices and preserves completed work.

**CO-PLAN-05 Physical batching evidence.** Claimed batching or fusion MUST correspond to real combined invocations with output correlation. Acceptance: receipts show which logical operations shared an invocation and how usage was attributed; an estimated discount is labeled as a proposal until executed.

**CO-PLAN-06 Calibration and end-to-end evaluation.** Semantic selection MUST record calibration scope, reference model or labels, target values and failure probability where applicable, sample identity/design, versions and uncertainty. Acceptance: changed prompts, models or domains invalidate or flag calibration; held-out pipeline evaluation detects errors that independent per-operator scores miss.

The economic comparison must include preparation and planning overhead. For a reusable corpus, report both the cost to create an index or calibrated plan and the incremental cost of subsequent queries. A warm cache can be valuable, but its savings cannot be generalized to cold workloads. Pre-call decisions use expected remaining costs; after execution, the report also includes costs already incurred. A skipped injection does not erase the computation that produced the unused result.

No fixed savings percentage is promised by this specification. Small one-off questions may be cheaper as a direct model call. Large repeated or structured workloads may justify more planning and reusable derived views. The routing policy must retain a direct route and compare measured end-to-end outcomes.

## 9 Evidence and context construction

### Evidence contract

The result envelope distinguishes exact computation over supplied inputs, structural validation, formal solver evidence, extracted source assertions, semantic judgments, model-generated hypotheses and unresolved outcomes. These classes can compose without converting one into another. Exact arithmetic over an uncertain extracted amount is exact arithmetic on uncertain input.

**CO-EVID-01 Typed epistemic status.** Results MUST preserve how they were obtained and what was checked. Acceptance: graph membership, a hash, a solver status or a schema-valid JSON object cannot satisfy a source-entailment requirement merely by being structurally valid.

**CO-EVID-02 Claim support and qualifications.** Material claims MUST retain source references and relevant qualifications or contradictions. Acceptance: a recommendation can be traced to specific source revisions; an explanation generated by a model is not treated as independent evidence for itself.

**CO-EVID-03 Coverage and negatives.** Results MUST distinguish full-scope execution, candidate-restricted search, sampled work, inaccessible data and incomplete evaluation. Acceptance: a no-match result from a subset MUST NOT be reported as an exhaustive no-match result for the corpus; failed evaluation is not a negative observation.

**CO-EVID-04 Separate confidence from outcomes.** Raw confidence, calibrated estimates, labels, judge scores and observed task outcomes MUST be separately typed. Acceptance: solver-status constants and model self-confidence cannot become observed semantic success without an explicit external observation.

**CO-EVID-05 Versioned receipts.** Receipts MUST bind operations, inputs, outputs, backend versions, plan revision and relevant source identities. Acceptance: replay can identify the exact recorded computation; integrity validation is not described as factual verification or authorization.

### Context as a computational workload

Context construction is itself a mixed exact and semantic computation. It can retrieve recent state, resolve entities, remove duplicate evidence, identify contradictions, select required material, choose full versus compressed representations and fit bundles within the target context window. A packet carries the selected material plus handles to what was omitted, allowing later investigation to recover detail.

Pumpkin's existing pack operation can initially select composite bundles containing a claim, its evidence and necessary qualifications. Costs represent token usage; values represent estimated usefulness; pins enforce mandatory material; exclusions choose between alternatives. Richer coverage quotas, implication constraints and diversity objectives require explicit extensions rather than claims that the current additive pack already implements them. [S05]

**CO-CTX-01 Resolved context inputs.** Context construction MUST consume the resolved typed envelope, retaining both symbolic and semantic dependencies. Acceptance: the G01 regression with mixed parents passes under forced injection, truncation and restart; the packet does not reconstruct its inputs from unresolved bindings.

**CO-CTX-02 Actual token budgeting.** Packing MUST include instructions, tool/schema overhead, stable prefix and reserved output space. Acceptance: exact target-tokenizer counting or a documented conservative bound verifies the limit before dispatch. If neither is available, fit remains unverified and cannot satisfy a strict limit; mandatory material that cannot fit yields an explicit unmet constraint.

**CO-CTX-03 Evidence bundles.** Selecting a claim MUST preserve required support and qualifications through bundling or tested dependency constraints. Acceptance: budget pressure cannot leave an unsupported selected claim or silently discard its disconfirming evidence.

**CO-CTX-04 Query-aware selection.** Selection SHOULD account for relevance, recency where meaningful, source diversity, coverage and contradiction value. Acceptance: scores and constraints are inspectable, and comparisons against simple retrieval and truncation show where the richer policy helps or hurts.

**CO-CTX-05 Recoverable omissions.** Packets MUST state omitted scope, total available material and retrieval handles. Acceptance: the agent can reopen excluded evidence; a compact summary is never the only durable copy of its supporting sources.

**CO-CTX-06 Prompt and policy compatibility.** Dynamic context MUST be separable from the host's stable prompt prefix and application policy. Acceptance: Theorem can place suggestions and evidence in its existing dynamic turn channel while preserving prefix caching and advisory-policy semantics.

The final instruction must describe the evidence actually supplied. “Reason only over exact facts” is inappropriate when the packet contains uncertain extraction, sampled semantic judgments or incomplete coverage. A suitable residual task identifies what has been computed, what remains uncertain and what further work is permitted.

## 10 Caching and incremental maintenance

Cache design is part of correctness. A reusable result depends on more than its input text: source snapshot, extraction version, operation semantics, prompt/procedure, model and adapter versions, output schema, authorization scope and relevant policy can change its meaning. Different artifact classes may have different dependency sets; the cache must record those sets explicitly.

**CO-CACHE-01 Semantic identity.** Cache keys MUST include all declared dependencies affecting interpretation and authorization. Acceptance: changes to a model, prompt, schema, extraction, source or scope cannot silently reuse an incompatible result; identity is not limited to operation kind and raw input key.

**CO-CACHE-02 Uncertainty preservation.** Cache hits MUST retain original evidence class, calibration and coverage. Acceptance: a cached estimate below a required quality floor remains below that floor; fresh storage does not assign quality 1.0, and cached negatives retain their search scope.

**CO-CACHE-03 Dependency invalidation.** Derived views MUST track source and procedure dependencies and support selective invalidation. Acceptance: an updated document or corrected entity link invalidates affected artifacts while preserving unrelated reusable work and historical run references.

**CO-CACHE-04 Honest replay and maintenance.** Receipt replay, recomputation and incremental update MUST be distinct operations. Acceptance: replay returns recorded outputs; a fresh stochastic inference is recorded as a new execution. An update rule is used only where its semantics are defined and validated.

Rusty Red can hold durable relations, lineage and materialized views through its adapter. Incremental exact operations can avoid repeating unaffected work. Semantic results may require reevaluation when evidence or interpretation changes; a database delta engine does not automatically provide correct incremental LLM reasoning. The W1 cache/evidence improvements are a starting point, not evidence that general dependency maintenance is complete. Section 14 specifies the incremental contract. [S07, S29]

## 11 Learned policy and reusable procedures

Theorem's existing north-star design already places a bounded, model-independent policy outside frontier models. It includes action scoring, deterministic gates, episode capture, stable-prefix preservation and later external training. Compute Offload should supply compatible observations and execution choices without absorbing the full Theorem policy or training stack. The skill-encoder handoff also requires that a public front door invoke real stages and persist/reload canonical objects; the same standard applies to these integrations. [S26, S27]

**CO-LEARN-01 Versioned feedback.** The runtime MUST expose episodes and receipts suitable for cost estimation, calibration, policy evaluation and procedure encoding. Acceptance: training or evaluation data retains model/backend versions, source scope, observed outcomes and whether actions came from a prior or learned policy.

**CO-LEARN-02 Bounded learned choices.** Learned routing or context scoring MUST select within admitted capabilities and remain subordinate to deterministic limits and host policy. Acceptance: a score cannot authorize a new tool, increase a budget, override a required quality gate or promote durable capability by itself.

**CO-LEARN-03 Reusable specialist path.** Repeated procedures SHOULD be eligible for cached plans, encoded skills, compiled exact routines or learned specialists after measured validation. Acceptance: promoted artifacts retain provenance, versioned semantics and grounding tests; external training remains replaceable, and cross-provider policy transfer is evaluated rather than assumed.

The existing learned-executor mechanism is relevant infrastructure, but fixture models do not establish research accuracy. The current in-process learned-executor bound applies to that specific profile; larger models and other runtimes use admitted host/worker interfaces. It is not a general model-size or implementation-language restriction on Compute Offload. [S08]

## 12 General-purpose capabilities and engine profiles

The public capability vocabulary describes tasks, not implementation languages. A user can ask for a comparison, allocation, calculation, explanation, forecast or consistency check without writing Rust, Go, Julia, R, Prolog or Lean. The interpreting model translates the request into an inspectable problem contract; an installed adapter lowers a supported contract into its engine's representation. Backend-specific source code is an implementation artifact, not the common user interface.

An operation family can have several implementations, but they are substitutes only when their declared semantics, coverage and assurance meet the request. A numerical optimizer, a logical solver and a learned judge cannot share a success label merely because each returns a number.

### Capability catalog and delivery disposition

The following catalog is retained architecture scope. **Existing** means inspected source exists, not full deployment qualification. **Committed** preserves a v1 integration obligation. **Selected** names the initial candidate for a new capability; installation remains optional per deployment. **Alternative** records a backend choice requiring a demonstrated advantage. **Specialist** retains a capability for an optional workload profile. This table does not require every process or model to run for every user.

| Capability and user-facing purpose | Initial implementation or reuse | Disposition and boundary |
| --- | --- | --- |
| Semantic corpus operations: extract, compare, join and rank evidence | Actual LOTUS and Palimpzest with Abacus | Committed, separate adapters and locked environments; retain CO-SEM-01–07. |
| Temporal/resource scheduling | Migrate the existing Aries adapter; retain Pumpkin templates | Committed; fixed-task scheduling first, higher-level action planning remains EXT-03. |
| Exact graph, set and rule queries | Existing Rusty Red Datalog, graph and set executors | Existing; reuse witness and closure semantics rather than duplicate them. |
| Equivalent expression and query rewriting | Theorem-embedded egglog integration and external RustyRedDB `rustyred-egraph` / `rustyred-query-saturate` | A [pure expression profile](../spec/decompose-contract.md#equality-rewrite) and an opt-in [guarded query adapter](../src/query_rewrite.rs) are integrated. General rewrites and Theorem adoption remain open. |
| Incremental derived views | Differential Dataflow prototype; DBSP/Feldera alternative | Selected maintenance capability; one initial backend after a recorded selection gate, Section 14. |
| Small function/predicate synthesis | cvc5 SyGuS | Selected; immutable specification, grammar checks and verification, Section 13. |
| Incomplete structured problem validation | CUE worker or adapter | Selected; distinguish incomplete, conflicting and concrete values. |
| Portable predicates and JSON transformation | CEL; JSONata when nested JSON workloads justify it | Alternatives to extending existing typed operations, not mandatory parallel evaluators. |
| Relational queries over corpus tables | DataFusion adapter; DuckDB as an alternative | Selected relational capability; use existing storage and exact input/lineage semantics. |
| Numerical allocation and optimization | HiGHS; JuMP where Julia modeling is useful | Selected LP/MIP/supported convex-QP profile; retain numerical tolerances and solution status. |
| Symbolic formulas and units | SymPy and Numbat or an equivalent typed-unit adapter | Selected mathematical profile; explicit domains, assumptions and unresolved conditions. |
| Validated numerical computation | FLINT/Arb | Specialist; enclosure semantics and containment-preserving serialization. |
| Equation preparation and simulation | Julia Symbolics, ModelingToolkit and appropriate SciML solvers | Specialist; compilation and simulation are measured, assumptions remain explicit. |
| Uncertain logical propositions | ProbLog; Scallop where its provenance semantics fit | Selected uncertainty profile; dependency-aware inputs, not automatic confidence multiplication. |
| Statistical inference and prediction | Stan/CmdStan; R fable or bnlearn for matching workloads | Specialist; reviewed model templates, diagnostic and uncertainty semantics. |
| Formal theorem checking | Lean with a versioned interaction adapter | Specialist general formal capability; no claim that a proof establishes source truth. |
| Textual support and answer repair | MiniCheck plus evidence retrieval and exact claim checks | Selected learned verification profile; unsupported does not imply contradicted. |
| Causal scenarios | DoWhy | Specialist; identifiable queries, declared causal assumptions and model evaluation. |
| Portable bounded computation | Wasmtime/WASI profile; QuickJS or native workers when appropriate | Selected general execution capability; profiles advertise supported languages/imports. |
| Defaults, exceptions and alternative rule-consistent solutions | clingo answer-set programming | Specialist candidate for rule packs requiring these semantics; no silent closed-world assumption. |
| Additional rule/query backends | Soufflé, SWI-Prolog, Apache Calcite | Retained alternatives requiring workload evidence; reuse current Datalog/query machinery first. |
| Language-specific software verification | Kani, Verus and future language-agent tools | Specialist-agent extensions; not dependencies of the shared general-purpose reasoning profile. |

Public source details supporting these choices are in S32–S61. Names in this table are candidates or commitments as marked; they are not claims that adapters already exist.

### Structured problem preparation

CUE combines data and constraints and can evaluate incomplete values. Its useful role is to identify conflicting fields, preserve unresolved fields and combine constraints from several inputs before a solver is called. Validation that permits incomplete values must not be reported as a proof that every unresolved condition has a concrete satisfying completion. Defaults and inferred fields must retain their origin. JSON Schema remains the canonical wire contract; CUE is an optional richer operation behind it. [S36]

CEL provides a declared expression environment with parse, check and evaluate stages. It is appropriate for reusable predicates where the existing operation vocabulary is insufficient. JSONata can express nested JSON transformations, but its empty/singleton sequence semantics require explicit normalization into the output schema. Neither adapter may coerce evaluation failure into false or missing evidence into a fabricated value. [S37, S38]

**CO-CAP-01 Language-independent capabilities.** Public requests MUST express task semantics independently of the engine's implementation language. Acceptance: two hosts can submit the same typed problem without embedding a backend SDK object; library-specific code remains behind the adapter.

**CO-CAP-02 Problem interpretation.** Every formalized problem MUST bind its objective, entities, variables, domains, units, assumptions and acceptance conditions to a versioned interpretation. Acceptance: the model can inspect how a source statement became a constraint; revising that mapping creates a new problem revision rather than silently changing a running solve.

**CO-CAP-03 Partial-input handling.** Problem preparation MUST distinguish missing, uncertain, defaulted, contradictory and source-observed inputs. Acceptance: incomplete CUE data, absent fields and competing entity interpretations remain actionable states; normalization cannot invent a fact to make a problem executable.

**CO-CAP-04 Capability discovery.** A deployment MUST advertise supported operation versions and profile limits. Acceptance: an absent solver or unsupported theory is detected before dispatch; requesting a mathematical capability does not require users to know the adapter language.

### Quantitative computation

HiGHS adds numerical LP, MIP and supported convex-QP solving; JuMP is a modeling/interface layer over solvers. The adapter must report termination separately from available primal solutions, objective bounds and gaps. A time limit can leave a useful feasible incumbent. A backend's numerical optimality report is distinct from an independently checked exact certificate. [S40]

SymPy operations take declared domains and assumptions and preserve conditional or unresolved solutions. Numbat illustrates dimension-aware calculation. A result such as a symbolic identity is valid only under its declared domain; a unit conversion does not establish the accuracy of the original measurement. [S41]

Standalone has a [bounded exact unit calculation profile](plans/w12-numeric/RECORD.md) for four binary operations. It is available to Rust hosts but is not yet routed by the planner or MCP, and it does not implement symbolic formulas.

FLINT/Arb supplies ball arithmetic: a midpoint and radius enclosing the result under supplied inputs and supported operations. The canonical result must preserve that enclosure through transfer and printing. Its radius is a numerical error bound, not a statistical credible interval. [S42]

**CO-NUM-01 Numerical representation.** Mathematical operations MUST declare exact/rational/decimal/floating/interval representation, domains, units, precision, rounding and applicable tolerances. Acceptance: incompatible units and unsupported coercions are rejected; changing representation changes the problem identity.

**CO-NUM-02 Solver-result fidelity.** Optimization results MUST retain termination and solution availability, objective and validation residuals for available candidates, bounds/gap where defined, and explicit unavailable or not-applicable states otherwise. Acceptance: feasible-at-timeout, infeasible, unbounded, invalid and unknown remain distinguishable; a missing certificate is not synthesized from status text.

The bounded [Pumpkin and Aries optimization profiles](plans/w12-numeric/RECORD.md#native-optimization-outcomes) report these axes separately. Neither profile admits unbounded objectives; interruption can retain a validated candidate without a second objective bound. Solver-reported optimality is not a checked certificate.

**CO-NUM-03 Validated enclosures.** An adapter claiming rigorous numerical containment MUST preserve its bounds through canonical serialization and all supported transformations. Acceptance: a round trip contains the original interval; an enclosure crossing zero cannot establish strict positivity.

**CO-NUM-04 Model and approximation limits.** Symbolic and numerical outcomes MUST retain unresolved conditions and error semantics. Acceptance: a partial symbolic solution is not labeled complete, and ordinary numerical tolerances are not promoted to a global mathematical error bound.

### Statistical, probabilistic and scientific profiles

ProbLog and Scallop are candidates for uncertainty attached to logical facts and their dependencies. The chosen inference/provenance semantics must be named: a top-k or min/max score is not automatically a calibrated posterior. Shared-source dependencies must not be counted as independent observations. [S46]

Stan/CmdStan supports statistical modeling through compiled C++ executables. A statistics worker must expose the model, priors, data and query, as well as relevant computation diagnostics. R fable is a forecasting candidate; bnlearn is a Bayesian-network candidate. Selecting these workers does not make R a requirement for the rest of the system. [S44, S45]

Julia's Symbolics/ModelingToolkit/SciML profile supplies equation transformations, model construction and numerical simulation. A generated C or Julia function is a derived artifact requiring compilation and validation. Simulation completion establishes execution of a model, not its physical or causal validity. DoWhy similarly requires explicit causal assumptions and identification; a graph of extracted claims is not automatically an admissible causal graph. [S43, S49]

**CO-STAT-01 Explicit statistical model.** Probabilistic and statistical operations MUST record model/specification, data revision, dependencies, priors or assumptions, inference method and query. Acceptance: repeated claims from one source cannot become independent evidence without an explicit model assumption.

**CO-STAT-02 Distinct uncertainty.** Results MUST distinguish source ambiguity, statistical uncertainty, numerical error and Monte Carlo error. Acceptance: interval type and conditioning assumptions remain visible; an arbitrary confidence score cannot enter a probability model as calibrated evidence.

**CO-STAT-03 Diagnostics and adequacy.** Statistical/simulation profiles MUST return supported convergence, residual, predictive-check or sensitivity diagnostics and flag unavailable diagnostics. Acceptance: process success alone does not satisfy the profile's adequacy gate; unidentified causal queries remain unresolved.

**CO-STAT-04 Profile-scoped deployment.** Specialist models and environments MUST be loaded only for admitted profiles, with explicit startup and memory costs. Acceptance: a general research session does not start Julia, R, Stan and every learned verifier merely because those adapters are installed.

## 13 Equality rewriting and syntax-guided synthesis

### Integrate existing equality engines into the standalone runtime

Theorem embeds `theorem-egraph`/egglog through its local `theorem-datalog` path. Separately, RustyRedDB provides a publicly reusable `rustyred-egraph` pure engine and a distinct `rustyred-query-saturate` query optimizer. Standalone Compute Offload integrates the pure engine directly for the `i64_add_zero_v1` profile. Its Datalog dependency does not provide a general equality API or access to query-plan saturation.

The separate, opt-in [`query-rewrite` profile](plans/w9-equality/query-rewrite/RECORD.md) integrates the pinned query optimizer for Rust hosts that can supply typed Rusty Red query IR, live registries and a graph revision. The adapter checks replay with the same rule library. A standalone query operation, MCP route, and downstream Theorem parity remain open. The standalone operation DAG is not automatically equivalent to either backend IR. [S29–S31, S64]

The general rewrite adapter accepts a typed expression, semantic domain, rule-pack identity, assumptions, cost model and resource limits. The query adapter additionally binds source snapshots and registry identities. Both return a selected representation, stop reason, available explanation and assurance scope. A selected cheaper term is a proposal until actual execution confirms its runtime cost.

Permitted rewrites operate inside regions with known semantics. They must preserve set versus bag behavior, ordering and ties, null/missing values, units and arithmetic domains. Floating-point associativity cannot be borrowed from real arithmetic without a justified relaxation. Model calls, retrieval with changing results, external effects and opaque LOTUS/Palimpzest regions are boundaries unless their transformations have a separately admitted semantics.

The existing query proof replay uses the same admitted rewrite library and associated semantic checks. Label it as checked rewrite replay, not an independent universal proof. Newer upstream egglog proof APIs must not be assumed available in the pinned egglog 2.0.0 dependency. A backend upgrade requires a compatibility and assurance review. [S31, S32]

**CO-EQ-01 Supported pure regions.** Equality rewriting MUST declare its admitted IR, semantic domain and effect boundaries. Acceptance: an unsupported operation or effect is refused; a stochastic semantic call cannot be reordered solely by an arithmetic rewrite.

**CO-EQ-02 Explanation and assurance.** A rewrite result MUST identify rules, assumptions, input/output terms and available replay checks. Acceptance: replay uses the declared version; missing explanation support is explicit; the receipt distinguishes a rule-based check from a separately checked proof certificate.

**CO-EQ-03 Bounded search.** Rewriting MUST enforce node, iteration, time and memory allowances and return the actual stop reason. Acceptance: a bounded best candidate is not reported as a fixed point or globally optimal plan when the search was truncated.

**CO-EQ-04 Upstream integration and identity.** The standalone adapters MUST migrate or integrate existing Theorem/RustyRed equality behavior without an untracked duplicate implementation, preserve applicable semantics and bind rule packs, schema, assumptions, graph/registry revisions and cost model. Acceptance: a standalone public operation invokes an actual engine, Theorem parity fixtures agree where semantics overlap, stale identities are rejected or recomputed, and a general operation graph is never silently interpreted as Rusty Red query IR.

### cvc5 synthesis

The synthesis adapter accepts an immutable formal specification, typed signature, theory, permitted expression grammar, assumptions and separate search/validation allowances. cvc5 searches for a candidate function; the adapter checks both grammar membership and satisfaction of the unchanged specification. The output is a portable expression/program artifact or a scoped no-solution/unknown outcome. [S35]

Initial tasks are small predicates, piecewise arithmetic, bounded normalization and reusable transformations. If the input specification contains only examples, the result remains example-constrained; a passing candidate has not established behavior for unspecified inputs. Source interpretation remains a separate obligation.

cvc5 exposes solution, no-solution and unknown results. Its solution-checking options are useful validation mechanisms, but a check performed by the generating solver is not automatically an independent proof. Some synthesis options can relax grammar reconstruction; the adapter must explicitly validate that the emitted candidate belongs to the admitted grammar. [S35]

Standalone has a host-admitted [unary integer profile](plans/w9-synthesis/RECORD.md) through the common Rust registry and MCP. Rust hosts can revalidate saved typed reports without rerunning search. Automatic cache selection and dependency-driven invalidation remain open.

**CO-SYN-01 Fixed specification.** Search and repair MUST preserve the specification, grammar and assumptions unless a new problem revision is explicitly created. Acceptance: deleting a failing condition cannot turn an unsuccessful candidate into success for the original task.

**CO-SYN-02 Candidate validation.** A candidate MUST pass separate grammar and semantic validation gates before reuse. Acceptance: a function satisfying examples but violating the universal contract is refused; the validator identity and scope are recorded.

**CO-SYN-03 Honest synthesis outcomes.** Solution, demonstrated no-solution under the posed query, unknown, timeout and execution failure MUST remain distinct. Acceptance: a resource limit cannot become a claim that no admissible function exists.

**CO-SYN-04 Bounded artifact admission.** Generated artifacts MUST enter the same registry, resource and effect boundaries as other executors. Acceptance: synthesis cannot grant a function new imports, network access or authority; the saved artifact declares its applicability conditions.

**CO-SYN-05 Revalidation and invalidation.** Source-interpretation, specification, grammar or backend changes MUST invalidate incompatible synthesized artifacts. Acceptance: a later task reuses a function only when its contract matches; changing an entity mapping or unit cannot reuse an old validation result.

## 14 Incremental computation and evidence maintenance

Incremental maintenance is a semantic contract over changing inputs. Equality saturation, Datalog fixed-point evaluation, cached result reuse and incremental source updates are different operations. The existing invocation-oriented Rusty Red relation evaluator supplies valuable witnesses and negation checks, but does not by itself establish a durable live retraction service. [S30]

The initial integration gate compares Differential Dataflow with the narrower possibility of extending existing storage/view maintenance. Differential Dataflow is the selected prototype for collection/iterative updates; DBSP/Feldera is retained when standing SQL views and its service functionality better fit the workload. Only one initial backend is required. The host-selected corpus/source adapter remains authoritative; Rusty Red is the first-class Theorem integration. The incremental engine maintains derived state rather than replacing source authority. [S33, S34]

### Maintenance interface

An incremental view binds a query/rule revision, base snapshot, stable update IDs, insertions/retractions/corrections, completeness policy and the source revision requested by the consumer. It emits output changes, a completed revision/frontier, pending changes and affected result/context handles. A consumer may request a historical snapshot or wait for a named revision; it must not unknowingly receive a partially updated view.

Provenance is a separate retained structure. Removing one premise should retract a conclusion only when no other valid support remains under the declared semantics. Correcting an entity merge can affect many derived identities. Shared copies of one source retain their dependency relationship. Negative conclusions require the relevant closed scope and completed lower strata; unknown observations are not negative facts.

Live incremental state may be compacted. Historical receipts, sources and decisive witnesses therefore live in immutable storage or a replayable history independent of compaction. A learned semantic result is recomputed when its interpretation/evidence changes unless a validated incremental rule exists. The delta engine does not automatically know how to update a natural-language judgment.

**CO-INC-01 Fresh-evaluation equivalence.** At a completed revision, an incremental view MUST agree with fresh evaluation for its advertised semantics. Acceptance: insert/delete/correction fixtures compare the full output and relevant assurance, not just counts.

**CO-INC-02 Alternative-support retention.** Maintenance MUST preserve valid alternative derivations and invalidate affected artifacts. Acceptance: deleting one of two independent supporting paths retains the conclusion; deleting the final path retracts it and invalidates dependent context.

**CO-INC-03 Stable updates and recovery.** Update IDs, revision order and checkpoints MUST prevent duplicate application after delivery retries or restart. Acceptance: duplicate and out-of-order changes follow a documented policy and converge to the same supported snapshot.

**CO-INC-04 Explicit completeness.** Results MUST identify the source revision through which processing is complete. Acceptance: a pending frontier cannot be reported as current; a consumer requiring a later revision waits or receives an explicit incomplete outcome.

**CO-INC-05 Durable historical evidence.** Compaction and cache eviction MUST preserve historical receipts and their resolvable evidence obligations. Acceptance: an old answer remains inspectable after live state is compacted, without pretending the current view is the historical one.

**CO-INC-06 Negation and semantic changes.** Negative facts, aggregates and learned judgments MUST retain their scope and update rules. Acceptance: incomplete lower strata cannot support negation; unsupported semantic updates trigger invalidation/recomputation rather than a fabricated incremental answer.

## 15 Verification, explanations and model repair

The capability objective is to give the model useful work products before synthesis and specific feedback afterward. One loop handles known procedures and adaptive inquiry: prepare the problem, admit a computation, inspect a candidate/result, verify applicable obligations, and either accept, revise, retrieve additional evidence or return an unresolved outcome. The loop is bounded by the parent run.

### Verification adapters

| Obligation | Suitable checker | Useful feedback |
| --- | --- | --- |
| Structured input/operation validity | JSON Schema, semantic validator, optional CUE | Field path, conflicting values, missing concrete field, unsupported operator. |
| Claim follows from consistent formal premises | Z3/cvc5 | Counterexample assignment, tracked conflicting constraints, formal obligation or unknown. |
| Proposed allocation/schedule is feasible | Independent constraint validator alongside solver | Violated resource, time, capacity or domain constraint. |
| Mathematical result is applicable | Symbolic checks, numerical residuals or validated enclosure | Required domain/assumption, residual, enclosure or unresolved condition. |
| Document supports an assertion | MiniCheck plus retrieved spans and exact checks | Claim, supplied evidence, support outcome and retrieval/coverage limitations. |
| A fixed theorem has a proof | Lean and a versioned proof interface | Remaining goals, tactic error, checked statement and permitted axioms. |
| A generated transformation meets properties | Execution plus independently defined tests/checks | Concrete failing input, violated invariant and observed output. |
| A causal/statistical answer is usable | Profile-specific identification and diagnostic checks | Assumptions, unidentified effect, convergence issue or sensitivity result. |

MiniCheck's supported/unsupported prediction is a learned evidence judgment; unsupported may reflect insufficient retrieval and is not inherently contradiction. Lean checks the formal statement supplied to it; its validation tools do not establish that natural-language interpretation or external premises were correct. Kani and Verus remain language-agent plugins rather than shared prerequisites. [S47, S48, S61]

For SMT entailment, check premise consistency before interpreting an unsatisfiable negated claim as useful support. Preserve models, named constraints and unknown outcomes. Unsatisfiable cores need not be minimum explanations. A learned paraphrase of a core is presentation; the machine-grounded constraints remain the evidence. [S63]

### Model-facing result

The default observation contains the result, intended question, relevant assumptions, scope/status, decisive witness or error, and handles for deeper inspection. Full derivations and proof artifacts remain available without flooding context. The model can challenge an interpretation by creating a new problem revision; it cannot overwrite a failed check with a confident narrative.

The following is an illustrative interaction, not a measured result. A user asks which project can finish by Friday. The harness normalizes task records and retains missing availability. An exact query finds relevant dependencies. Aries schedules the admitted task graph. A checker identifies that a proposed alternative violates a dependency. The model receives the violated constraint and can explain why that candidate fails or request another schedule. If the solver establishes that the complete admitted problem is infeasible, the model can explain the conflicting requirements or propose a changed assumption. The final answer preserves the current snapshot and unresolved availability; no user-written programming language is required.

**CO-VER-01 Separate status axes.** Results MUST distinguish invocation lifecycle, domain outcome, assurance and coverage. Acceptance: a completed solve returning UNSAT is not a transport failure; a timeout, unsupported claim and false predicate cannot collapse into one Boolean.

**CO-VER-02 Actionable feedback.** A checker MUST return supported machine-grounded diagnostics and their scope, or explicitly state that only a coarse outcome is available. Acceptance: a repair loop can locate a violated obligation without relying on the model to invent why the checker failed.

**CO-VER-03 Fixed acceptance conditions.** Candidate repair MUST preserve the task's acceptance conditions and checker inputs unless a new interpretation is recorded. Acceptance: weakening an assertion, changing a theorem or dropping evidence cannot silently satisfy the previous task.

**CO-VER-04 Bounded search and repair.** The controller MUST budget candidate generation, checking and retries together, retain attempt identity and detect repeated equivalent failures. Acceptance: child calls cannot reset limits; exhausted search returns the best admissible result or a scoped unresolved outcome.

**CO-VER-05 Evidence-preserving explanations.** Explanations MUST reference actual checked artifacts, sources and assumptions. Acceptance: a generated explanation cannot create a certificate, erase uncertainty or stand in for missing evidence; compact packets retain recovery handles.

**CO-VER-06 Grounded claim repair.** Answer checking MUST distinguish exact checks, textual support, contradiction assessment and retrieval insufficiency. Acceptance: an unsupported claim triggers revision or evidence gathering, and a failed verifier cannot be interpreted as a valid negative observation.

Constrained decoding such as XGrammar can assist operation generation where the serving engine supports it. It does not replace semantic validation. Hosted models without that integration use supported structured-output mechanisms and ordinary validation/repair. The grammar and operation catalog should expose only installed, task-relevant capabilities. [S55]

## 16 Polyglot execution and deployment

### One contract, several execution forms

The current reference coordinator is Rust. Its implementation language does not constrain workers, hosts or task domains. The supported forms are in-process library, local supervised process, remote worker and supported WebAssembly component. Every form implements the same logical admission/result/accounting obligations; no language is assumed to satisfy them by default.

Small control messages use versioned JSON and registered schemas. Large results use scoped handles; Arrow IPC is a negotiated relation format when its transfer and copy costs justify it. Arrow Flight is an optional remote streaming service. Substrait can carry a supported relational fragment with negotiated function/type extensions; it does not replace the enclosing operation graph, evidence, model calls, effects or budget contract. [S52, S53]

### Engine manifest and lifecycle

Each adapter advertises engine/adapter/runtime/protocol versions; supported operation versions and theories; input/output/numeric semantics; determinism and approximation; effects and required capabilities; sizes; model/helper requirements; checkpoint granularity; cancellation behavior; available evidence; and measurable resources. Implementation language is descriptive metadata.

The coordinator assigns logical operation, plan revision and attempt identities. A worker reports admission, progress and nested calls, then returns an outcome and artifact references. Result validation precedes commitment. A durable checkpoint contains canonical specifications and handles; backend binaries, compiled models and caches are derived, versioned artifacts.

The coordinator owns the enclosing budget, scope and result commitment. Worker-local optimization is confined to its delegated fragment. All model activity, including sampling, judges, embeddings and reranking, passes through admitted inference capabilities. Native solvers, Python/R/Julia workers and Erlang services do not receive separate authority to enlarge the run.

### Execution profiles

Wasmtime/WASI is the initial portable-code candidate for modules compatible with the selected guest environment. Fuel or epoch interruption bounds supported guest execution, but does not automatically terminate work performed by host functions or remote services. A trap and an asynchronous yield have different resumption semantics. Fuel is not measured CPU time. [S50]

QuickJS is a candidate for short JavaScript transformations; TypeScript requires a declared compile/check step. Its memory/stack/interrupt mechanisms do not replace the process isolation and capability boundary for untrusted computation. Native solver and Python/R/Julia workers remain valid when Wasm compilation is unsuitable. [S51]

Erlang/Elixir OTP can implement supervised worker services. Supervision concerns lifecycle and restart behavior; durable operation state, uncertain outcomes and idempotent result commitment remain protocol responsibilities. Adding a BEAM runtime solely to obtain supervision is not required. [S54]

**CO-POLY-01 Manifest negotiation.** Every executor form MUST negotiate supported contracts and limits before work is admitted. Acceptance: incompatible schema, runtime or theory requirements produce typed unavailable/unsupported results before expenditure.

**CO-POLY-02 Cross-language semantics.** Adapters MUST preserve declared numeric, temporal, collection and missing-value semantics. Acceptance: conformance covers integers beyond JavaScript's exact-number range, decimal scale, non-finite values, null/missing/false/zero, empty sequences, Unicode, time zones, ordering and ties.

**CO-POLY-03 Portable persistence.** Cross-process durable state MUST use canonical specifications and scoped artifacts, with backend-specific acceleration artifacts treated as replaceable. Acceptance: a restart never depends on an unversioned live object or arbitrary object deserialization.

**CO-POLY-04 Attempt reconciliation.** Logical operations, attempts and nested provider calls MUST have distinct identities. Active-plan result commitment MUST reject stale revisions and duplicate results, while attempt artifacts, provider outcomes and incurred or uncertain costs remain durably reconciled. Acceptance: late paid work remains accounted for, duplicate cost events are not charged twice, and a crash after dispatch retains uncertain outcome/charge exposure; deduplicated commitment is not advertised as exactly-once external execution.

**CO-POLY-05 Resource and cancellation boundaries.** Each profile MUST separately bound guest/kernel work, host callbacks, external calls and whole-operation time/memory. Acceptance: interrupting a guest does not erase an in-flight host call; cancellation reports what actually stopped.

**CO-POLY-06 Enclosing authority.** Delegated workers MUST use the admitted corpus, inference, effect and budget interfaces. Acceptance: helper models and optimizer sampling are accounted to the parent; a worker policy or generated expression cannot grant itself capabilities.

Hosts may use OPA/Rego or another policy engine to compute an admission decision, but enforcement remains in the host/runtime boundary. Task constraints and authorization policies are distinct inputs. A user-level allocation predicate cannot become a worker's authorization rule. [S62]

## 17 Performance policy and capability acceptance

### Measure the kernel and the whole operation

The implementation choice is made from measured behavior, maintainability and supported semantics. Python or R at the API boundary does not identify the language of the expensive kernel: SciPy's mixed-integer optimizer wraps native HiGHS; CmdStan compiles models to C++. Replacing a thin frontend is different from rewriting a numerical algorithm. [S40, S44, S59]

Profile parsing/model construction, interpreter/JIT/compiler startup, serialization, transfer, kernel execution, verification, model calls, memory and repeated invocation separately. Reuse persistent workers where measured benefit and isolation permit it. Port a measured hot path to Rust or another language when it provides a justified improvement and passes semantic parity. Preserve a reference implementation for differential checks. Direct LOTUS/Palimpzest integration commitments cannot be satisfied by a partial rewrite of selected ideas.

A deployment can share bounded worker pools and compiled artifacts across admitted runs while maintaining scope and identity isolation. It must not create a persistent instance of every runtime and learned model for each user. Cold-start, resident and incremental memory costs belong in profile metadata; no universal RAM saving is promised.

**CO-PERF-01 Full-path observations.** Capability evaluation MUST include preparation, transfers, compilation/startup, computation, checking and final synthesis. Acceptance: a faster kernel cannot conceal higher end-to-end latency, unobserved CPU use or duplicated inference.

**CO-PERF-02 Evidence-based replacement.** A port or backend replacement MUST preserve declared results, failures, assumptions and assurance, with performance measured on relevant workloads. Acceptance: replacing Python syntax with Rust is not treated as evidence of a speedup; direct integration requirements remain independently satisfied.

**CO-PERF-03 Bounded deployment cost.** Profiles MUST declare startup, memory, concurrency and retained-state behavior and support on-demand activation or a documented shared pool. Acceptance: inactive specialist profiles consume no per-user worker allocation unless explicitly provisioned.

**CO-PERF-04 Capability acceptance.** A capability claim MUST be supported by completed tasks with correct interpretation, results and evidence under a declared budget. Acceptance: schema validity, receipt hashes, lower token counts or oracle-supplied operation labels alone cannot establish autonomous capability improvement.

### Relationship to evaluation

The separate experiment-design document remains the detailed experimental protocol. This architecture adds operational gates: successful problem formulation, appropriate engine choice, usable feedback, correction without weakening the task, and accurate final interpretation. Compare complete supported answers and unresolved outcomes alongside cost and latency. Keep fixed-task ceiling effects and model-interface failures visible; do not claim that every smaller model benefits more or that a component improves all domains. PAL, Logic-LM and execution/verifier-guided research motivate the loop, not a universal numerical guarantee. [S60]

Architecture acceptance includes ordinary user tasks with no language-specific development requirement: reconciling conflicting records, finding an allocation under constraints, comparing a changing corpus, calculating with units, and explaining why a proposed result fails. Language-agent validation remains an additional profile.



## 18 Theorem migration and downstream demonstrations

### Bidirectional parity inventory

Migration must compare both repositories. Standalone has its own dependency and contract evolution; Theorem has Aries and host integration. Copying one tree over the other risks losing functionality or reintroducing internal path dependencies. The inventory should map every real entry point, operation variant, public type, wire schema, receipt shape, cache behavior, solver feature and recovery path.

The [initial cutover inventory](plans/w6-theorem-cutover/INVENTORY.md) maps the scheduling, context packing and receiver recovery entry points at pinned revisions and records the host decisions before adoption.

| Migration area | Preserve upstream | Preserve in Theorem host |
| --- | --- | --- |
| Operations and schemas | One versioned canonical contract and compatibility fixtures. | Application request translation and task lifecycle. |
| Aries | Temporal types, solver dispatch, constraints, statuses and evidence. | Promoted-plan scheduling, pinned work, real leases and independent acceptance. |
| Semantic adapters | LOTUS and Palimpzest workers, protocol and conformance. | Provider configuration and permitted model/tool catalog. |
| Corpus access | Portable handle and lineage contracts plus adapters. | Theorem authorization, storage connection and application entities. |
| Context packing | Evidence packets, token budgets and packing interfaces. | Stable prefix, dynamic turn placement and user-facing source inspection. |
| Recovery and feedback | Checkpoints, receipts, reservations and outcome events. | Application persistence policy, learned policy and promotion gates. |

**CO-MIG-01 Parity inventory.** Before cutover, a checked inventory MUST map embedded and standalone capabilities in both directions. Acceptance: every difference is ported, intentionally versioned or retained as an explicit compatibility obligation; Aries is not lost and standalone does not import Theorem-only dependencies.

**CO-MIG-02 Upstream consumption.** Theorem MUST depend on a released or pinned standalone version through its public API. Acceptance: real context and scheduling entry points execute that dependency, including a restart; replacing an import while retaining a duplicate hidden implementation is insufficient.

**CO-MIG-03 Staged rollout and retirement.** Migration MUST support comparison, rollback and eventual removal of redundant execution paths. Acceptance: shadow runs compare pure/read-only work or replay recorded effects, without duplicating external actions; rollout identifies the active implementation, rollback uses compatible state, and compatibility shims have a defined retirement condition.

**CO-MIG-04 Portable domain packs.** Research-specific schemas, labels, prompts and scoring rules MUST live outside the core. Acceptance: a Mott-oriented workload and a second non-funding context or research workload run through the same unmodified core and public protocol.

**CO-MIG-05 Host independence.** The module MUST be usable by an independent host and SHOULD support more than one model/provider route. Acceptance: contract conformance and accounting hold outside Theorem; measured quality claims remain scoped to the evaluated providers and workloads.

### Mott research demonstration

A representative Mott proposal demonstration preserves two research scenarios: discovering additional funders and identifying complementary partnerships. It can compare organizations, initiatives or possible partners using an authorized corpus. A domain pack supplies the actual research question and criteria. Exact filters narrow explicit dates, locations and known constraints. Candidate generation finds plausible relationships. Semantic extraction and joins evaluate evidence. Exact checks compare the extracted fields, while the investigator requests additional sources where support is missing or contradictory. Context packing assembles a cited comparison for final synthesis.

Acceptance data should include similarly named organizations, outdated criteria, relevant raw text absent from the graph, a useful candidate missed by retrieval, conflicting sources and insufficient evidence. A reviewer must be able to trace recommendations to source revisions and see where corpus coverage is incomplete. Public or synthetic fixtures demonstrate mechanics; they do not establish access to Mott's internal data or production suitability. The existing “grant export” authorization fixture is not evidence of philanthropic grant matching.

The demonstration should compare LOTUS and Abacus on the same normalized task where both support its semantics. A direct model route, retrieval-only route and deterministic preprocessing route provide useful baselines. Actual eligibility, interest and willingness to partner remain evidence questions; exact set intersection or graph similarity cannot establish them.

### Theorem context demonstration

A separate workload prepares context for an ongoing engineering or research session. It retrieves source-backed state, finds conflicting decisions, preserves unresolved requirements, selects mandatory evidence and packs a bounded packet while retaining handles to the rest. A follow-up question must recover an omitted detail from the original corpus rather than rely on a lossy summary chain.

This demonstration also validates the user's continuity concern: a long-term requirement can remain absent from the immediate prompt while still being durable, linked to implementation status and recoverable when relevant. The architecture document itself follows that pattern through stable IDs and an explicit scope ledger.

## 19 Delivery ledger and release gates

The [requirements ledger](requirements.json) maps each requirement and acceptance case to its delivery status and evidence. The complete specification is the scope baseline. Work may proceed in parallel where dependencies allow. A narrow early slice does not constitute completion of the architecture.

**CO-VAL-01 Requirement traceability.** The implementation repository MUST maintain a machine-readable ledger keyed by the IDs in this document. Each entry records requirement text/version, component owner, dependencies, work package, implementation location, status, acceptance tests and evidence links. Acceptance: no requirement lacks a delivery or retained-scope disposition; scope changes include a reason and replacement mapping where applicable.

**CO-VAL-02 Evidence classes.** Completion evidence MUST distinguish static inspection, stub/fixture, filesystem/restart integration, real backend integration and evaluated workload behavior. Acceptance: a mock cannot satisfy a real LOTUS, Abacus or Aries integration gate, and a successful build cannot by itself satisfy Theorem migration.

**CO-VAL-03 Semantic evaluation.** Workload owners MUST define metrics, denominators, thresholds and validation splits before acceptance comparisons. Acceptance: held-out results report sample size, uncertainty, model/corpus versions and failures; candidate recall is measured separately from final supported-answer quality.

**CO-VAL-04 Operational conformance.** Release qualification MUST cover the supported feature combinations and target platforms, worker protocol versions, dependency locks and resource limits. Acceptance: absent backends, worker crashes, cancellation and malformed results produce declared outcomes through the public entry point.

**CO-VAL-05 No silent scope loss.** Deferred requirements MUST remain in the ledger with dependencies, rationale, next decision gate and owner role. Acceptance: each release reports fulfilled, remaining and intentionally changed requirements; tests and documentation cannot imply broader capability than the evidence supports.

### Work packages

| Package | Scope and primary owner | Dependencies and exit gate |
| --- | --- | --- |
| W1 Contracts and correctness | Core maintainer. OWN-01–04, IR-01–05, EVID-01–05, CTX-01, CACHE-02 with W2, PLAN-01–03, VAL-01–02. | Establish canonical schemas; close mixed binding, quality, cache-inflation and evidence-label blockers. Start the bidirectional inventory. |
| W2 Corpus and durable runtime | Core and corpus adapter maintainers. DATA-01–05, RUN-01–07, CACHE-01–04. | W1 contracts. Prove bounded source access, persistence/restart, scoped handles and effect-safe recovery. |
| W3 Native Aries parity | Native backend and Theorem host maintainers. ARI-01–06 and relevant MIG-01 work. | W1 contracts; coordinated with W2 recovery. Port and validate the existing scheduler before retiring the embedded path. |
| W4 Direct semantic workers | Semantic adapter maintainers. SEM-01–07 and PLAN-06. | W1 budget/evidence; W2 handles and services. Both real upstream libraries execute through the public interface. |
| W5 Planning and context | Planner and context maintainers. PLAN-04–05, CTX-02–06; integrate W3 and W4. | W2 observations and worker capabilities. Demonstrate actual replan/fusion where advertised and source-preserving context construction. |
| W6 Downstream cutover | Theorem host and domain-pack maintainers. MIG-01–05, VAL-03–05. | Relevant W2–W5 gates. Run both demonstrations, independent-host conformance, rollout/rollback and duplicate retirement. |
| W7 Learning and refinement | Policy/encoder owner with core maintainer. LEARN-01–03. | Versioned receipts from W1 onward; promotion depends on W6 evaluation. Retain reusable procedures and bounded learned selection in the full delivery scope. |
| W8 Polyglot and problem contracts | Runtime/adapter maintainers. CAP-01–04, POLY-01–06, PERF-01–03. | W1/W2 services and schemas; manifest negotiation, cross-language value fidelity, attempt reconciliation and on-demand profiles. |
| W9 Equality and synthesis | Rewrite/solver maintainers. EQ-01–04, SYN-01–05. | W8 contracts; **port/connect Theorem/RustyRed equality engines to standalone** with public-API parity and explicit dependency boundaries; validate lowering/explanations and cvc5 candidate grammar/specification. |
| W10 Incremental evidence | Corpus/maintenance maintainers. INC-01–06 with CACHE-03/04. | W2 durable snapshots and W8 identities; backend selection gate, retractions, alternative supports, completeness and historical evidence. |
| W11 Verification and repair | Verification/controller owners. VER-01–06, PERF-04. | W8 contracts plus installed engines; fixed acceptance conditions, useful counterexamples, bounded repair and claim support. |
| W12 General mathematical and specialist profiles | Adapter/domain maintainers. NUM-01–04, STAT-01–04; catalog dispositions in Section 12. | W8/W11 boundaries. Qualify selected initial adapters; retain optional scientific/statistical/formal profiles with explicit activation and evaluation gates. |


Every short ID in this table has the `CO-` prefix. Cross-cutting requirements remain owned even when they apply to several work packages. The 68 v1 identifiers remain unchanged. Source-backed W1 slices are recorded in Section 2; new v2 identifiers are specified obligations. Existing APIs and repository test reports supply evidence, not automatic completion credit for an integrated profile. W8–W12 add scope without renumbering W1–W7. Optional specialist profiles must retain an owner, applicability gate and acceptance evidence; alternatives may be declined with a recorded reason.

### Acceptance suite

| Test | Required evidence | Principal requirements |
| --- | --- | --- |
| T01 Contract parity | Equivalent public library and MCP requests; version rejection; typed error and result parity. | OWN-01–03, IR-01, EVID-05, MIG-05 |
| T02 Mixed bindings | Exact and neural parents, nested/array values, false/zero/null, forced injection/truncation and persisted resume. | IR-02, RUN-02, CTX-01 |
| T03 Quality enforcement | No qualifying candidate; explicit degraded policy; raw confidence kept separate from observed outcome. | PLAN-01, EVID-01/04 |
| T04 Cache correctness | Changed source/prompt/model/schema/scope, uncertain hit, partial negative and corrected entity merge. | DATA-02/05, CACHE-01–04 |
| T05 Runtime restart | Real registered native, corpus and semantic services after persist/process restart; pending result validation. | RUN-01/02/06, SEM-06, EVID-05 |
| T06 Corpus scale and coverage | Corpus beyond prompt capacity; bounded reads; stable citations; raw evidence absent from graph; denied/stale handles. | DATA-01–05, EVID-02/03 |
| T07 LOTUS front door | Real pinned library, supported lazy fragment, lineage, scoped settings and paid calibration accounting. | SEM-01/03/04/07, PLAN-02/06 |
| T08 Abacus front door | Real competing implementations, honored configuration, sampling expense, selected plan and held-out measurements. | SEM-02/03/04, PLAN-02/06 |
| T09 Worker failure semantics | Provider outage, invalid JSON/schema, partial extraction and thread/config isolation; failure never becomes false relevance. | SEM-04/05/07, EVID-03 |
| T10 Budget and cancellation | Concurrent reservations, helper/judge/embedding calls, paid endpoint pricing, cancellation and unresolved in-flight cost. | PLAN-02/03, RUN-04/06 |
| T11 Aries parity | Existing constraints, disabled feature, exhaustive small oracle, independent schedule validation and all solver statuses. | ARI-01–04/06 |
| T12 Live resources and replan | Actual leases, varied durations, pinned accepted work, unit checks, stale plan rejection and no repeated effects. | ARI-05, PLAN-04, RUN-03, IR-05 |
| T13 Actual batch and fusion | Invocation-level correlation, correct result routing and no double billing; unimplemented fusion labeled estimated. | PLAN-05, OWN-04 |
| T14 Context integrity | Actual tokenizer limit, mandatory bundles, contradictions, support dependencies, omitted handles and stable prefix. | CTX-02–06, EVID-02/03 |
| T15 Recursive inquiry | New fragment from intermediate evidence; narrowed child scope; shared limits; bounded tool/code execution. | RUN-03–07, IR-04/05 |
| T16 Global semantic operations | Join/candidate scope, partitioned top-k/aggregate, duplicate IDs, one-to-many lineage and unsupported semantics. | IR-03, SEM-07 |
| T17 End-to-end research | Common task across direct, retrieval, exact preparation, LOTUS and Abacus routes where supported; full cost and latency. | PLAN-06, MIG-04, VAL-03 |
| T18 Theorem cutover | Real scheduling and context paths use standalone; shadow comparison, restart, rollback and legacy retirement. | MIG-01–03, OWN-01 |
| T19 Learning compatibility | Versioned episodes, bounded policy actions, external trainer interface and grounding gate for promotion. | LEARN-01–03, CTX-06 |
| T20 Scope and release audit | Every canonical ID maps to code/evidence or an explicit remaining obligation; locks and feature profiles verified. | VAL-01–05 |
| T21 Polyglot conformance | Equivalent supported operations through two implementation languages; large integers, units, decimals, missing/null and collection semantics. | CAP-01/04, POLY-01/02 |
| T22 Problem interpretation | Source-to-field/constraint mapping, conflicting records, incomplete CUE values, explicit defaults and revised problem identity. | CAP-02/03, NUM-01, VER-03 |
| T23 Equality integration | Existing engine through public entry point, supported query/expression lowering, replay, stale snapshots, effect refusal and bounded stop reasons. | EQ-01–04 |
| T24 Synthesis and reuse | Fixed grammar/specification; wrong-grammar candidate; universal counterexample; unknown vs no-solution; dependency invalidation. | SYN-01–05 |
| T25 Incremental maintenance | Insertions, deletions, corrections, cycles, alternative supports, duplicate/out-of-order updates and restart compared with fresh evaluation. | INC-01–04/06 |
| T26 Historical evidence | Inspect an old answer after compaction, changed extraction and corrected entity identity. | INC-05, DATA-02/05, CACHE-03/04, EVID-05 |
| T27 Check-and-repair | Actual failed obligation and counterexample drive revision without changing acceptance; repeated attempts stop under one budget. | VER-01–05 |
| T28 Grounded answer checking | Exact claim mismatch, unsupported textual claim, missing retrieval, contradictory source and verifier outage remain distinct. | VER-06, EVID-01–04 |
| T29 Numerical fidelity | Feasible-at-timeout vs optimal, domain conditions, residuals, unit mismatch and containment-preserving interval serialization. | NUM-01–04 |
| T30 Statistical/scientific profiles | Conditional probabilities, correlated sources, diagnostic failure, numerical vs statistical uncertainty and unresolved causal queries. | STAT-01–04 |
| T31 Execution/recovery | Worker crash after paid call, late superseded result, trap vs yield, host-call cancellation and preserved uncertain exposure. | POLY-03–06, RUN-01/02/06/07 |
| T32 Transfer and relational lowering | Arrow types/lineage/scope; unsupported Substrait extension; no implicit conversion of an overall operation graph into relational IR. | POLY-01/02/06, IR-03/04 |
| T33 Performance and deployment | Cold/warm startup, compilation, transfer, kernel, checking and final response; optional runtime activation and measured port parity. | PERF-01–03, STAT-04 |
| T34 General-purpose capability | Non-programming task completed through interpretation, engine selection, checking and final answer; cost includes failed attempts. | CAP-01–04, VER-01–06, PERF-04 |
| T35 Specialist boundaries | Lean statement/axiom identity; a language-agent verifier is optional; a rule profile preserves its declared closed/open-scope and alternative-solution semantics. | CAP-02/04, VER-01/03/05, STAT-01/02 |

For semantic workloads, report candidate recall, entity-linking and extraction error, supported-claim precision, citation correctness, contradiction retention, coverage and complete/partial/unknown rates. Also report total priced model usage, unpriced/unobserved work, p50/p95 latency, planning overhead and cold/warm behavior. Numeric quality targets are workload decisions to record before measurement, not universal guarantees invented for this architecture.

### Gap closure map

| Baseline gap | Required closure |
| --- | --- |
| G01 Mixed dependency loss | CO-IR-02, CO-CTX-01; T02. |
| G02 Quality fail-open | CO-PLAN-01, CO-EVID-04; T03. |
| G03 Cache quality inflation | CO-CACHE-01/02; T04. |
| G04 Default registry on resume | CO-RUN-01/02; T05. |
| G05 Replan and fusion overstatement | CO-PLAN-04/05, CO-RUN-03; T12/T13. |
| G06 String-based context packing | CO-CTX-02–05; T14. |
| G07 Structural evidence overstatement | CO-EVID-01–05, CO-SEM-05; T09/T16/T17. |
| G08 Preprocessing and economics | CO-RUN-05, CO-PLAN-02/03; T10/T17. |

### Implementation ordering for the expanded architecture

Preserve W2 corpus/durable-runtime and W3 Aries parity as the next baseline workstreams, and deliver the real W4 semantic workers against their shared contracts. W8 is the common boundary for additional engines and can develop alongside that work. **W9 must explicitly integrate and qualify the Theorem/RustyRed equality APIs in standalone Compute Offload** rather than assuming a transitive Datalog dependency exposes them. W10 needs durable source/version semantics; W11 can begin with current exact engines and add learned/formal checks as their profiles qualify. W12 is delivered by use-case profiles, not by starting every runtime at once.

The first general-purpose addition set is: CUE-backed structured preparation, a qualified relational adapter, unit/symbolic calculation, a real generic execution profile, and useful feedback from existing solvers. HiGHS, cvc5 synthesis and incremental maintenance follow the same protocol rather than each introducing another run coordinator. Specialist statistics, simulation and Lean profiles remain explicit scope, with workload and deployment gates.

## 20 Open decisions and retained extensions

The following decisions need implementation evidence. They do not block preserving the architecture or completing work whose boundary is already defined.

| Decision | Required resolution and owner |
| --- | --- |
| Worker transport and data exchange | Adapter maintainer selects local IPC/control protocol and relation transfer format after measuring copy/serialization cost and deployment needs. Preserve canonical schemas regardless of transport. |
| Physical-plan review granularity | Palimpzest adapter maintainer documents what the public workflow exposes. Add a pinned internal adapter or upstream extension only if separate review/execution is needed; keep opaque regions explicit meanwhile. |
| Provider coverage | Host and adapter maintainers publish a tested matrix for completion, helpers, judges, embeddings, rerankers, modalities and required features. Unsupported routes remain unavailable. |
| Checkpoint granularity | Runtime and worker maintainers declare whether a backend resumes per operation, batch or whole fragment. Recovery and duplicate-cost exposure must match that declaration. |
| Domain quality targets | Mott/domain and context owners define datasets, labels, acceptance thresholds and calibration budgets before comparisons. |
| Release feature defaults | Core maintainer chooses default Aries and semantic profiles after platform/size tests; optional installation cannot remove the required integration deliverable. |
| License and distribution metadata | Release owner records exact upstream licenses and required notices. LOTUS source LICENSE and package classifier disagree at the inspected pin, so distribution metadata needs reconciliation. [S24, S25] |
| Incremental backend | Corpus/runtime owner compares existing maintenance extension, Differential Dataflow and DBSP/Feldera on deletion, progress, memory and restart workloads; one initial backend, common INC contract. |
| Relational engine | Adapter owner qualifies DataFusion first against actual corpus interfaces; DuckDB/Calcite remain alternatives if they provide measured coverage or deployment benefit. |
| Problem-preparation languages | Adapter owner qualifies CUE; adopts CEL/JSONata only where they reduce interpretation/interface errors beyond current typed operations. |
| Numerical/statistical profiles | Domain/adapter owner chooses reviewed templates and supported problem classes; HiGHS/FLINT/Julia/Stan/R availability is explicit, with no universal guarantee or forced per-user process. |
| Generic execution profile | Runtime owner selects Wasmtime/WASI, QuickJS or a native worker for the actual workload; the interface records language/toolchain and cancellation/resource semantics. |
| Rewrite assurance | Rewrite owner qualifies the pinned Rusty Red APIs and rule libraries; newer egglog proof APIs require a separately tested upgrade. |

Retained extension **EXT-01** is Abacus selection across LOTUS physical implementations. It requires explicit adapters, shared metrics and evidence that cross-backend selection pays for its overhead. The W4 adapter owner owns the decision after both independent routes pass T07/T08.

Retained extension **EXT-02** is joint choice of semantic implementations and temporal placement. The present Aries model takes fixed tasks and a makespan objective. Optional alternatives, placement-dependent costs/durations and combined objectives require a new model, validation and comparative workloads. The W3/W5 owners evaluate this after scheduling and plan-selection measurements exist.

Retained extension **EXT-03** is higher-level action or hierarchical planning through Aries-related planning components. It requires action/method/precondition/effect semantics and independent maturity evaluation. It must not be advertised as delivered by migrating the existing solver. The native backend owner retains this decision after a concrete workflow demonstrates need.

Retained extension **EXT-04** is richer context optimization with coverage quotas, support implications, diversity and non-additive utilities. Bundle-based packing is a valid initial implementation. The context owner must keep unsupported constraints visible and evaluate extensions against T14 and the context workload.

Retained extension **EXT-05** is automatic incremental maintenance of learned semantic judgments and automatically learned procedure promotion. Versioned exact-view maintenance is now required capability scope in Section 14, with its own backend gate. Updates to arbitrary semantic judgments still require validated rules or recomputation; automatic promotion requires grounding evidence. W7/W10/W11 retain this extension.

These extensions are deliberately separate from the required direct integrations, Aries migration, corpus access, context construction and downstream cutover. A release can omit an extension while still reporting it accurately. It cannot claim the full architecture complete with a stub semantic worker, an unported Aries path or a Theorem consumer that continues to run its duplicate implementation.



Retained extension **EXT-06** is a specialist rule-language profile using clingo, Soufflé or SWI-Prolog where existing Datalog is insufficient. It requires an explicit semantics for negation/defaults, search/enumeration completeness, admissible predicates and explanations. A clingo profile must distinguish consequences supported by some stable models from those supported by all relevant models; interrupted enumeration cannot establish an exhaustive claim. The W12 owner evaluates a concrete exception/alternative-solution workload. [S56, S57]

Retained extension **EXT-07** is alternative relational compilation or remote data-plane deployment through Calcite, DuckDB, Arrow Flight or Substrait extensions. Each is accepted for a defined fragment or deployment need, with one owner per optimization decision and measured transfer/operational cost. W8/W12 retain the gate. [S39, S52, S53, S58]

Retained extension **EXT-08** is language-agent-specific verification, including Kani and Verus. These adapters consume the same result and evidence contract but are not prerequisites for general user tasks. The language-agent owner defines the language/toolchain-specific proof/test obligations. [S61]

## 21 Source register

Repository observations below are pinned to inspected commits. S01–S28 preserve the original 13 November source register and its historical pins. S29 onward add source inspection and primary documentation consulted on 21 November 2026. Mutable public documentation may describe a newer version than the inspected dependency; no new implementation pin is selected solely by referencing it. Project handoffs are design inputs; their broader market claims and historical implementation statements are not adopted as fresh verification. The source register supports factual baseline statements; normative requirements are the architectural decisions in this document.

**S01 Compute Offload planner and core.** [Core source](https://github.com/Travis-Gilbert/compute-offload/blob/fe791d696af99c33418ca57175ec320d85c71688/src/lib.rs) and [manifest](https://github.com/Travis-Gilbert/compute-offload/blob/fe791d696af99c33418ca57175ec320d85c71688/Cargo.toml). Operation vocabulary, candidate choice, quality floor, FactBlock, injection economics, cache and structural checks.

**S02 Input preparation and bindings.** [Executor orchestration](https://github.com/Travis-Gilbert/compute-offload/blob/fe791d696af99c33418ca57175ec320d85c71688/src/executors/mod.rs) and [binding resolution](https://github.com/Travis-Gilbert/compute-offload/blob/fe791d696af99c33418ca57175ec320d85c71688/src/binding.rs).

**S03 Resumable execution.** [Resume state and execution](https://github.com/Travis-Gilbert/compute-offload/blob/fe791d696af99c33418ca57175ec320d85c71688/src/resumable.rs). Fixed-DAG continuation, pending requests, default registry and confidence handling.

**S04 Observations and replanning.** [Replan helper](https://github.com/Travis-Gilbert/compute-offload/blob/fe791d696af99c33418ca57175ec320d85c71688/src/replan.rs), [cost observations](https://github.com/Travis-Gilbert/compute-offload/blob/fe791d696af99c33418ca57175ec320d85c71688/src/costs.rs) and [feedback](https://github.com/Travis-Gilbert/compute-offload/blob/fe791d696af99c33418ca57175ec320d85c71688/src/feedback.rs).

**S05 Native constraint packing.** [Constraint executor](https://github.com/Travis-Gilbert/compute-offload/blob/fe791d696af99c33418ca57175ec320d85c71688/src/executors/cp.rs). Current pack schema and supported objectives/constraints.

**S06 MCP interface.** [MCP server](https://github.com/Travis-Gilbert/compute-offload/blob/fe791d696af99c33418ca57175ec320d85c71688/bins/offload-mcp.rs). Declared-operation routing, fact output, receipts and residual instructions.

**S07 Graph and exact sets.** [Graph carrier](https://github.com/Travis-Gilbert/compute-offload/blob/fe791d696af99c33418ca57175ec320d85c71688/src/graph.rs) and [set operators](https://github.com/Travis-Gilbert/compute-offload/blob/fe791d696af99c33418ca57175ec320d85c71688/src/executors/sets.rs).

**S08 Learned executors.** [Interface and bounds](https://github.com/Travis-Gilbert/compute-offload/blob/fe791d696af99c33418ca57175ec320d85c71688/src/executors/learned.rs) and [fixture tests](https://github.com/Travis-Gilbert/compute-offload/blob/fe791d696af99c33418ca57175ec320d85c71688/tests/learned_executor.rs).

**S09 Existing public contracts.** [Binding specification](https://github.com/Travis-Gilbert/compute-offload/blob/fe791d696af99c33418ca57175ec320d85c71688/spec/SPEC-OFFLOAD-BINDING-v0.md), [receipt specification](https://github.com/Travis-Gilbert/compute-offload/blob/fe791d696af99c33418ca57175ec320d85c71688/spec/SPEC-OFFLOAD-RECEIPT-v0.md) and [decomposition contract](https://github.com/Travis-Gilbert/compute-offload/blob/fe791d696af99c33418ca57175ec320d85c71688/spec/decompose-contract.md).

**S10 Theorem embedded dependency.** [Manifest](https://github.com/Travis-Gilbert/Theorem/blob/0b6e97d34d8de94f1cff133d61c9c93c8c8b66d2/compute-offload/Cargo.toml). Aries feature and dependency pin.

**S11 Theorem temporal adapter.** [Temporal implementation and tests](https://github.com/Travis-Gilbert/Theorem/blob/0b6e97d34d8de94f1cff133d61c9c93c8c8b66d2/compute-offload/src/executors/temporal.rs).

**S12 Theorem constraint dispatch.** [CP variants and receipt handling](https://github.com/Travis-Gilbert/Theorem/blob/0b6e97d34d8de94f1cff133d61c9c93c8c8b66d2/compute-offload/src/executors/cp.rs).

**S13 Theorem scheduling host.** [Joint scheduling and context packing](https://github.com/Travis-Gilbert/Theorem/blob/0b6e97d34d8de94f1cff133d61c9c93c8c8b66d2/rustyredcore_THG/crates/theorem-harness-runtime/src/plan_schedule.rs).

**S14 Theorem live admission and replan.** [Assignment and resource handling](https://github.com/Travis-Gilbert/Theorem/blob/0b6e97d34d8de94f1cff133d61c9c93c8c8b66d2/rustyredcore_THG/crates/api/src/plan_substrate/assignment.rs).

**S15 Aries imported revision.** [Project README](https://github.com/plaans/aries/blob/fd5d0d41f66f12060156edcbb224b6c9f4d37176/README.md) and [solver manifest](https://github.com/plaans/aries/blob/fd5d0d41f66f12060156edcbb224b6c9f4d37176/solver/Cargo.toml).

**S16 RLM research.** [Recursive Language Models version 3](https://arxiv.org/html/2512.24601v3). External context and recursive inspection mechanism.

**S17 RLM implementation interfaces.** [Repository](https://github.com/alexzhang13/rlm) and [API reference](https://github.com/alexzhang13/rlm/blob/main/docs/api/rlm.md). Mutable documentation reference; pin a revision before integration.

**S18 LOTUS lazy execution.** [LazyFrame overview](https://lotus-ai.readthedocs.io/en/latest/lazyframe.html) and [API](https://lotus-ai.readthedocs.io/en/latest/lazyframe_api.html).

**S19 LOTUS approximation semantics.** [Cascade documentation](https://lotus-ai.readthedocs.io/en/latest/approximation_cascades.html), [operator concepts](https://lotus-ai.readthedocs.io/en/latest/core_concepts.html) and [join API](https://lotus-ai.readthedocs.io/en/latest/sem_join.html).

**S20 LOTUS pinned implementation.** Revision `aa81339c813e828bc2e4f51d4209a853c81ce7a2`: [LM routing and usage](https://github.com/lotus-data/lotus/blob/aa81339c813e828bc2e4f51d4209a853c81ce7a2/lotus/models/lm.py), [settings](https://github.com/lotus-data/lotus/blob/aa81339c813e828bc2e4f51d4209a853c81ce7a2/lotus/settings.py), [LazyFrame](https://github.com/lotus-data/lotus/blob/aa81339c813e828bc2e4f51d4209a853c81ce7a2/lotus/ast/lazyframe.py) and [cascade optimizer](https://github.com/lotus-data/lotus/blob/aa81339c813e828bc2e4f51d4209a853c81ce7a2/lotus/ast/optimizer/cascade.py).

**S21 Palimpzest public optimization.** [Optimization guide](https://palimpzest.org/docs/user-guide/optimization). Priors, sampled optimization, labels and judges.

**S22 Abacus research.** [Abacus version 3](https://arxiv.org/html/2505.14661v3). Cost-based physical-plan optimization and limits of compositional estimates.

**S23 Palimpzest pinned implementation.** Revision `807ed301c4d2457ef304647e6095184556bd1e83`: [Dataset](https://github.com/mitdbg/palimpzest/blob/807ed301c4d2457ef304647e6095184556bd1e83/src/palimpzest/core/data/dataset.py), [optimizer](https://github.com/mitdbg/palimpzest/blob/807ed301c4d2457ef304647e6095184556bd1e83/src/palimpzest/query/optimizer/optimizer.py), [query processor](https://github.com/mitdbg/palimpzest/blob/807ed301c4d2457ef304647e6095184556bd1e83/src/palimpzest/query/processor/query_processor.py), [configuration](https://github.com/mitdbg/palimpzest/blob/807ed301c4d2457ef304647e6095184556bd1e83/src/palimpzest/query/processor/config.py), [generators](https://github.com/mitdbg/palimpzest/blob/807ed301c4d2457ef304647e6095184556bd1e83/src/palimpzest/query/generators/generators.py) and [model metadata](https://github.com/mitdbg/palimpzest/blob/807ed301c4d2457ef304647e6095184556bd1e83/src/palimpzest/constants.py).

**S24 LOTUS packaging.** [Manifest](https://github.com/lotus-data/lotus/blob/aa81339c813e828bc2e4f51d4209a853c81ce7a2/pyproject.toml) and [LICENSE](https://github.com/lotus-data/lotus/blob/aa81339c813e828bc2e4f51d4209a853c81ce7a2/LICENSE). Inspected version 1.2.4; Python and numeric/embedding dependency constraints; observed license metadata mismatch.

**S25 Palimpzest packaging.** [Manifest](https://github.com/mitdbg/palimpzest/blob/807ed301c4d2457ef304647e6095184556bd1e83/pyproject.toml) and [LICENSE](https://github.com/mitdbg/palimpzest/blob/807ed301c4d2457ef304647e6095184556bd1e83/LICENSE). Inspected version 1.5.3 and dependency constraints.

**S26 Existing harness policy direction.** Supplied project document [North Star Harness Policy](https://chatgpt.com/library?file_id=libfile_8d6790097a488191934fe0e73f6c5d1e&account_id=personal). Bounded advisory policy, deterministic gates, dynamic context and external training interfaces.

**S27 Existing encoder completion criteria.** Supplied [Skill Encoder closeout plan](https://chatgpt.com/library?file_id=libfile_928df838de5c81918b98cfe455605abf&account_id=personal). Public front door, real stages, canonical persistence and distinct evidence classes.

**S28 Adjacent reusable design inputs.** Supplied [Generalized Procedural Engine handoff](https://chatgpt.com/library?file_id=libfile_1135d3399d548191a12879a3ba431277&account_id=personal) and [CoBrowse Presence handoff](https://chatgpt.com/library?file_id=libfile_807268925874819189459bbfd30babba&account_id=personal). Portable domain interfaces, evidence obligations, interruption and effect boundaries; they are historical background only and impose no additional v2 dependency or central product direction.


**S29 Current Compute Offload baseline.** Revision dcec31bb9d73124997b3f98750b3535c7f6fdd02: [manifest](https://github.com/Travis-Gilbert/compute-offload/blob/dcec31bb9d73124997b3f98750b3535c7f6fdd02/Cargo.toml), [W1 execution record](https://github.com/Travis-Gilbert/compute-offload/blob/dcec31bb9d73124997b3f98750b3535c7f6fdd02/docs/plans/w1-execution/RECORD.md), [core](https://github.com/Travis-Gilbert/compute-offload/blob/dcec31bb9d73124997b3f98750b3535c7f6fdd02/src/lib.rs), [context](https://github.com/Travis-Gilbert/compute-offload/blob/dcec31bb9d73124997b3f98750b3535c7f6fdd02/src/context.rs) and [resumption](https://github.com/Travis-Gilbert/compute-offload/blob/dcec31bb9d73124997b3f98750b3535c7f6fdd02/src/resumable.rs). Merged W1 scope, remaining work, dependency pin and reported verification. Source inspection only in this revision.

**S30 Existing pure equality and relational engines.** RustyRedDB revision bf6e58ef633de88ae6e0816a9ac43db0bce6b942: [Datalog manifest](https://github.com/Travis-Gilbert/RustyRedDB/blob/bf6e58ef633de88ae6e0816a9ac43db0bce6b942/crates/rustyred-datalog/Cargo.toml), [pure-engine manifest](https://github.com/Travis-Gilbert/RustyRedDB/blob/bf6e58ef633de88ae6e0816a9ac43db0bce6b942/crates/rustyred-egraph/Cargo.toml), [README](https://github.com/Travis-Gilbert/RustyRedDB/blob/bf6e58ef633de88ae6e0816a9ac43db0bce6b942/crates/rustyred-egraph/README.md) and [exports](https://github.com/Travis-Gilbert/RustyRedDB/blob/bf6e58ef633de88ae6e0816a9ac43db0bce6b942/crates/rustyred-egraph/src/lib.rs). egglog dependency, rule packs, bounded schedules, relational witnesses and stratified negation.

**S31 Existing query equality saturation.** Same RustyRedDB pin: [manifest](https://github.com/Travis-Gilbert/RustyRedDB/blob/bf6e58ef633de88ae6e0816a9ac43db0bce6b942/crates/rustyred-query-saturate/Cargo.toml), [entry point and defaults](https://github.com/Travis-Gilbert/RustyRedDB/blob/bf6e58ef633de88ae6e0816a9ac43db0bce6b942/crates/rustyred-query-saturate/src/lib.rs), [proof replay](https://github.com/Travis-Gilbert/RustyRedDB/blob/bf6e58ef633de88ae6e0816a9ac43db0bce6b942/crates/rustyred-query-saturate/src/proof.rs) and [rules](https://github.com/Travis-Gilbert/RustyRedDB/blob/bf6e58ef633de88ae6e0816a9ac43db0bce6b942/crates/rustyred-query-saturate/src/rules.rs). Query-specific IR, bounded extraction, cost-snapshot checks and same-library rewrite replay.

**S32 Equality-engine explanations.** [egg explanation API](https://egraphs-good.github.io/egg/egg/struct.Explanation.html), [egglog overview](https://egraphs-good.github.io/egglog/docs/egglog/index.html) and [egglog proof reconstruction](https://egraphs-good.github.io/egglog/docs/egglog/proof/index.html). The mutable egglog documentation describes a newer release than the pinned 2.0.0 dependency. Availability and assurance require qualification against the actual pin.

**S33 Differential Dataflow.** [Library](https://docs.rs/differential-dataflow/latest/differential_dataflow/), [advancing time and progress](https://timelydataflow.github.io/differential-dataflow/chapter_3/chapter_3_4.html), [input changes](https://timelydataflow.github.io/differential-dataflow/chapter_3/chapter_3_3.html) and [trace compaction](https://docs.rs/differential-dataflow/latest/differential_dataflow/trace/trait.TraceReader.html). Collection updates, completion frontiers and the distinction between live trace state and durable history.

**S34 DBSP/Feldera.** [SQL and incremental computation introduction](https://docs.feldera.com/sql/intro/). Standing SQL computations, change streams, generated Rust and Calcite integration. A candidate maintenance service alongside authoritative storage.

**S35 cvc5 syntax-guided synthesis.** [Function-synthesis example](https://cvc5.github.io/docs/latest/examples/sygus-fun.html), [synthesis result API](https://cvc5.github.io/docs/latest/api/cpp/classes/synthresult.html) and [options](https://cvc5.github.io/docs/latest/options.html). Grammar-constrained search, solution/no-solution/unknown outcomes, solution checks and grammar-reconstruction options.

**S36 CUE.** [Introduction](https://cuelang.org/docs/introduction/), [working with incomplete values](https://cuelang.org/docs/concept/working-with-incomplete-cue/), [logic of CUE](https://cuelang.org/docs/concept/the-logic-of-cue/) and [validation command](https://cuelang.org/docs/reference/command/cue-help-vet/). Structured values and constraints, unification, concreteness and validation. Incomplete acceptance is not promoted to an unrestricted satisfiability proof.

**S37 CEL.** [Language overview](https://cel.dev/overview/cel-overview). Declared variable/function environments, parse/check/evaluate stages and reusable expressions. Application-defined callback costs remain the host's responsibility.

**S38 JSONata.** [Overview](https://docs.jsonata.org/overview), [processing and sequence semantics](https://docs.jsonata.org/processing) and [embedding](https://docs.jsonata.org/embedding-extending). Nested JSON transformations; special care for missing, singleton, sequence and array results.

**S39 Relational execution.** [Apache DataFusion introduction](https://datafusion.apache.org/user-guide/introduction.html) and [DuckDB documentation](https://duckdb.org/docs/stable/). Candidate relational execution interfaces. Backend choice must preserve the declared query semantics and corpus boundary.

**S40 Numerical optimization.** [HiGHS](https://highs.dev/) and [JuMP solution handling](https://jump.dev/JuMP.jl/stable/manual/solutions/). LP/MIP and supported QP execution, modeling interfaces, termination and available-solution status. HiGHS is an engine; JuMP is a modeling/interface layer.

**S41 Symbolic and dimensional calculation.** [SymPy solveset](https://docs.sympy.org/latest/modules/solvers/solveset.html) and [Numbat documentation](https://numbat.dev/docs/). Symbolic solution domains/conditions and unit-aware calculation. Adapter contracts retain unresolved conditions and measurement assumptions.

**S42 Validated numerical enclosures.** [FLINT/Arb overview](https://flintlib.org/doc/arb/index.html) and [printing/conversion](https://flintlib.org/doc/arb/printing.html). Ball arithmetic and containment-preserving transfer. Approximate output that discards the enclosure does not inherit the guarantee.

**S43 Julia symbolic and scientific computation.** [ModelingToolkit](https://docs.sciml.ai/ModelingToolkit/stable/) and [Symbolics function generation](https://docs.sciml.ai/Symbolics/stable/manual/build_function/). Equation transformations and numerical-model preparation. Generated target-language source requires its own compilation and execution path.

**S44 Statistical inference.** [CmdStan guide](https://mc-stan.org/docs/cmdstan-guide/) and [Stan diagnostic guidance](https://mc-stan.org/learn-stan/diagnostics-warnings.html). Compiled C++ models, CLI execution, convergence and sampling diagnostics. Numerical diagnostics do not establish the correctness of the statistical model.

**S45 R statistical profiles.** [fable](https://fable.tidyverts.org/) and [bnlearn](https://www.bnlearn.com/). Forecasting, Bayesian-network learning and inference. The architecture separately requires explicit uncertainty and causal assumptions.

**S46 Probabilistic logic.** [ProbLog command-line interface](https://problog.readthedocs.io/en/latest/cli.html) and [Scallop implementation](https://github.com/scallop-lang/scallop). Candidate uncertain-fact and logical-inference profiles. Provenance/semiring and dependency choices must be explicit; an arbitrary score is not automatically a probability.

**S47 Formal proof.** [Lean proof validation](https://lean-lang.org/doc/reference/latest/ValidatingProofs/) and [LeanDojo-v2](https://github.com/lean-dojo/LeanDojo-v2). Formal statement checking and model-facing proof environments. Natural-language interpretation and external premises remain separate obligations.

**S48 Learned grounding checks.** [MiniCheck paper](https://aclanthology.org/2024.emnlp-main.499/) and [Bespoke-MiniCheck model card](https://huggingface.co/bespokelabs/Bespoke-MiniCheck-7B). Document-grounded support classification. Unsupported is not inherently a contradiction, and model choice/license/calibration require a deployment gate.

**S49 Causal analysis.** [DoWhy GCM model evaluation](https://www.pywhy.org/dowhy/main/user_guide/modeling_gcm/model_evaluation.html). Model checks and assumption-sensitive causal analysis. Identifiability and substantive causal assumptions are retained explicitly.

**S50 Portable execution.** [Wasmtime security model](https://docs.wasmtime.dev/security.html) and [interruption examples](https://docs.wasmtime.dev/examples-interrupting-wasm.html). Guest isolation and resource controls; trap, yield, host-function work and external cancellation remain distinct.

**S51 JavaScript execution.** [QuickJS documentation](https://www.bellard.org/quickjs/quickjs.html). Embedding, memory/stack limits and interruption. TypeScript compilation and whole-process isolation are additional adapter responsibilities.

**S52 Typed data exchange.** [Arrow columnar/IPC format](https://arrow.apache.org/docs/format/Columnar.html) and [Flight protocol](https://arrow.apache.org/docs/format/Flight.html). Language-neutral relation transfer and optional RPC. Identity, lineage and access scope remain enclosing contracts.

**S53 Relational plan interchange.** [Substrait overview](https://substrait.io/about/) and [extensions](https://substrait.io/extensions/). Supported relational semantics and negotiated functions/types. It is not the full Compute Offload run representation.

**S54 Supervised workers.** [Erlang/OTP supervision principles](https://www.erlang.org/doc/system/sup_princ.html). Child lifecycle, restart strategy and restart limits. Durable receipts and effect reconciliation remain protocol responsibilities.

**S55 Constrained output generation.** [XGrammar documentation](https://xgrammar.mlc.ai/docs/), [constrained decoding overview](https://xgrammar.mlc.ai/docs/latest/start/constrained_decoding.html) and [engine integration](https://xgrammar.mlc.ai/docs/latest/using_xgrammar/engine_integration.html). A serving-integrated aid for generating admissible structures. Structural validity does not establish problem or answer correctness.

**S56 Answer-set programming.** [Potassco guide](https://potassco.org/guide/) and [clingo solving API](https://docs.potassco.org/clingo/python-api/current/clingo/solving.html). Rule/constraint search, stable models and result/enumeration status. A profile must preserve brave/cautious consequence and completion semantics.

**S57 Alternative rule engines and provenance.** [Soufflé provenance](https://www.souffle-lang.com/provenance), [SWI-Prolog incremental tabling](https://www.swi-prolog.org/pldoc/man?section=tabling-incremental) and [finite-domain constraints](https://www.swi-prolog.org/man/clpfd.html). Optional compiled derivations, proof exploration and rule-based search. Existing Rusty Red capabilities should be reused where they already meet the task.

**S58 Relational compilation.** [Apache Calcite](https://calcite.apache.org/). Relational algebra, transformations, optimization and adapters. A possible delegated compiler, not a second owner of the complete run.

**S59 Frontend versus kernel performance.** [SciPy mixed-integer optimization](https://docs.scipy.org/doc/scipy/reference/generated/scipy.optimize.milp.html). The documented implementation wraps HiGHS. Language at the API boundary alone is insufficient evidence for a kernel rewrite.

**S60 Research motivating capability support.** [PAL](https://proceedings.mlr.press/v202/gao23f.html), [Logic-LM](https://aclanthology.org/2023.findings-emnlp.248/) and [S* execution-guided code generation](https://aclanthology.org/2025.findings-emnlp.865/). Program execution, symbolic solving and feedback-guided search motivate the proposed loop. Their evaluated settings do not establish universal gains for this harness or a monotonic relationship between model size and improvement.

**S61 Language-agent verification.** [Kani documentation](https://model-checking.github.io/kani/) and [Verus guide](https://verus-lang.github.io/verus/guide/). Language/toolchain-specific verification remains available through optional agent profiles rather than becoming a requirement for general user tasks.

**S62 Host policy decisions.** [OPA agent-tool policy guidance](https://www.openpolicyagent.org/docs/agent-tool-calling). Policy decision and enforcement are separate responsibilities; using a policy adapter does not delegate host authority to a task worker.

**S63 SMT outcomes and explanations.** [Programming Z3](https://z3prover.github.io/papers/programmingz3). Satisfiability, models, tracked assumptions and unsatisfiable cores. A core is not automatically a minimum explanation; entailment is conditional on the admitted formal premises.

**S64 Theorem-embedded equality engine and distinct standalone dependency.** Inspected Theorem main: [embedded offload manifest](https://github.com/Travis-Gilbert/Theorem/blob/main/compute-offload/Cargo.toml), [theorem-datalog manifest](https://github.com/Travis-Gilbert/Theorem/blob/main/rustyredcore_THG/crates/datalog/Cargo.toml), [theorem-egraph manifest](https://github.com/Travis-Gilbert/Theorem/blob/main/rustyredcore_THG/crates/egraph/Cargo.toml), and [symbolic engine ownership record](https://github.com/Travis-Gilbert/Theorem/blob/main/docs/records/005-symbolic-engines-home.md). Theorem uses local theorem-datalog → theorem-egraph → egglog; standalone Compute Offload uses a different path through RustyRedDB `rustyred-datalog` → `rustyred-egraph` → egglog. These dependencies do not establish a general equality or query-saturation adapter in standalone Compute Offload.
