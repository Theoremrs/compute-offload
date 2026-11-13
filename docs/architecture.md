# Compute Offload Architecture and Technical Requirements

Standalone corpus computation and semantic execution for Theorem and other hosts

Version 1.0 • 13 November 2026

Status: architecture baseline for implementation. The requirements below define the target system; the baseline section identifies existing source behavior. Implementation owners are component roles, not assigned individuals.

## 1 Purpose and architectural decisions

We will build the reusable capability in the standalone Compute Offload module. Theorem will consume its versioned public interfaces and replace its embedded implementations after a deliberate parity migration. Compute Offload will prepare, execute and account for work around model calls: source access, exact computation, semantic processing, planning, scheduling, context construction and recovery. This includes work before an initial call when a procedure is already known, and work between calls when an agent is still discovering what to investigate.

The central idea is to keep a large body of information in an accessible execution environment. An agent requests computations over that information and receives bounded results, evidence and handles for further inspection. Supported semantic computations can be delegated to actual LOTUS or Palimpzest libraries. Native executors handle exact work, Aries schedules declared work under temporal and resource constraints, and context packing determines which evidence should enter the next model call. Rusty Red provides a first-class storage and graph adapter beneath these interfaces.

Five decisions govern the design.

1. **Standalone Compute Offload owns the reusable implementation.** Theorem owns application policy, user interaction and its host adapters. There must be no dependency from the reusable core back into Theorem application internals.
2. **Direct LOTUS and Palimpzest with Abacus integrations are required scope.** They are optional installation dependencies for individual deployments. Reimplementing selected ideas in Rust does not satisfy the integration requirements.
3. **Aries is an upstream migration as well as an integration.** Theorem already contains a native joint scheduling and assignment adapter. Its behavior must be preserved in standalone Compute Offload before the embedded implementation is retired.
4. **One runtime owns the enclosing execution.** Budgets, capability boundaries, identities, evidence, checkpoints and final accounting remain coherent across native solvers, Python workers and recursive model calls. An inner optimizer has authority only over its delegated fragment.
5. **The complete scope remains visible throughout delivery.** Every requirement has a stable identifier, an acceptance condition and a delivery gate. Sequencing changes when a capability is delivered; it does not silently remove that capability.

This is a general infrastructure capability. The Mott proposal is a useful research demonstration, and Theorem context management is a separate product use case. Neither should require domain-specific rules in the core. The system does not depend on training a new foundation model, nor does it claim that symbolic execution or a solver makes unstructured source claims true.

In this document, **MUST** defines an acceptance obligation. **SHOULD** permits an explicit, recorded exception. **MAY** identifies an extension. Proposed interfaces and package boundaries are design contracts, not claims about APIs already present in the repository.

## 2 Verified implementation baseline

The baseline is source inspection, not an executed build, benchmark or deployment certification. Compute Offload was inspected at `fe791d696af99c33418ca57175ec320d85c71688`; Theorem at `0b6e97d34d8de94f1cff133d61c9c93c8c8b66d2`. Public dependency observations are pinned separately in the source register. [S01–S15]

| Area | Existing source behavior | Required development |
| --- | --- | --- |
| Standalone planning | Typed operations, physical candidates, dependency ordering and per-operation selection; observed cost substitution is available. | Delegated semantic fragments, explicit quality policy, richer observations and coordinated planning. |
| Exact and learned execution | Datalog, graph/set operations, constraints, learned-executor registration and handoff mechanisms. | A common runtime boundary for corpus, semantic and custom executors across restart. Fixture learned models are not production quality evidence. |
| Resumption | Fixed DAG execution can pause for host synthesis, accept results and continue through later exact or model operations. | Injected services, durable handles, schema-aware result validation, adaptive fragments and integrated replanning. |
| Context injection | Canonical strings, rough token estimates, truncation and an economic injection decision. | Preserve all resolved dependencies; construct evidence-aware packets with actual token accounting and explicit omissions. |
| Cache | Versioned entries, graph freshness and host-maintained update paths. | Full semantic identity, uncertainty preservation and dependency-aware invalidation. |
| Aries | Present in Theorem embedded Compute Offload and its scheduling path; absent from the inspected standalone manifest. | Port native temporal contracts, dispatch and tests upstream; preserve host scheduling and lease behavior. |
| LOTUS and Abacus | Upstream libraries provide usable semantic execution and optimization APIs. No direct adapter is established in the inspected standalone baseline. | Real, pinned worker integrations through the public Compute Offload entry point. |
| Rusty Red | Standalone depends on its Datalog engine and contains a graph snapshot carrier. | A live, scoped corpus adapter with source revisions, lazy relations and selective materialization. |

### Correctness gaps that block broad semantic use

**G01 Mixed dependency loss.** The current synthesis preparation first resolves bindings, but the injection path collects non-neural dependency facts and rebuilds a prompt from the original input with binding objects removed. A synthesis operation depending on both an exact result and an earlier model output can therefore lose the model output when injection is chosen. The replacement must carry the resolved typed input through context construction. [S02]

**G02 Quality floors are advisory today.** When no candidate meets the requested floor, selection can choose the highest available quality and mark the floor unmet. A resume path can also substitute raw confidence for a zero quality value. The new contract must distinguish an estimate, a confidence report, observed success and an explicit policy allowing degraded work. [S01, S03]

**G03 Freshness can inflate quality.** A fresh cache candidate currently receives quality 1.0, and its key is based on operation kind plus input key. A cached uncertain semantic result must retain its uncertainty, with a key that includes all relevant interpretation dependencies. [S01]

**G04 Resume reconstructs the default CPU registry.** A custom executor or corpus connection cannot be assumed to survive persistence and restart merely because initial execution supports it. Runtime services must be supplied consistently to both initial execution and continuation. [S03]

**G05 Replanning and fusion are not fully wired execution behavior.** Replanning exists as a helper; the resumable path does not automatically invoke it. Its cardinality fallback can use unrelated completed work. Fusion discounts estimated cost without demonstrating a merged physical invocation. These must become explicit, observable runtime capabilities. [S01, S03, S04]

**G06 Fact packing lacks evidence semantics.** The current block uses an approximately bytes-divided-by-four token estimate, stable string order and a stop-at-first-overflow rule. It does not optimize relevance, source coverage, claim support or contradiction retention. The existing Pumpkin pack model provides a useful foundation, but currently supports additive values, costs, pins and exclusions rather than all these richer constraints. [S01, S05]

**G07 Structural results can be overstated.** Graph membership checks do not establish textual entailment. A source hash establishes integrity relative to recorded bytes, not factual truth. The MCP residual instruction that calls all supplied facts exact needs a typed evidence-aware replacement before semantic results enter that path. [S01, S06, S07]

**G08 Preprocessing claims need scheduling and accounting discipline.** The current resumable path can return ready model requests before independent ready CPU work. The injection decision is made after relevant computation has happened. Neither behavior proves that every useful operation runs before a model call or that the entire preceding computation was economically justified. [S01–S03]

These gaps are mapped to requirement IDs and release tests in Sections 13 and 14. They must not disappear behind the addition of new backends.

## 3 Component ownership and system boundaries

| Component | Responsibility | Boundary |
| --- | --- | --- |
| Compute Offload core | Canonical contracts, mixed operation graph, delegated fragments, admission, execution state, results and receipts. | Independent of Theorem UI, business workflows and provider SDK choices. |
| Native executors | Exact queries and set/graph operations, Datalog, supported SMT and constraint programs, bounded learned specialists. | Their guarantees are relative to supplied inputs, formalization and executor semantics. |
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

**CO-OWN-03 Explicit deployment profiles.** Exact-only, native scheduling and semantic-worker profiles MUST advertise their installed capabilities. Acceptance: an exact-only deployment requires no Python runtime; requesting an absent backend returns a typed unavailable result before work is dispatched.

**CO-OWN-04 Single authority per decision.** Each plan revision MUST identify the owner of backend selection, inner physical choices, scheduling, resource admission and final task acceptance. Acceptance: a delegated optimizer cannot change unrelated operations, exceed its allowance or create an unapproved effect.

Suggested packaging is a Rust core with native backend features, transport and host interfaces, a Rusty Red adapter, and independently packaged LOTUS and Palimpzest workers. These are logical boundaries; creating a separate crate for every interface is not an architectural requirement.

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

A Python REPL can be an agent-facing environment while the canonical state remains in Rust and storage adapters. Direct use of the upstream RLM implementation is compatible with this design if it obeys these interfaces. It does not replace the common budget, evidence or recovery contract.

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

Provider exceptions can currently become false filter/join decisions or null extraction fields inside Palimpzest. This is a material research correctness issue. The adapter must preserve failed or unknown execution state and prevent service failures from becoming evidence that a document is irrelevant. If the chosen upstream API does not expose enough information, a narrow pinned adapter or upstream change is required before that route passes acceptance. [S23]

### Worker protocol and operator capabilities

Each worker advertises its library, adapter and protocol versions; supported operators; input/output shapes; model features; global-operation requirements; checkpoint ability; and cancellation limits. The host submits a typed fragment with source handles, constraints and allowance. The worker reports planning/calibration and execution events, then returns canonical results and lineage. Every invocation is correlated to the enclosing run.

| Operation family | Adapter obligation |
| --- | --- |
| Map and filter | Preserve input row identity and distinguish rejection from failed evaluation. |
| Extraction and splitting | Retain one-to-many lineage, schema validation and source spans for each extracted claim. |
| Semantic join | Declare supported join kinds and candidate scope; current LOTUS semantic joins support inner joins, not unrestricted SQL join semantics. |
| Rank and top-k | State whether ranking covers the full relation or a candidate subset; preserve global ordering semantics across partitions. |
| Aggregate and grouping | Link the aggregate to its member evidence and report omitted or failed members. |
| Deduplication and entity matching | Preserve uncertainty and reversible identity decisions. |
| Search and candidate generation | Separate retrieval recall from the accuracy of subsequent semantic judgments. |
| Agentic per-record work | Inherit parent model/tool capabilities and budgets; expose nested work and effects. |

Partitioning is an execution choice, not permission to change semantics. Concatenating independent batch aggregates or batch top-k outputs is insufficient without a correct global combination step. A join over retrieved candidates is not an exhaustive corpus join.

**CO-SEM-01 Real LOTUS route.** A pinned LOTUS library MUST execute supported fragments through Compute Offload's public entry point. Acceptance: a real library run returns schemas, identities, lineage, model-call accounting and explicit unsupported outcomes; a class with the backend's name or a stub does not satisfy this requirement.

**CO-SEM-02 Real Abacus route.** A pinned Palimpzest library with Abacus MUST compare multiple physical implementations on a supported workload. Acceptance: measurements, sampling expense, selected route and held-out evaluation are retained; prior-only execution is distinguished from measured optimization.

**CO-SEM-03 Isolated environments.** LOTUS and Palimpzest MUST have separate locked environments at the inspected dependency pins. Acceptance: independently reproducible installs and worker version handshakes succeed; exact-only Rust deployment remains independent. LOTUS requires NumPy below 2 and sentence-transformers below 4, while Palimpzest pins NumPy 2.0.2 and sentence-transformers 5.0.0. [S24, S25]

**CO-SEM-04 Complete inference mediation.** Supported completion, helper, judge, embedding, reranking and agent-tool paths MUST obey the host's inference and capability boundary. Acceptance: instrumented runs prove every path is accounted for and authorized; required log probabilities, structured output and modalities are verified, and unsupported or silently dropped parameters cannot qualify a route as supported.

**CO-SEM-05 Failure preservation.** Worker, provider, parsing and schema failures MUST remain failed, partial or unknown results. Acceptance: injected provider outages cannot become negative semantic labels or successful empty extractions, including the Palimpzest failure path described above.

**CO-SEM-06 Neutral durable plans.** Persisted cross-process plans MUST use canonical contracts and pinned dependencies. Acceptance: no untrusted pickle is required to reopen a run; a worker restart either resumes a declared checkpoint or explicitly restarts a bounded fragment with duplicate-call accounting.

**CO-SEM-07 Honest capability and lineage mapping.** Each advertised operator MUST have a tested lowering, lineage recipe and coverage contract. Acceptance: joins, aggregates, ranking and one-to-many extraction preserve source identity under empty, duplicate, partial and partitioned inputs; unsupported global semantics are refused.

## 7 Aries migration and temporal scheduling

Theorem already embeds `aries-solver` at revision `fd5d0d41f66f12060156edcbb224b6c9f4d37176`. Its temporal adapter jointly assigns declared tasks to eligible agents and selects start times. It supports precedence, pins, calendars, cumulative agent capacity, shared resource limits and disjunctive groups, with a finite horizon and makespan objective. The host invokes it alongside Pumpkin context packing. This is existing source functionality to move upstream. [S10–S14]

The current adapter is a scheduling model over a fixed task graph. It does not select arbitrary semantic implementations, invent research methods or expose a general hierarchical planner. The upstream Aries solver and its higher-level planning components are separate; the imported README marks older planning components deprecated and the newer engine experimental. A general HTN/PDDL integration requires its own contract and evidence. [S15]

Scheduling follows semantic plan selection or an explicitly bounded iteration between selection and feasibility. A delegated worker exposes schedulable granularity: a whole opaque fragment, declared batches, or individual tasks where supported. Aries schedules only what the adapter actually exposes. The host still admits work through live leases and rate limits because estimated durations and relative start positions do not reserve real resources.

**CO-ARI-01 Upstream native adapter.** Standalone Compute Offload MUST receive Theorem's temporal types, dispatch, pinned dependency, evidence behavior and relevant tests. Acceptance: a standalone public call invokes real Aries; disabling the feature returns unavailable rather than substituting another solver; Theorem consumes the upstream API.

**CO-ARI-02 Constraint parity.** Migration MUST preserve task identity, eligibility, assignments, time units, pins, calendars, precedence, exclusivity, cumulative capacities and horizon validation. Acceptance: existing fixtures and a bounded exhaustive oracle agree, and an independent schedule validator rejects invalid returned assignments or intervals.

**CO-ARI-03 Typed solver outcomes.** Optimal, feasible, infeasible, unknown, invalid and unavailable outcomes MUST remain distinct. Acceptance: a timeout without an incumbent cannot be labeled infeasible or dispatched; accepting a feasible incumbent is an explicit policy choice.

**CO-ARI-04 Evidence distinctions.** Solver status, schedule validation, objective optimality, receipt integrity and mathematical proof MUST be separate fields. Acceptance: Aries receipts retain their solver-result classification and do not acquire proof claims or semantic-quality success labels from generic numeric mappings.

**CO-ARI-05 Live admission and replanning.** Scheduling MUST compose with host leases and versioned replan state. Acceptance: actual latency cannot oversubscribe protected capacity; started or accepted work remains pinned; completed effects are not repeated; measured milliseconds are never substituted into relative-unit schedules.

**CO-ARI-06 Bounded and explicit models.** Solve size, integer domain, horizon, timeout and cancellation behavior MUST be bounded and advertised. Acceptance: unsupported combined objectives or optional implementation alternatives are rejected or represented by a separately versioned extension, not implied by the existing makespan adapter.

The current CP receipt's quality constants for optimal, feasible and unknown outcomes must not train semantic calibration. Similarly, Aries elapsed wall time must not be relabeled measured CPU time when CPU consumption is unobserved. [S12]

## 8 Planning cost and quality

The runtime separates three decisions: what inquiry to perform, how to implement a declared computation, and when/where to execute admitted work. The agent or stored procedure owns the first; Compute Offload and a delegated semantic optimizer own the second at explicit boundaries; the scheduler and host admission own the third.

The current planner's per-operation choices remain useful for native operations and known alternatives. They are not equivalent to Abacus's measured search over a semantic pipeline. Nor is there a verified e-graph planner in the standalone baseline. A Rusty Red query optimizer can be used through its adapter without attributing its implementation to Compute Offload. [S01, S22]

Quality is multidimensional. Candidate recall, extraction accuracy, citation support, solver feasibility and source reliability answer different questions. A single scalar may be useful within a specified optimizer objective, but the result envelope must retain the underlying measures and their scope. Confidence estimates, oracle agreement and human-labeled correctness must not be collapsed into one unqualified probability.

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

Rusty Red can hold durable relations, lineage and materialized views through its adapter. Incremental exact operations can avoid repeating unaffected work. Semantic results may require reevaluation when evidence or interpretation changes; a database delta engine does not automatically provide correct incremental LLM reasoning. The current maintained-cache APIs are a starting point, not evidence that general dependency maintenance is complete. [S01, S07]

## 11 Learned policy and reusable procedures

Theorem's existing north-star design already places a bounded, model-independent policy outside frontier models. It includes action scoring, deterministic gates, episode capture, stable-prefix preservation and later external training. Compute Offload should supply compatible observations and execution choices without absorbing the full Theorem policy or training stack. The skill-encoder handoff also requires that a public front door invoke real stages and persist/reload canonical objects; the same standard applies to these integrations. [S26, S27]

**CO-LEARN-01 Versioned feedback.** The runtime MUST expose episodes and receipts suitable for cost estimation, calibration, policy evaluation and procedure encoding. Acceptance: training or evaluation data retains model/backend versions, source scope, observed outcomes and whether actions came from a prior or learned policy.

**CO-LEARN-02 Bounded learned choices.** Learned routing or context scoring MUST select within admitted capabilities and remain subordinate to deterministic limits and host policy. Acceptance: a score cannot authorize a new tool, increase a budget, override a required quality gate or promote durable capability by itself.

**CO-LEARN-03 Reusable specialist path.** Repeated procedures SHOULD be eligible for cached plans, encoded skills, compiled exact routines or learned specialists after measured validation. Acceptance: promoted artifacts retain provenance, versioned semantics and grounding tests; external training remains replaceable, and cross-provider policy transfer is evaluated rather than assumed.

The existing learned-executor mechanism is relevant infrastructure, but fixture models do not establish research accuracy. The core's current general learned-executor parameter bound must be respected; larger models belong behind the host or worker interface rather than being smuggled into the bounded in-process path. [S08]

## 12 Theorem migration and downstream demonstrations

### Bidirectional parity inventory

Migration must compare both repositories. Standalone has its own dependency and contract evolution; Theorem has Aries and host integration. Copying one tree over the other risks losing functionality or reintroducing internal path dependencies. The inventory should map every real entry point, operation variant, public type, wire schema, receipt shape, cache behavior, solver feature and recovery path.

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

## 13 Delivery ledger and release gates

The complete specification is the scope baseline. Work may proceed in parallel where dependencies allow. A narrow early slice does not constitute completion of the architecture.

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

Every short ID in this table has the `CO-` prefix. Cross-cutting requirements remain owned even when they apply to several work packages. All requirements start as specified obligations; existing source mechanisms supply migration inputs and evidence, not automatic completion credit for the new integrated contract.

### Acceptance suite

| Test | Required evidence | Principal requirements |
| --- | --- | --- |
| T01 Contract parity | Equivalent public library and MCP requests; version rejection; typed error and result parity. | OWN-01–03, IR-01, MIG-05 |
| T02 Mixed bindings | Exact and neural parents, nested/array values, false/zero/null, forced injection/truncation and persisted resume. | IR-02, RUN-02, CTX-01 |
| T03 Quality enforcement | No qualifying candidate; explicit degraded policy; raw confidence kept separate from observed outcome. | PLAN-01, EVID-01/04 |
| T04 Cache correctness | Changed source/prompt/model/schema/scope, uncertain hit, partial negative and corrected entity merge. | DATA-02/05, CACHE-01–04 |
| T05 Runtime restart | Real registered native, corpus and semantic services after persist/process restart; pending result validation. | RUN-01/02/06, SEM-06 |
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

## 14 Open decisions and retained extensions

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

Retained extension **EXT-01** is Abacus selection across LOTUS physical implementations. It requires explicit adapters, shared metrics and evidence that cross-backend selection pays for its overhead. The W4 adapter owner owns the decision after both independent routes pass T07/T08.

Retained extension **EXT-02** is joint choice of semantic implementations and temporal placement. The present Aries model takes fixed tasks and a makespan objective. Optional alternatives, placement-dependent costs/durations and combined objectives require a new model, validation and comparative workloads. The W3/W5 owners evaluate this after scheduling and plan-selection measurements exist.

Retained extension **EXT-03** is higher-level action or hierarchical planning through Aries-related planning components. It requires action/method/precondition/effect semantics and independent maturity evaluation. It must not be advertised as delivered by migrating the existing solver. The native backend owner retains this decision after a concrete workflow demonstrates need.

Retained extension **EXT-04** is richer context optimization with coverage quotas, support implications, diversity and non-additive utilities. Bundle-based packing is a valid initial implementation. The context owner must keep unsupported constraints visible and evaluate extensions against T14 and the context workload.

Retained extension **EXT-05** is broader incremental semantic maintenance and automatically learned reusable procedures. Dependency tracking and feedback are required now; automatic maintenance or promotion requires validated update semantics and grounding evidence. W2/W7 owners retain the decision.

These extensions are deliberately separate from the required direct integrations, Aries migration, corpus access, context construction and downstream cutover. A release can omit an extension while still reporting it accurately. It cannot claim the full architecture complete with a stub semantic worker, an unported Aries path or a Theorem consumer that continues to run its duplicate implementation.

## 15 Source register

Repository observations below are pinned to inspected commits. Public documentation was accessed on 13 November 2026 and may change. Project handoffs are design inputs; their broader market claims and historical implementation statements are not adopted as fresh verification. The source register supports factual baseline statements; normative requirements are the architectural decisions in this document.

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

**S28 Adjacent reusable design inputs.** Supplied [Generalized Procedural Engine handoff](https://chatgpt.com/library?file_id=libfile_1135d3399d548191a12879a3ba431277&account_id=personal) and [CoBrowse Presence handoff](https://chatgpt.com/library?file_id=libfile_807268925874819189459bbfd30babba&account_id=personal). Portable domain interfaces, evidence obligations, interruption and effect boundaries; their application-specific surfaces remain downstream.
