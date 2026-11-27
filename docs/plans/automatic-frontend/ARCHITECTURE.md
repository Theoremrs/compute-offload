# Compute Offload: Automatic Semantic Frontend

*Architecture proposal · November 2026*

## 1. Purpose

Compute Offload provides an execution and evidence layer around model reasoning. It allows deterministic computation, symbolic reasoning, mathematical optimization, semantic processing, verification, and language-model inference to participate in a shared computational workflow.

However, the effectiveness of this architecture depends on the system's ability to recognize computational opportunities and translate them into executable representations.

Requiring an agent to explicitly discover, select, and invoke computational tools places a substantial portion of that responsibility back on the language model. This introduces unnecessary reasoning overhead, makes capability utilization inconsistent, and limits the benefits of adding new computational engines.

The automatic frontend addresses this problem by establishing a **semantic compilation layer between the user's intentions and the computational environment**.

Its purpose is not simply to reduce inference costs. Its primary objective is to expand the set of problems that a model-driven system can solve correctly, reliably, and efficiently.

The governing principle is:

> The model should reason about the problem, while the environment performs the computations, searches, derivations, and verification procedures that can be expressed more reliably through specialized execution.

Compute Offload should become an ambient capability of the agent harness rather than a tool the agent must remember to use.

## 2. Existing foundation

The current Compute Offload and Theorem repositories already contain substantial infrastructure upon which an automatic frontend can be built.

| Component | Existing responsibility |
|---|---|
| Operation decomposition | Translation of natural-language requests into operation DAGs through model inference |
| Theorem OffloadStage | Learned admission, entity linking, decomposition, execution and evidence binding |
| Planner contract v1 | Extensible operator declarations, typed schemas, dependencies, coverage and lineage |
| Resumable execution | Suspension and continuation of computational workflows across inference boundaries |
| Adaptive fragments | Extension of existing operation graphs as new information becomes available |
| Execution episodes | Recording execution decisions and externally observed outcomes |
| Capability reporting | Reporting supported mathematical profiles and execution limitations |
| Code Mode | General-purpose programmable execution |
| RLM | Adaptive computation and investigation over retained context |
| XERJ | Retrieval and shaping of relevant contextual evidence |

The existing proxy implementation represents an early automatic frontend. It evaluates an incoming request through a learned admission gate, decomposes eligible requests into operations, executes available computational work, and binds the resulting evidence into the model's context.

This architecture should be generalized rather than replaced.

Its principal limitations are the largely binary admission decision, static decomposition instructions, incomplete generalization across harness entry points, and the absence of a mature mechanism for learning how to formulate recurring classes of problems.

The v1 planner contract also remains distinct from the existing execution interfaces. Its presence does not establish that every declared operator or semantic fragment is executable.

## 3. Architectural model

The automatic frontend should be understood as a **semantic compiler**, borrowing concepts from traditional compilers, relational query optimizers, program synthesis, information retrieval, and learned execution policies.

Unlike a conventional compiler, however, its source language is frequently ambiguous. A natural-language request may contain incomplete information, competing interpretations, implicit constraints, and objectives that cannot be fully formalized.

The frontend must therefore preserve uncertainty rather than prematurely collapse the request into a single executable interpretation.

The proposed execution flow is:

**User intention and task state**

↓

**Opportunity detection**

↓

**Grounding and capability retrieval**

↓

**Semantic lowering**

↓

**Validation and admission**

↓

**Compute Offload planning and execution**

↓

**Evidence, witnesses and unresolved obligations**

↓

**Context admission and frontier reasoning**

↓

**Verification, feedback and continued investigation**

This is not exclusively a linear pipeline. The agent may discover new information, revise its interpretation, or introduce additional computational obligations throughout execution.

## 4. Opportunity detection

The frontend should move away from treating an entire request as either offloadable or non-offloadable.

Most substantive requests contain a mixture of computational, semantic, and interpretive work. The relevant unit of offloading is therefore an individual obligation or region of the task.

Consider a request to compare several software repositories, identify their architectural similarities, examine their transitive dependencies, and recommend which would be most useful to Theorem.

| Obligation | Potential execution method |
|---|---|
| Extract dependencies | Deterministic manifest parsing |
| Calculate transitive dependencies | Graph traversal or Datalog |
| Identify overlapping dependencies | Set operations |
| Compare architectural concepts | Semantic operators |
| Evaluate compatibility | Constraint checking |
| Interpret trade-offs | Language-model reasoning |
| Produce recommendations | Language-model synthesis |

The frontend should identify these computational opportunities without necessarily formulating the entire execution graph in advance.

### 4.1 Detection cascade

Opportunity detection should use progressively more expensive mechanisms only when justified.

**Structural detection.** Recognize explicit mathematical expressions, structured data, known query forms, graph references, registered procedures, and other inputs that already admit deterministic interpretation.

**Semantic capability retrieval.** Identify potentially applicable computational methods using embeddings, lexical matching, task features, and previously successful formulations.

**Learned opportunity scoring.** Use a small, locally executed model to estimate whether a candidate obligation would benefit from computational execution.

**Model-assisted formulation.** Invoke a language model when a novel or ambiguous obligation requires semantic interpretation before it can be executed.

Ordinary conversation should normally pass through this cascade without additional language-model inference or substantial latency.

An initial decision not to offload must not prevent later computational opportunities from being recognized.

## 5. Semantic capability index

As Compute Offload incorporates additional engines, a static enumeration of every available operation becomes increasingly unsuitable.

The frontend should instead discover computational capabilities through a semantic index built over the existing operator descriptors and runtime capability declarations.

An operator's description should contain sufficient information to establish:

| Property | Purpose |
|---|---|
| Semantic description | What problem the operator solves |
| Input and output schemas | How the operation is represented |
| Applicable problem classes | When the operator may be useful |
| Preconditions | What must be established before execution |
| Assurance | What the result actually guarantees |
| Limitations | What the operator cannot establish |
| Availability | Whether an eligible backend is currently accessible |
| Resource profile | Expected computational and inference requirements |
| Formulation examples | Previously successful mappings from requests to operations |

For example, a graph reachability operator might be associated with questions concerning dependencies, ancestry, propagation, impact analysis, and connectivity.

Semantic similarity retrieves candidate capabilities. It does not establish applicability, authorize execution, or prove that a retrieved procedure is correct for the current problem.

The frontend must validate the selected capability against its actual schema, operational limits, source authority, and execution environment.

This produces a form of **retrieval-augmented compilation**: the system retrieves relevant computational vocabulary before attempting to formulate a problem.

Only the relevant operator definitions need to be supplied to a model involved in formulation.

This architecture also supports Theorem's compact foreground tool surface. Adding a computational capability should not require adding another tool definition to every model invocation.

## 6. Semantic lowering

Semantic lowering translates an interpreted obligation into a typed representation that Compute Offload can plan and execute.

Three complementary lowering mechanisms should be supported.

### 6.1 Deterministic lowering

When a request is sufficiently structured, it should be translated without additional inference.

Examples include supported mathematical expressions, SQL and Cypher queries, explicit set operations, graph traversals, and known structured procedures.

Existing parsers, query representations, validators, and lowering mechanisms should be reused wherever possible.

### 6.2 Parameterized procedure reuse

Previously validated problem formulations should be reusable across different inputs.

A request concerning the transitive impact of changing a software module may be compiled using an existing dependency-analysis procedure rather than requiring another language model to reconstruct the underlying graph operation.

Reuse should operate on the structure of the problem, not merely on semantic similarity between requests.

Parameters, preconditions, source requirements, and acceptance obligations must be rebound and validated for each invocation.

### 6.3 Model-assisted lowering

Novel, ambiguous, or underspecified problems may require a model to translate natural language into a formal representation.

The model should receive a focused formulation environment containing relevant operator schemas, available source handles, applicable constraints, and required output semantics.

Its responsibility is to formulate the problem, not perform the computation.

The generated representation should be constrained by the existing planner contracts and subjected to deterministic validation wherever possible.

The frontend should prefer small, meaningful computational fragments over speculative decomposition of an entire open-ended task.

## 7. Grounding and semantic correctness

Formal execution introduces an important distinction between computational correctness and formulation correctness.

An SMT solver can correctly solve the wrong constraint system. A graph traversal can correctly traverse the wrong relationships. An optimizer can produce an optimal answer to an objective the user never intended.

The frontend must therefore preserve the connection between the original request and its formal representation.

A grounded computational obligation should retain its intended objective, relevant source references, variables, domains, units, constraints, assumptions, unresolved ambiguities, and acceptance conditions.

This information should remain inspectable throughout execution.

For example, a user might request the least expensive assignment of tasks to a collection of agents. If the available scheduling profile minimizes makespan rather than monetary cost, the frontend must not silently substitute one objective for the other.

Where competing interpretations remain plausible, the system may preserve alternative formulations, acquire additional evidence, or defer the ambiguous portion of the problem to the agent.

**A solver's result is evidence about the encoded problem, not independent proof that the problem was encoded correctly.**

## 8. Composition of computational engines

The frontend should remain independent of individual engine implementations.

Its responsibility is to identify and formulate computational obligations. Compute Offload's existing backend remains responsible for planning, executor selection, execution, accounting, and result production.

| Engine or capability | Computational role |
|---|---|
| Datalog | Relational and logical derivation |
| Equality saturation | Equivalent representation search and optimization |
| SMT | Satisfiability, consistency and counterexample generation |
| Constraint programming | Discrete optimization and assignment |
| Aries | Temporal and resource-constrained scheduling |
| SyGuS | Constrained program and expression synthesis |
| Numerical engines | Mathematical and statistical computation |
| Probabilistic engines | Inference under uncertainty |
| LOTUS | Semantic relational operations and lazy execution |
| Palimpzest / Abacus | Semantic execution-plan optimization |
| Code Mode | General programmable execution where specialized operators are insufficient |

This catalog describes the intended composition model. Individual capabilities remain subject to their actual installed profiles and supported operation contracts.

Delegated semantic engines should retain responsibility for optimizing their internal execution fragments. The outer frontend should not attempt to reproduce the internal planners of LOTUS, Palimpzest, or other specialized systems.

The objective is coordination between engines, not the construction of a universal replacement for them.

## 9. Integration with the agent lifecycle

The automatic frontend should operate throughout the lifecycle of an agent task rather than exclusively before the first inference request.

### Before inference

Recognize readily computable obligations, retrieve relevant procedures, resolve known entities, execute inexpensive derivations, and prepare relevant evidence.

### During investigation

Recognize new computational opportunities arising from tool results, source acquisition, model-generated hypotheses, and changes in task understanding.

Append bounded computational fragments to existing execution plans and retain previously completed work.

### After candidate generation

Identify applicable verification obligations and execute checks against proposed conclusions, calculations, plans, or generated artifacts.

Return counterexamples, failed constraints, contradictory evidence, and other actionable diagnostics.

### Across subsequent turns

Reuse valid computations, invalidate results affected by changed dependencies, and incrementally maintain supported derived views.

The entire frontend should not be rerun indiscriminately before every model invocation. Execution should be driven by meaningful changes in task state and the discovery of new obligations.

## 10. Relationship to Code Mode, RLM and XERJ

Theorem already possesses several mechanisms that participate in the separation of model reasoning from computation.

These should remain distinct but composable.

**Compute Offload** provides typed, optimizable computational execution with explicit semantics, evidence, resource accounting, and verification.

**Code Mode** provides a general-purpose programmable environment through which an agent can combine capabilities, execute algorithms, and investigate problems that cannot be conveniently represented through specialized operators.

**RLM** provides adaptive investigation over retained sources and large contextual environments, allowing the agent to inspect, filter, transform, and recursively reason over information without placing entire corpora into its inference context.

**XERJ** supplies the common evidence-shaping stage for relevant retrieved information entering the agent's context.

**RustyRed** supplies durable identity, source relationships, knowledge, and execution history.

The automatic frontend should integrate with these systems through shared source handles, task state, capability authority, budgets, and evidence contracts.

An RLM investigation may discover a computational obligation that is handed to Compute Offload. Compute Offload may return a result that motivates further RLM investigation. Code Mode may provide an executable method where no specialized operator exists. XERJ and the context-admission layer determine how the resulting evidence reaches the model.

No component needs to absorb the responsibilities of the others.

## 11. Learning and progressive compilation

One of the most significant opportunities is allowing the frontend to improve its ability to formulate computational problems over time.

The existing execution-episode infrastructure and Theorem's self-encoding architecture provide a foundation for this process.

Initially, unfamiliar requests may require a language model to formulate an operation graph.

As similar requests recur, the system can identify common structures, extract reusable parameterized procedures, and progressively reduce the amount of inference required to formulate them.

This creates three levels of reuse.

| Level | Retained information |
|---|---|
| Result reuse | Previously computed results with valid dependencies |
| Plan reuse | A computational structure that can be rebound to new inputs |
| Procedure acquisition | A validated executable method for a recurring class of problems |

Procedure acquisition represents a more substantial form of learning than semantic caching.

The system is not merely remembering how it answered a previous question. It is acquiring a reusable method for addressing similar questions.

### 11.1 Learning from execution

The frontend should collect evidence concerning formulation success, operator applicability, execution cost, verification outcomes, missing information, user corrections, and whether the resulting computation contributed to successful task completion.

These observations can support the improvement of opportunity detection, capability retrieval, formulation templates, cost estimation, and execution-policy decisions.

Successful execution must not automatically become positive evidence of semantic correctness.

A structurally valid operation graph, a successful solver invocation, and a correct final task outcome are different observations.

The existing episode infrastructure's distinction between executor confidence and externally supplied outcomes should be preserved.

### 11.2 Procedure promotion

Repeated computational patterns may become candidates for reusable compilation procedures.

Before becoming active capabilities, these candidates should be evaluated against independent examples, conflicting interpretations, boundary cases, changed inputs, and unsupported conditions.

Existing validation, capability-promotion, and self-encoding mechanisms should be reused rather than introducing an independent authority for learned methods.

The resulting direction can be understood as **semantic just-in-time compilation**: recurring reasoning patterns progressively become executable computational procedures.

## 12. Decision policy and resource economics

The frontend should not be optimized solely to maximize the proportion of work performed outside the language model.

Offloading introduces its own costs, including formulation, retrieval, validation, execution, data movement, and additional inference.

The decision to offload should account for expected task success, correctness improvements, uncertainty reduction, monetary cost, latency, resource consumption, and the consequences of failure.

The system should consider direct model reasoning as a valid execution alternative.

A small computational task may not justify a separate formulation call. A large corpus-processing task may benefit dramatically from deterministic filtering and relational execution. A consequential numerical or logical task may justify additional computation even when doing so increases total cost.

Correctness, authority, and required assurance should remain admission constraints rather than properties that can always be traded away for lower cost.

The optimization target is successful task completion under appropriate resource and assurance requirements.

## 13. Example: research over a grant corpus

Consider a user asking Theorem to identify organizations that could benefit from a new funding initiative while accounting for existing funding relationships and potential duplication of previous investments.

The frontend could first identify available grant records, organizational identities, funding amounts, dates, program descriptions, and relevant source material.

Deterministic operations could normalize and join records, calculate funding totals, identify existing relationships, and derive network properties.

Semantic operators could assess mission alignment, compare program descriptions, and identify potentially overlapping investments.

Where the corpus is incomplete, the RLM or research capabilities could investigate specific missing information.

Compute Offload would return a collection of calculated results, semantic judgments, source references, coverage information, and unresolved uncertainties.

The language model would then interpret those results, evaluate their significance, and produce recommendations.

As additional records become available, supported computations could be updated without repeating the entirety of the investigation.

This example is representative of the desired architecture: the model performs interpretation and judgment while the surrounding environment provides structured, computationally derived evidence.

## 14. Repository ownership

The architecture should preserve Compute Offload as an independently usable computational system.

| Repository or subsystem | Responsibility |
|---|---|
| Compute Offload | Reusable semantic lowering, operator contracts, procedure matching, computational planning and execution |
| Theorem harness | Automatic invocation, agent lifecycle, model access, authority and task-level resource policy |
| RustyRed | Durable procedure records, source identity, dependency tracking and execution history |
| XERJ | Relevant evidence retrieval and presentation |
| Code Mode | General programmable execution and host capability access |
| Django-Theorem | Expensive training, fitting, evaluation and learned-component preparation |

The existing Theorem proxy's OffloadStage should be generalized into reusable functionality wherever its responsibilities are not specific to the proxy.

The native harness, proxy, receiver, and explicit Code Mode invocation should converge on common compilation and execution contracts.

The standalone Compute Offload repository should remain the authoritative source for its reusable implementation. Theorem's vendored copy should continue to consume pinned upstream revisions.

## 15. Implementation sequence

### Phase 1 — Consolidate automatic invocation

Generalize the existing proxy frontend and establish a production-reachable native harness integration.

Preserve existing receipts, source authority, accounting and failure semantics. Establish explicit pass-through behavior for tasks that do not benefit from automatic computation.

### Phase 2 — Capability-aware formulation

Extend existing operator descriptions and capability reporting to support relevant capability retrieval.

Replace the static decomposition vocabulary with schemas selected from the available and authorized operator catalog.

Establish an explicit execution boundary between validated planner contracts and runnable operations.

### Phase 3 — Automatic exact computation

Implement and qualify automatic lowering for supported structured queries, graph operations, sets, numerical computations, and constraint checks.

Compare results against independent reference computations and test whether the formulation preserves the original task requirements.

### Phase 4 — Adaptive execution

Connect the frontend to retained sources, Code Mode, RLM, resumable execution, adaptive fragments, and context admission.

Demonstrate that computational work survives continuation and that newly discovered obligations can be introduced without replaying completed work.

### Phase 5 — Learned opportunity detection

Train and calibrate inexpensive local scoring mechanisms using independently evaluated execution episodes.

Include unsuccessful formulations, missed opportunities, unnecessary offloading, and ordinary conversational requests in the evaluation data.

### Phase 6 — Procedure acquisition

Identify recurring computational structures and derive reusable parameterized procedures.

Validate these procedures on independent workloads before permitting their activation through the existing capability-promotion mechanism.

## 16. Evaluation

The automatic frontend should be evaluated against three configurations:

1. A conventional tool-enabled agent without automatic offloading.
2. An agent using manually declared Compute Offload plans.
3. An agent using the automatic semantic frontend.

All three should receive comparable source access, computational capabilities, task requirements, and resource allowances.

The manually declared configuration helps distinguish the effectiveness of the computational backend from the effectiveness of automatic problem formulation.

Evaluation should measure final task correctness, formulation accuracy, computational coverage, unnecessary offloading, missed computational opportunities, inference consumption, total execution cost, latency, verification effectiveness, and recovery behavior.

The evaluation must account for formulation costs, retries, additional inference, failed operations, and final interpretation quality.

A reduction in model tokens is useful evidence of efficiency, but does not independently establish an improvement in capability.

The primary question is whether the automatic frontend enables the complete agent system to solve more problems correctly under comparable resource constraints.

## 17. Long-term direction

The development of Compute Offload can be understood as a progression through increasingly capable forms of computational participation.

| Level | System capability |
|---|---|
| 0 | The model performs computations through inference |
| 1 | The model explicitly invokes computational tools |
| 2 | The model declares structured computational plans |
| 3 | The harness automatically compiles portions of tasks |
| 4 | The harness learns how to compile recurring problems |
| 5 | The harness acquires and validates new computational methods |

The long-term objective is not to eliminate language models from reasoning.

It is to establish an environment in which language models, symbolic engines, numerical computation, probabilistic inference, semantic processing, and learned procedures can participate in a coherent execution architecture.

The distinction between a model router and Compute Offload is fundamental.

A model router determines which model should perform a task.

Compute Offload should increasingly determine **which portions of a task require model intelligence, which admit reliable computation, and how the two should be composed.**

The automatic frontend makes this distinction operational.

Over time, Theorem should become better not merely at selecting intelligence, but at constructing the computational environments in which intelligence can be most effective.

---

## Source foundation and status

This proposal is grounded in the inspected Compute Offload source revision `64e6729` and Theorem source revision `d44a84e`.

Primary references:

- [Compute Offload Architecture and Technical Requirements](https://github.com/Theoremrs/compute-offload/blob/main/docs/architecture.md)
- [Compute Offload Planner Contract v1](https://github.com/Theoremrs/compute-offload/blob/main/spec/SPEC-PLANNER-CONTRACT-v1.md)
- [Operation Decomposition](https://github.com/Theoremrs/compute-offload/blob/main/src/decompose.rs)
- [Theorem OffloadStage](https://github.com/Theoremrs/Theorem/blob/main/apps/theorem-proxy/src/offload.rs)
- [Adaptive Execution Fragments](https://github.com/Theoremrs/compute-offload/blob/main/src/resumable/adaptive.rs)
- [Execution Episode Infrastructure](https://github.com/Theoremrs/compute-offload/blob/main/src/episodes.rs)
- [Theorem Code Mode / RLM Specification](https://github.com/Theoremrs/Theorem/blob/main/docs/plans/SPEC-THEOREM-CODEMODE-RLM-1.0.md)

The automatic semantic compiler, semantic capability index, generalized harness integration, and progressive procedure-compilation mechanism are proposed architectural extensions. Existing component implementations do not establish their end-to-end operation.

This document does not claim implementation, live deployment verification, or measured performance improvements.
