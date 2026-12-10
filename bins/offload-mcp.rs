//! A stdio MCP server over the compute-offload planner.
//!
//! Speaks newline-delimited JSON-RPC 2.0 on stdin/stdout. V0 tools execute and
//! resume work; `validate_plan_v1` validates the expanded neutral contracts.
//!
//! The transport is a minimal JSON-RPC loop over the synchronous planner. If
//! protocol coverage needs to grow (sampling, resources, notifications from the
//! server), swap it for the official `rmcp` SDK; the tool dispatch in `call_tool`
//! stays the same.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use hmac::{Hmac, Mac};
use serde_json::{json, Value};
use sha2::Sha256;

use compute_offload::budget::BudgetLimits;
use compute_offload::context::{
    byte_bound, ConservativeBound, ContextPacket, Fit, Limits, Material, PromptEnvelope,
    PromptPolicy, ResolvedContext, StrictBasis, StrictPacket, UnverifiedReason,
};
use compute_offload::decompose::decompose_and_plan;
use compute_offload::executors::sygus::{parse_digest, SynthesisCapability, SynthesisExecutor};
use compute_offload::executors::{
    execute_operations_with_registry, ExecutionRun, ExecutorRegistry,
};
use compute_offload::feedback::recalibrate;
use compute_offload::frontend::{
    render_context, CapabilityIndex, FormulationState, Frontend, Offload, Runtime, TaskState,
};
use compute_offload::graph::{stable_hash, GraphSnapshot};
use compute_offload::resumable::checkpoint::{
    CheckpointError, CheckpointStatus, FileCheckpointStore,
};
use compute_offload::resumable::{
    execute_until_synthesis_with, resume_plan_with, schema_constrained_synthesis_ids,
    ExecutionFailure, ExecutionOutcome, PendingSynthesis, ResumeError, SynthesisResult,
};
use compute_offload::workers::structured_problem::{
    discover_profile, prepare_problem, PreparationError, StructuredProblem,
};
use compute_offload::workers::WorkerCommand;
use compute_offload::{
    plan_from_json, CalibrationSample, OffloadLedger, Operation, OperationPlanner, PlannerConfig,
    DEFAULT_FACT_TOKEN_BUDGET,
};
use serde::Serialize;

const LEGACY_PROTOCOL_VERSION: &str = "2024-11-05";
const MRTR_PROTOCOL_VERSION: &str = "2026-07-28";
const MAX_SESSION_RECORDS: usize = 256;
const CHECKPOINT_DIR_ENV: &str = "OFFLOAD_CHECKPOINT_DIR";
const CUE_WORKER_ENV: &str = "OFFLOAD_CUE_WORKER";
static SESSION_TICK: AtomicU64 = AtomicU64::new(1);

fn checkpoint_store() -> Result<Option<&'static FileCheckpointStore>, CheckpointError> {
    static STORE: OnceLock<Result<Option<FileCheckpointStore>, CheckpointError>> = OnceLock::new();
    STORE
        .get_or_init(|| {
            std::env::var_os(CHECKPOINT_DIR_ENV)
                .map(FileCheckpointStore::open)
                .transpose()
        })
        .as_ref()
        .map(Option::as_ref)
        .map_err(Clone::clone)
}

/// Host secret that signs the portable `request_state` when there is no durable
/// store. Without it the token's digest only detects corruption, so a caller
/// can edit and re-digest the prompt policy or budget it carries.
const STATE_KEY_ENV: &str = "OFFLOAD_STATE_KEY";
const SIGNED_STATE_PREFIX: &str = "offload-signed:1:";
const MIN_STATE_KEY_BYTES: usize = 32;

fn state_key() -> Result<Option<&'static [u8]>, String> {
    static KEY: OnceLock<Result<Option<Vec<u8>>, String>> = OnceLock::new();
    KEY.get_or_init(|| {
        let Some(key) = std::env::var_os(STATE_KEY_ENV) else {
            return Ok(None);
        };
        let key = key.into_encoded_bytes();
        if key.len() < MIN_STATE_KEY_BYTES {
            return Err(format!(
                "{STATE_KEY_ENV} must be at least {MIN_STATE_KEY_BYTES} bytes"
            ));
        }
        Ok(Some(key))
    })
    .as_ref()
    .map(|key| key.as_deref())
    .map_err(Clone::clone)
}

fn state_mac(key: &[u8]) -> Hmac<Sha256> {
    <Hmac<Sha256> as Mac>::new_from_slice(key).expect("HMAC accepts a key of any length")
}

/// Sign a portable state for the caller to hold. Unchanged without a key.
fn sign_state(state: String) -> Result<String, String> {
    let Some(key) = state_key()? else {
        return Ok(state);
    };
    let mut mac = state_mac(key);
    mac.update(state.as_bytes());
    let tag: String = mac
        .finalize()
        .into_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Ok(format!("{SIGNED_STATE_PREFIX}{tag}:{state}"))
}

/// The portable state inside a token this server signed, checked in constant
/// time. Without a key the token is the state, as before.
fn verified_state(token: &str) -> Result<&str, String> {
    let Some(key) = state_key()? else {
        return Ok(token);
    };
    let refused = || "request_state is not signed by this server".to_string();
    let (tag, state) = token
        .strip_prefix(SIGNED_STATE_PREFIX)
        .and_then(|rest| rest.split_once(':'))
        .ok_or_else(refused)?;
    if tag.len() != 64 || !tag.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(refused());
    }
    let mut decoded = [0; 32];
    for (at, byte) in decoded.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&tag[2 * at..2 * at + 2], 16).map_err(|_| refused())?;
    }
    let mut mac = state_mac(key);
    mac.update(state.as_bytes());
    mac.verify_slice(&decoded).map_err(|_| refused())?;
    Ok(state)
}

/// Host opt-in for the cvc5 unary synthesis profile. Operation data can never
/// name an executable, arguments, or a deployment identity, so the trusted
/// installation is attested once per server process from these variables. All
/// three are required together: a binary without both real digests is not a
/// deployment this server can bind results to.
const CVC5_BINARY_ENV: &str = "OFFLOAD_CVC5_BINARY";
const CVC5_DEPLOYMENT_ENV: &str = "OFFLOAD_CVC5_DEPLOYMENT_REVISION";
const CVC5_SOURCE_ENV: &str = "OFFLOAD_CVC5_SOURCE_REVISION";

/// The registry every execution path shares: the crate's CPU arms plus, when the
/// host opted in, one attested cvc5 deployment. Discovery is never implicit
/// here, so an absent opt-in yields a typed `unavailable` receipt rather than a
/// binary picked up from `PATH`. The deployment is probed once per process and
/// cloned from that attestation, so every receipt in the process carries the
/// same backend identity.
fn execution_registry() -> Result<ExecutorRegistry, String> {
    static EXECUTOR: OnceLock<Result<Option<SynthesisExecutor>, String>> = OnceLock::new();
    let executor = match EXECUTOR.get_or_init(attested_executor) {
        Ok(executor) => executor.clone(),
        Err(error) => return Err(error.clone()),
    };
    let mut registry = ExecutorRegistry::with_default_cpu_arms();
    if let Some(executor) = executor {
        registry.register(Box::new(executor));
    }
    Ok(registry)
}

fn attested_executor() -> Result<Option<SynthesisExecutor>, String> {
    let Some(capability) = attested_capability()? else {
        // No opt-in: the kind stays unregistered, so every synthesis step
        // reports typed `unavailable` instead of borrowing another engine.
        return Ok(None);
    };
    SynthesisExecutor::connect(&capability)
        .map(Some)
        .map_err(|error| format!("{CVC5_BINARY_ENV} deployment is not usable: {error}"))
}

fn attested_capability() -> Result<Option<SynthesisCapability>, String> {
    let Some(binary) = std::env::var_os(CVC5_BINARY_ENV) else {
        return Ok(None);
    };
    let binary = PathBuf::from(binary);
    if !binary.is_absolute() {
        return Err(format!(
            "{CVC5_BINARY_ENV} must be an absolute path to a cvc5 executable the host trusts"
        ));
    }
    Ok(Some(SynthesisCapability {
        binary,
        deployment_revision: attested(CVC5_DEPLOYMENT_ENV)?,
        source_revision: attested(CVC5_SOURCE_ENV)?,
    }))
}

fn attested(variable: &str) -> Result<[u8; 32], String> {
    let text = std::env::var_os(variable).ok_or_else(|| {
        format!("{variable} is required once {CVC5_BINARY_ENV} is set: receipts bind to it")
    })?;
    let text = text
        .to_str()
        .ok_or_else(|| format!("{variable} must be UTF-8"))?;
    parse_digest(text).map_err(|error| format!("{variable}: {error}"))
}

#[derive(Clone)]
struct SessionRecord<T> {
    value: T,
    last_used: u64,
}
/// Process-global tap for `route_operation` calls (W4). Every routed call
/// appends one row so the ledger feeds the observed cost model.
fn route_ledger() -> &'static Mutex<Vec<Value>> {
    static LEDGER: OnceLock<Mutex<Vec<Value>>> = OnceLock::new();
    LEDGER.get_or_init(|| Mutex::new(Vec::new()))
}

fn negotiated_protocol() -> &'static Mutex<String> {
    static VERSION: OnceLock<Mutex<String>> = OnceLock::new();
    VERSION.get_or_init(|| Mutex::new(LEGACY_PROTOCOL_VERSION.to_string()))
}

type SessionMap<T> = Mutex<BTreeMap<String, SessionRecord<T>>>;

fn session_map<T: Send + 'static>(
    cell: &'static OnceLock<SessionMap<T>>,
) -> &'static SessionMap<T> {
    cell.get_or_init(|| Mutex::new(BTreeMap::new()))
}

static LEDGERS: OnceLock<SessionMap<OffloadLedger>> = OnceLock::new();
static FEEDBACK: OnceLock<SessionMap<Vec<CalibrationSample>>> = OnceLock::new();
static SESSIONS: OnceLock<SessionMap<String>> = OnceLock::new();

fn session_ledgers() -> &'static SessionMap<OffloadLedger> {
    session_map(&LEDGERS)
}

fn session_feedback() -> &'static SessionMap<Vec<CalibrationSample>> {
    session_map(&FEEDBACK)
}

fn pending_sessions() -> &'static SessionMap<String> {
    session_map(&SESSIONS)
}

fn session_tick() -> u64 {
    SESSION_TICK.fetch_add(1, Ordering::Relaxed)
}

fn prune_sessions<T>(records: &mut BTreeMap<String, SessionRecord<T>>, preserve: &str) {
    while records.len() > MAX_SESSION_RECORDS {
        let victim = records
            .iter()
            .filter(|(key, _)| key.as_str() != preserve)
            .min_by_key(|(_, record)| record.last_used)
            .map(|(key, _)| key.clone());
        let Some(victim) = victim else {
            break;
        };
        records.remove(&victim);
    }
}

fn session_value<T: Clone>(
    records: &Mutex<BTreeMap<String, SessionRecord<T>>>,
    key: &str,
) -> Option<T> {
    let mut records = records.lock().unwrap();
    let record = records.get_mut(key)?;
    record.last_used = session_tick();
    Some(record.value.clone())
}

fn insert_session_value<T>(
    records: &Mutex<BTreeMap<String, SessionRecord<T>>>,
    key: String,
    value: T,
) {
    let mut records = records.lock().unwrap();
    records.insert(
        key.clone(),
        SessionRecord {
            value,
            last_used: session_tick(),
        },
    );
    prune_sessions(&mut records, &key);
}

fn session_id(arguments: &Value) -> String {
    arguments
        .get("session_id")
        .and_then(Value::as_str)
        .unwrap_or("default")
        .to_string()
}

fn record_complete_run(arguments: &Value, run: &ExecutionRun) {
    let session_id = session_id(arguments);
    {
        let mut ledgers = session_ledgers().lock().unwrap();
        let record = ledgers
            .entry(session_id.clone())
            .or_insert_with(|| SessionRecord {
                value: OffloadLedger::default(),
                last_used: session_tick(),
            });
        record.value.entries.extend(run.ledger.entries.clone());
        record.last_used = session_tick();
        prune_sessions(&mut ledgers, &session_id);
    }
    {
        let mut feedback = session_feedback().lock().unwrap();
        let record = feedback
            .entry(session_id.clone())
            .or_insert_with(|| SessionRecord {
                value: Vec::new(),
                last_used: session_tick(),
            });
        record.value.extend(run.calibration_samples.clone());
        record.last_used = session_tick();
        prune_sessions(&mut feedback, &session_id);
    }
}

/// Flatten executor receipts into canonical fact lines. Closure pairs render as
/// `start,end`; any other output renders as one compact JSON line.
/// Typed facts from every receipt, each labeled with its producer and how it
/// was obtained. Closure pairs render as `start,end` lines; other outputs as
/// one compact JSON line, as in the v0 fact block.
fn context_from_receipts(run: &ExecutionRun) -> ResolvedContext {
    let receipts: BTreeMap<String, compute_offload::executors::ExecutionReceipt> = run
        .receipts
        .iter()
        .cloned()
        .map(|receipt| (receipt.operation_id.clone(), receipt))
        .collect();
    let declared: serde_json::Map<String, Value> = run
        .receipts
        .iter()
        .map(|receipt| {
            (
                receipt.operation_id.clone(),
                json!({"$from": receipt.operation_id, "path": ""}),
            )
        })
        .collect();
    let resolved: serde_json::Map<String, Value> = run
        .receipts
        .iter()
        .map(|receipt| (receipt.operation_id.clone(), receipt.output.clone()))
        .collect();
    ResolvedContext::from_resolved_input(
        &Value::Object(declared),
        &Value::Object(resolved),
        &receipts,
    )
}

#[derive(schemars::JsonSchema, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct PrepareProblemArguments {
    problem: StructuredProblem,
}

fn tool_definitions() -> Value {
    let mut definitions = json!({
        "tools": [
            {
                "name": "plan",
                "description": "Plan a compute-offload operation DAG. Input is a PlannerInvocation (operations, optional cache_entries, config). Returns an OffloadPlan with per-step decisions and a cost summary.",
                "inputSchema": { "type": "object", "properties": { "operations": { "type": "array" } }, "required": ["operations"] }
            },
            {
                "name": "decompose_and_plan",
                "description": "Validate an LLM-emitted operation DAG and plan it. Input: { emission: <OperationDag>, graph_version?: u64 }. Returns { plan } or { rejection }.",
                "inputSchema": { "type": "object", "properties": { "emission": { "type": "object" }, "graph_version": { "type": "integer" } }, "required": ["emission"] }
            },
            {
                "name": "execute_plan",
                "description": concat!(
                    "Execute through the next synthesis boundary. Optional budget.max_calls and budget.max_concurrent cap run dispatch reservations, not calls the host makes separately. ",
                    "By default synthesis is unchecked. To enforce a limit, set token_limit and tokenizer_attestation = \"one_token_per_original_byte_with_framing_included\". ",
                    "The projected sampling prompt counts the server's schema instruction once, including for fallback clients. The host must account for other provider framing in stable_prefix_tokens or tool_overhead_tokens. ",
                    "Strict runs charge a positive reserved_output_tokens (default 2048). Native sampling asks for at most this amount, capped at 2048; fallback clients receive the reservation and must enforce it. ",
                    "A prompt that does not fit is refused before a budget hold or dispatch. The checkpoint preserves the declaration; explicit resume refuses new prompt options and native retries ignore replayed options. Without OFFLOAD_CHECKPOINT_DIR the portable request_state is caller-held; its digest is not a signature, so set OFFLOAD_STATE_KEY to have the server sign it and refuse edited or unsigned tokens. ",
                    "Returns a complete run, native MRTR InputRequiredResult on 2026-07-28 clients, or a pending result on earlier clients."
                ),
                "inputSchema": { "type": "object", "properties": {
                    "operations": { "type": "array" }, "snapshot": { "type": "object" }, "session_id": { "type": "string" },
                    "token_limit": { "type": "integer", "minimum": 0 },
                    "stable_prefix_tokens": { "type": "integer", "minimum": 0 },
                    "tool_overhead_tokens": { "type": "integer", "minimum": 0 },
                    "reserved_output_tokens": { "type": "integer", "minimum": 1 },
                    "tokenizer_attestation": { "type": "string", "enum": ["one_token_per_original_byte_with_framing_included"] },
                    "budget": { "type": "object", "additionalProperties": false, "properties": {
                        "max_calls": { "type": "integer", "minimum": 0 },
                        "max_concurrent": { "type": "integer", "minimum": 0 }
                    } }
                }, "required": ["operations"] }
            },
            {
                "name": "resume_plan",
                "description": "Resume a pending execution with request_state and correlated results. Include the original session_id if one was supplied to execute_plan. Synthesis prompt options (token_limit, tokenizer_attestation, stable_prefix_tokens, tool_overhead_tokens, reserved_output_tokens) are a typed error here: the run admits every frontier under the prompt policy persisted with its checkpoint, which resume arguments can neither widen nor downgrade (a caller-held portable request_state is protected only against corruption unless OFFLOAD_STATE_KEY signs it; OFFLOAD_CHECKPOINT_DIR keeps the state out of the caller's hands entirely). A native retry of execute_plan replays those options because the protocol asks it to, and they are ignored on that path for the same reason.",
                "inputSchema": { "type": "object", "properties": { "request_state": { "type": "string" }, "results": { "type": "array" }, "session_id": { "type": "string" } }, "required": ["request_state", "results"] }
            },
            {
                "name": "ledger_totals",
                "description": "Return accumulated ledger and calibration totals for session_id. When no session exists, optional operations seed a plan-only summary.",
                "inputSchema": { "type": "object", "properties": { "session_id": { "type": "string" }, "operations": { "type": "array" }, "graph_version": { "type": "integer" } } }
            },
            {
                "name": "route_operation",
                "description": "Route symbolic work (reachability, transitive closure, shortest and weighted paths, counts, aggregations, set operations, joins over graph or tabular facts) to the exact CPU executors and return a compact fact block for prompt injection. Call before reasoning over such questions. Returns { facts (one-per-line), receipt_digest, residual_instruction (describes the evidence actually supplied), evidence (per-fact class and producer), omissions (reopenable handles), injected_token_estimate, token_accounting, truncated, total_available; with token_limit also rendered_prompt, the exact counted prompt bytes }. By default the fact budget is the 800-token heuristic over raw fact lines, so token_accounting.verified is false and the limit is not enforced: injected_token_estimate understates the annotated prompt that is actually rendered. Pass token_limit (with optional stable_prefix_tokens, tool_overhead_tokens, reserved_output_tokens, in preference to detail) to pack against that limit instead: no target tokenizer can cross JSON, so the request is counted by the one-token-per-original-byte bound and rendered_prompt plus the declared envelope are what that figure covers. That bound verifies the limit only when the host attests its condition with tokenizer_attestation = \"one_token_per_original_byte_with_framing_included\": the provider emits at most one token per original byte and every normalization, chat-template marker and framing token it bills is inside rendered_prompt or the declared envelope. Without the attestation the accounting is still returned but token_accounting.fit is unverified (limit reported, never claimed satisfied) — do not infer that all providers fit the bound. A verified fit additionally reserves reserved_output_tokens. token_accounting.total_request_tokens is null when the total exceeds every expressible limit. Present but invalid token options, or any other tokenizer_attestation value, is a typed tool error raised before the operations execute. Pass detail: full to return the complete fact set. Input: { operations: [Operation], snapshot?: GraphSnapshot, detail?: \"full\", token_limit?: integer, stable_prefix_tokens?: integer, tool_overhead_tokens?: integer, reserved_output_tokens?: integer, tokenizer_attestation?: \"one_token_per_original_byte_with_framing_included\", caller_surface?: string }.",
                "inputSchema": { "type": "object", "properties": { "operations": { "type": "array" }, "snapshot": { "type": "object" }, "detail": { "type": "string" }, "token_limit": { "type": "integer", "minimum": 0 }, "stable_prefix_tokens": { "type": "integer", "minimum": 0 }, "tool_overhead_tokens": { "type": "integer", "minimum": 0 }, "reserved_output_tokens": { "type": "integer", "minimum": 0 }, "tokenizer_attestation": { "type": "string", "enum": ["one_token_per_original_byte_with_framing_included"] }, "caller_surface": { "type": "string" } }, "required": ["operations"] }
            },
            {
                "name": "route_ledger",
                "description": "Return route_operation ledger rows. cpu_ms sums observed CPU only; cpu_measurement says whether that total is complete, partial, or unobserved. Also includes operation_kinds, injected_tokens, receipt_digest, and caller_surface.",
                "inputSchema": { "type": "object", "properties": {} }
            },
            {
                "name": "validate_plan_v1",
                "description": "Validate a version 1 neutral planner contract and operator descriptors. Returns a typed valid/invalid declaration result. Does not execute, install backends, authorize effects, or verify semantic truth.",
                "inputSchema": schemars::schema_for!(compute_offload::contracts::PlanRequest)
            },
            {
                "name": "offload",
                "description": "Compile a task into exact work before the model reasons about it. Ordinary conversation returns { status: \"pass\" } without inference. An explicit structured.operations DAG is lowered and executed directly. Otherwise the capability index nominates kinds and the result is { status: \"needs_formulation\", request, state }: answer request.prompt with JSON matching request.output_schema (only the nominated kinds plus neural_synthesis), then call offload_resume with that state and your emission. { status: \"executed\" } carries outcomes (evidence cited by offload:<receipt> handle and evidence class, plus obligations left to the model) and context, a block ready to place in the model's context. The task text stays the objective; a formulation's own objective is kept only as its interpretation. When an outcome has pending_synthesis, supply its correlated replies to resume_plan with its request_state and the original session_id.",
                "inputSchema": { "type": "object", "properties": {
                    "text": { "type": "string" }, "task_id": { "type": "string" },
                    "structured": { "type": "object" }, "snapshot": { "type": "object" },
                    "session_id": { "type": "string" }
                }, "required": ["text"] }
            },
            {
                "name": "offload_resume",
                "description": "Resume an offload that asked for formulation. Input: { state: <the state offload returned, unmodified>, emission: <JSON answering its request.prompt>, snapshot? }. An emission with no operations passes the task back to the model. Kinds outside the nominated set, malformed DAGs and edited state are tool errors. Returns the same shape as offload.",
                "inputSchema": { "type": "object", "properties": {
                    "state": { "type": "object" }, "emission": { "type": "object" }, "snapshot": { "type": "object" },
                    "session_id": { "type": "string" }
                }, "required": ["state", "emission"] }
            },
            {
                "name": "structured_problem_profile",
                "description": "Discover the installed structured problem worker, contract version and profile limits.",
                "inputSchema": { "type": "object", "additionalProperties": false }
            },
            {
                "name": "prepare_structured_problem",
                "description": "Check a versioned structured problem against its field constraints. Returns source observations, defaults, unresolved fields and conflicts.",
                "inputSchema": schemars::schema_for!(PrepareProblemArguments)
            }
        ]
    });
    if std::env::var_os(CHECKPOINT_DIR_ENV).is_some() {
        definitions["tools"].as_array_mut().unwrap().push(json!({
            "name": "checkpoint_status",
            "description": "Read the latest durable run state using a checkpoint handle and the original session_id. Returns the current frontier, the stored final outcome, or preserved progress after interruption.",
            "inputSchema": { "type": "object", "properties": { "request_state": { "type": "string" }, "session_id": { "type": "string" } }, "required": ["request_state"] }
        }));
    }
    definitions
}

fn parse_operations(arguments: &Value) -> Result<Vec<Operation>, String> {
    let operations = arguments
        .get("operations")
        .cloned()
        .ok_or_else(|| "missing 'operations'".to_string())?;
    serde_json::from_value(operations).map_err(|e| e.to_string())
}

fn graph_version(arguments: &Value) -> u64 {
    arguments
        .get("graph_version")
        .and_then(Value::as_u64)
        .unwrap_or(0)
}

fn parse_snapshot(arguments: &Value) -> Result<Option<GraphSnapshot>, String> {
    arguments
        .get("snapshot")
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|error| format!("invalid 'snapshot': {error}"))
}

enum ToolDispatch {
    Complete(Value),
    Pending(PendingSynthesis),
    Failed(Box<ExecutionFailure>),
    CheckpointRejected(CheckpointError),
    ResumeRejected(ResumeError),
    PreparationRejected(PreparationError),
}

fn complete<T: serde::Serialize>(value: T) -> Result<ToolDispatch, String> {
    serde_json::to_value(value)
        .map(ToolDispatch::Complete)
        .map_err(|error| error.to_string())
}

fn dispatch_execution(
    arguments: &Value,
    outcome: ExecutionOutcome,
) -> Result<ToolDispatch, String> {
    match outcome {
        ExecutionOutcome::Complete(run) => {
            record_complete_run(arguments, &run);
            complete(run)
        }
        ExecutionOutcome::PendingSynthesis(pending) => {
            protect_portable_pending(arguments, pending).map(ToolDispatch::Pending)
        }
        ExecutionOutcome::Failed(failure) | ExecutionOutcome::Blocked(failure) => {
            Ok(ToolDispatch::Failed(Box::new(failure)))
        }
    }
}

fn protect_portable_pending(
    arguments: &Value,
    mut pending: PendingSynthesis,
) -> Result<PendingSynthesis, String> {
    pending.request_state = sign_state(pending.request_state)?;
    insert_session_value(
        pending_sessions(),
        stable_hash(&pending.request_state),
        session_id(arguments),
    );
    Ok(pending)
}

fn legacy_resume(
    request_state: &str,
    arguments: &Value,
    results: Vec<SynthesisResult>,
) -> Result<ToolDispatch, String> {
    let state_key = stable_hash(request_state);
    let preserved_session = session_value(pending_sessions(), &state_key);
    let supplied_session = arguments.get("session_id").and_then(Value::as_str);
    if let (Some(preserved), Some(supplied)) = (preserved_session.as_deref(), supplied_session) {
        if preserved != supplied {
            return Err(format!(
                "resume session_id '{supplied}' does not match preserved session '{preserved}'"
            ));
        }
    }
    let mut effective_arguments = arguments.clone();
    if let Some(session_id) = preserved_session {
        if !effective_arguments.is_object() {
            effective_arguments = json!({});
        }
        effective_arguments["session_id"] = json!(session_id);
    }
    let registry = execution_registry()?;
    let outcome = match resume_plan_with(
        verified_state(request_state)?,
        results,
        &registry,
        &OperationPlanner::new(PlannerConfig::default()),
    ) {
        Ok(outcome) => outcome,
        Err(error @ ResumeError::RejectedMetering { .. }) => {
            return Ok(ToolDispatch::ResumeRejected(error));
        }
        Err(error) => return Err(error.to_string()),
    };
    pending_sessions().lock().unwrap().remove(&state_key);
    dispatch_execution(&effective_arguments, outcome)
}

/// Run one tool by name and return its structured result.
fn call_tool(name: &str, arguments: &Value) -> Result<ToolDispatch, String> {
    match name {
        "validate_plan_v1" => tool_validate_plan_v1(arguments),
        "plan" => complete(plan_from_json(arguments, graph_version(arguments))?),
        "decompose_and_plan" => tool_decompose_and_plan(arguments),
        "execute_plan" => tool_execute_plan(arguments),
        "resume_plan" => tool_resume_plan(arguments),
        "checkpoint_status" => tool_checkpoint_status(arguments),
        "ledger_totals" => tool_ledger_totals(arguments),
        _ => call_routing_tool(name, arguments),
    }
}

fn call_routing_tool(name: &str, arguments: &Value) -> Result<ToolDispatch, String> {
    match name {
        "route_operation" => tool_route_operation(arguments),
        "offload" => tool_offload(arguments),
        "offload_resume" => tool_offload_resume(arguments),
        "structured_problem_profile" => tool_structured_problem_profile(arguments),
        "prepare_structured_problem" => tool_prepare_structured_problem(arguments),
        "route_ledger" => Ok(ToolDispatch::Complete(
            json!({ "entries": route_ledger().lock().unwrap().clone() }),
        )),
        other => Err(format!("unknown tool '{other}'")),
    }
}

fn parse_task(arguments: &Value) -> Result<TaskState, String> {
    let text = arguments
        .get("text")
        .and_then(Value::as_str)
        .ok_or("missing 'text'")?;
    let task_id = match arguments.get("task_id").and_then(Value::as_str) {
        Some(id) => id.to_string(),
        None => format!("task:{}", stable_hash(text)),
    };
    let mut task = TaskState::new(task_id, text);
    if let Some(structured) = arguments.get("structured") {
        task.structured = serde_json::from_value(structured.clone())
            .map_err(|e| format!("invalid 'structured': {e}"))?;
    }
    Ok(task)
}

/// Run the frontend with this process's executors and return its outcome,
/// with the context block a host places before inference when work ran.
fn run_frontend(
    arguments: &Value,
    step: impl FnOnce(&Frontend, &Runtime<'_>) -> Result<Offload, String>,
) -> Result<ToolDispatch, String> {
    let registry = execution_registry()?;
    let planner = OperationPlanner::new(PlannerConfig::default());
    let runtime = Runtime {
        snapshot: parse_snapshot(arguments)?,
        planner: &planner,
        registry: &registry,
    };
    let mut offload = step(
        &Frontend::new(CapabilityIndex::builtin(&registry)),
        &runtime,
    )?;
    let context = match &mut offload {
        Offload::Executed { outcomes, .. } => {
            if outcomes
                .iter()
                .any(|outcome| outcome.pending_synthesis.is_some())
            {
                let store = match checkpoint_store() {
                    Ok(store) => store,
                    Err(error) => return Ok(ToolDispatch::CheckpointRejected(error)),
                };
                for outcome in outcomes.iter_mut() {
                    if let Some(pending) = outcome.pending_synthesis.take() {
                        outcome.pending_synthesis = Some(match &store {
                            Some(store) => match store.save(&session_id(arguments), pending) {
                                Ok(pending) => pending,
                                Err(error) => return Ok(ToolDispatch::CheckpointRejected(error)),
                            },
                            None => protect_portable_pending(arguments, pending)?,
                        });
                    }
                }
            }
            Some(render_context(outcomes))
        }
        Offload::Pass { .. } | Offload::NeedsFormulation { .. } => None,
    };
    let mut value = serde_json::to_value(offload).map_err(|e| e.to_string())?;
    if let Some(context) = context {
        value["context"] = json!(context);
    }
    Ok(ToolDispatch::Complete(value))
}

fn tool_offload(arguments: &Value) -> Result<ToolDispatch, String> {
    let task = parse_task(arguments)?;
    run_frontend(arguments, |frontend, runtime| {
        frontend.offload(&task, runtime).map_err(|e| e.to_string())
    })
}

fn tool_offload_resume(arguments: &Value) -> Result<ToolDispatch, String> {
    let state: FormulationState =
        serde_json::from_value(arguments.get("state").cloned().ok_or("missing 'state'")?)
            .map_err(|e| format!("invalid 'state': {e}"))?;
    let emission = arguments.get("emission").ok_or("missing 'emission'")?;
    run_frontend(arguments, |frontend, runtime| {
        frontend
            .offload_resume(&state, emission, runtime)
            .map_err(|e| e.to_string())
    })
}

fn tool_validate_plan_v1(arguments: &Value) -> Result<ToolDispatch, String> {
    let bytes = serde_json::to_vec(arguments).map_err(|error| error.to_string())?;
    complete(compute_offload::contracts::inspect_json(&bytes))
}

fn cue_worker_command() -> Option<WorkerCommand> {
    std::env::var_os(CUE_WORKER_ENV).map(WorkerCommand::new)
}

fn tool_structured_problem_profile(arguments: &Value) -> Result<ToolDispatch, String> {
    if !arguments.as_object().is_some_and(serde_json::Map::is_empty) {
        return Err("structured_problem_profile takes no arguments".to_string());
    }
    match discover_profile(cue_worker_command().as_ref()) {
        Ok(manifest) => complete(json!({"status": "available", "manifest": manifest})),
        Err(error) => Ok(ToolDispatch::PreparationRejected(error)),
    }
}

fn tool_prepare_structured_problem(arguments: &Value) -> Result<ToolDispatch, String> {
    if let Some(version) = unsupported_problem_version(arguments)? {
        return Ok(ToolDispatch::PreparationRejected(
            PreparationError::UnsupportedVersion(version),
        ));
    }
    let arguments: PrepareProblemArguments =
        serde_json::from_value(arguments.clone()).map_err(|error| error.to_string())?;
    match prepare_problem(&arguments.problem, cue_worker_command().as_ref()) {
        Ok(preparation) => complete(json!({"status": "prepared", "preparation": preparation})),
        Err(error) => Ok(ToolDispatch::PreparationRejected(error)),
    }
}

/// Check top-level wrapper keys and detect unsupported problem versions before
/// `deny_unknown_fields` deserialization, matching `validate_plan_v1` semantics.
fn unsupported_problem_version(arguments: &Value) -> Result<Option<u16>, String> {
    let Some(object) = arguments.as_object() else {
        return Ok(None);
    };
    if let Some(unknown) = object.keys().find(|key| key.as_str() != "problem") {
        return Err(format!("unknown field `{unknown}`, expected `problem`"));
    }
    let version = object
        .get("problem")
        .and_then(|problem| problem.get("version"))
        .and_then(Value::as_u64)
        .and_then(|value| u16::try_from(value).ok());
    Ok(version.filter(|&value| value != 1))
}

fn tool_decompose_and_plan(arguments: &Value) -> Result<ToolDispatch, String> {
    let emission = arguments
        .get("emission")
        .cloned()
        .ok_or_else(|| "missing 'emission'".to_string())?;
    let outcome = decompose_and_plan(&emission, graph_version(arguments));
    complete(outcome)
}

fn parse_run_budget(arguments: &Value) -> Result<Option<BudgetLimits>, String> {
    let Some(budget) = arguments.get("budget") else {
        return Ok(None);
    };
    let fields = budget.as_object().ok_or("'budget' must be an object")?;
    let mut limits = BudgetLimits::default();
    for (axis, value) in fields {
        let limit = match axis.as_str() {
            "max_calls" => &mut limits.max_calls,
            "max_concurrent" => &mut limits.max_concurrent,
            _ => return Err(format!("unknown budget limit '{axis}'")),
        };
        *limit = Some(
            value
                .as_u64()
                .ok_or_else(|| format!("budget.{axis} must be a nonnegative integer"))?,
        );
    }
    Ok(Some(limits))
}

fn tool_execute_plan(arguments: &Value) -> Result<ToolDispatch, String> {
    // Parse the prompt declaration before the operations, so an unusable one is
    // a typed failure rather than exact work spent toward a frontier that will
    // be refused, or a silently unchecked dispatch.
    let admission = PromptDeclaration::parse(arguments)?;
    let operations = parse_operations(arguments)?;
    let snapshot = parse_snapshot(arguments)?;
    let prompt_policy = match admission {
        Some(declaration) => declaration.policy(),
        None => PromptPolicy::default(),
    };
    let config = PlannerConfig {
        graph_version: graph_version(arguments),
        budget: parse_run_budget(arguments)?,
        prompt_policy,
        ..PlannerConfig::default()
    };
    let store = match checkpoint_store() {
        Ok(store) => store,
        Err(error) => return Ok(ToolDispatch::CheckpointRejected(error)),
    };
    let registry = execution_registry()?;
    let outcome = execute_until_synthesis_with(
        operations,
        snapshot,
        config.clone(),
        &registry,
        &OperationPlanner::new(config),
    );
    match (store, outcome) {
        (Some(store), ExecutionOutcome::PendingSynthesis(pending)) => {
            Ok(match store.save(&session_id(arguments), pending) {
                Ok(pending) => ToolDispatch::Pending(pending),
                Err(error) => ToolDispatch::CheckpointRejected(error),
            })
        }
        (_, outcome) => dispatch_execution(arguments, outcome),
    }
}

fn request_state(arguments: &Value) -> Result<&str, String> {
    arguments
        .get("request_state")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing 'request_state'".to_string())
}

fn tool_checkpoint_status(arguments: &Value) -> Result<ToolDispatch, String> {
    let handle = request_state(arguments)?;
    match checkpoint_store() {
        Ok(Some(store)) => match store.status(&session_id(arguments), handle) {
            Ok(status) => complete(status),
            Err(error) => Ok(ToolDispatch::CheckpointRejected(error)),
        },
        Ok(None) => Err("durable checkpoints are disabled".into()),
        Err(error) => Ok(ToolDispatch::CheckpointRejected(error)),
    }
}

fn tool_resume_plan(arguments: &Value) -> Result<ToolDispatch, String> {
    let request_state = request_state(arguments)?;
    // Refused before the store is consulted, so a call that tries to redeclare
    // the prompt policy costs no revision and leaves the frontier resumable.
    reject_resume_prompt_options(arguments)?;
    let results: Vec<SynthesisResult> = serde_json::from_value(
        arguments
            .get("results")
            .cloned()
            .ok_or_else(|| "missing 'results'".to_string())?,
    )
    .map_err(|error| error.to_string())?;
    resume_execution(request_state, arguments, results)
}

fn resume_execution(
    request_state: &str,
    arguments: &Value,
    results: Vec<SynthesisResult>,
) -> Result<ToolDispatch, String> {
    let store = match checkpoint_store() {
        Ok(Some(store)) => store,
        Ok(None) => return legacy_resume(request_state, arguments, results),
        Err(error) => return Ok(ToolDispatch::CheckpointRejected(error)),
    };
    match store.resume(
        &session_id(arguments),
        request_state,
        results,
        &execution_registry()?,
        &OperationPlanner::new(PlannerConfig::default()),
    ) {
        Ok(ExecutionOutcome::PendingSynthesis(pending)) => Ok(ToolDispatch::Pending(pending)),
        Ok(outcome) => dispatch_execution(arguments, outcome),
        Err(error) => Ok(ToolDispatch::CheckpointRejected(error)),
    }
}

fn tool_ledger_totals(arguments: &Value) -> Result<ToolDispatch, String> {
    let session_id = session_id(arguments);
    let ledger = session_value(session_ledgers(), &session_id);
    let ledger = match ledger {
        Some(ledger) => ledger,
        None => {
            let operations = parse_operations(arguments)?;
            let plan = OperationPlanner::new(PlannerConfig {
                graph_version: graph_version(arguments),
                ..PlannerConfig::default()
            })
            .plan(operations);
            let mut ledger = OffloadLedger::default();
            ledger.record_plan(&plan);
            ledger
        }
    };
    let samples = session_value(session_feedback(), &session_id).unwrap_or_default();
    let mut totals = serde_json::to_value(ledger.totals()).map_err(|e| e.to_string())?;
    totals["session_id"] = json!(session_id);
    totals["calibration_sample_count"] = json!(samples.len());
    totals["calibration"] =
        serde_json::to_value(recalibrate(0, &samples)).map_err(|e| e.to_string())?;
    Ok(ToolDispatch::Complete(totals))
}

fn tool_route_operation(arguments: &Value) -> Result<ToolDispatch, String> {
    // Parse every routing option before dispatch, so an unusable option is a
    // typed failure rather than wasted exact work or a silent revert.
    let routing = Routing::parse(arguments)?;
    let operations = parse_operations(arguments)?;
    let operation_kinds: Vec<String> = operations
        .iter()
        .filter_map(|op| serde_json::to_value(&op.kind).ok())
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect();
    let snapshot = parse_snapshot(arguments)?;
    let caller_surface = arguments
        .get("caller_surface")
        .and_then(Value::as_str)
        .unwrap_or("mcp")
        .to_string();

    let registry = execution_registry()?;
    let run =
        execute_operations_with_registry(operations, snapshot, PlannerConfig::default(), &registry);
    let (cpu_count, cpu_ms) = run
        .receipts
        .iter()
        .filter(|receipt| receipt.cpu_time_observation.is_observed())
        .fold((0, 0.0), |(count, total), receipt| {
            (count + 1, total + receipt.cost.cpu_ms)
        });
    let cpu_measurement = match cpu_count {
        0 => "unobserved",
        count if count == run.receipts.len() => "complete",
        _ => "partial",
    };
    let context = context_from_receipts(&run);
    let strict = strict_pack(&routing, &context)?;
    let packet = match &strict {
        Some(packed) => packed.packet().clone(),
        None => ContextPacket::pack(
            &context,
            if routing.detail_full {
                u64::MAX
            } else {
                DEFAULT_FACT_TOKEN_BUDGET
            },
        ),
    };
    let block = packet.fact_block();
    let receipt_digest = stable_hash(&run.receipts);
    let accounting = token_accounting(&packet, strict.as_ref(), routing.attested);
    // The exact bytes the verdict was drawn on, taken from the strict pack so it
    // cannot drift from what was counted. `facts` plus `residual_instruction`
    // are not them: the rendered prompt also carries the instruction, evidence
    // labels, omission summary and residual text. The legacy path has no counted
    // text, so it reports none rather than inviting an unverified comparison.
    let rendered_prompt = strict.as_ref().map(|packed| packed.packet().render());
    // W4 ledger tap: one row per routed call, feeding the observed cost model.
    route_ledger().lock().unwrap().push(json!({
        "operation_kinds": operation_kinds,
        "cpu_ms": cpu_ms,
        "cpu_measurement": cpu_measurement,
        "injected_tokens": block.injected_tokens,
        "receipt_digest": receipt_digest,
        "caller_surface": caller_surface,
        "accounting_basis": packet.fit_basis,
    }));

    let mut result = json!({
        "facts": block.render(),
        "receipt_digest": receipt_digest,
        "residual_instruction": compute_offload::context::residual_instruction(&packet.facts, &packet.omissions),
        "injected_token_estimate": block.injected_tokens,
        "token_accounting": accounting,
        "truncated": block.truncated,
        "total_available": block.total_available,
        "evidence": packet.facts.iter().map(|fact| json!({
            "label": fact.label, "producer": fact.producer(), "evidence": fact.evidence, "quality": fact.quality,
        })).collect::<Vec<_>>(),
        "omissions": packet.omissions,
    });
    if let Some(prompt) = rendered_prompt {
        result["rendered_prompt"] = json!(prompt);
    }
    Ok(ToolDispatch::Complete(result))
}

/// The bound condition a host must attest for a byte-conservative limit to
/// verify: the target tokenizer emits at most one token per original byte, and
/// every normalization, chat-template marker and framing token it bills sits
/// inside the counted prompt plus the declared envelope. Any other value is
/// rejected rather than guessed.
const TOKENIZER_ATTESTATION: &str = "one_token_per_original_byte_with_framing_included";

/// How a routed call should be packed, fully validated before dispatch.
#[derive(Debug)]
struct Routing {
    detail_full: bool,
    limit: Option<u64>,
    attested: bool,
    envelope: PromptEnvelope,
}

impl Routing {
    fn parse(arguments: &Value) -> Result<Self, String> {
        let (limit, attested) = attested_limit(arguments)?;
        Ok(Self {
            detail_full: arguments.get("detail").and_then(Value::as_str) == Some("full"),
            limit,
            attested,
            envelope: prompt_envelope(arguments)?,
        })
    }
}

/// `token_limit` and its tokenizer attestation, parsed together for both tools.
/// An attestation without a limit attests nothing, so it is refused here once
/// rather than in each caller.
fn attested_limit(arguments: &Value) -> Result<(Option<u64>, bool), String> {
    let limit = optional_tokens(arguments, "token_limit")?;
    let attested = attest_tokenizer(arguments)?;
    if limit.is_none() && attested {
        return Err(format!(
            "`tokenizer_attestation` = {TOKENIZER_ATTESTATION} attests a bound for a \
             `token_limit`; pass token_limit or omit the attestation"
        ));
    }
    Ok((limit, attested))
}

/// The host framing a caller charges inside its limit: stable prefix, tool
/// overhead and reserved output. An absent count is zero framing; a present but
/// unusable one is a typed error, never a silently dropped charge.
fn prompt_envelope(arguments: &Value) -> Result<PromptEnvelope, String> {
    Ok(PromptEnvelope {
        stable_prefix_tokens: optional_tokens(arguments, "stable_prefix_tokens")?
            .unwrap_or_default(),
        tool_overhead_tokens: optional_tokens(arguments, "tool_overhead_tokens")?
            .unwrap_or_default(),
        reserved_output_tokens: optional_tokens(arguments, "reserved_output_tokens")?
            .unwrap_or_default(),
    })
}

/// CO-CTX-02 over MCP: the strict synthesis prompt policy a caller opts into on
/// `execute_plan`. No target tokenizer can cross JSON, so the limit rides the
/// same attested one-token-per-original-byte bound and the same envelope keys
/// and attestation string `route_operation` already uses, and the shared
/// [`PromptPolicy`] in `src/context.rs` does the counting: this type only turns
/// request data into that declaration, and adds no calculator of its own.
///
/// `None` is [`PromptPolicy::Legacy`], the v0 behavior: the prompt is handed
/// over unchecked.
#[derive(Debug)]
struct PromptDeclaration {
    limit: u64,
    envelope: PromptEnvelope,
}

const DEFAULT_SAMPLING_MAX_TOKENS: u64 = 2048;

impl PromptDeclaration {
    /// Parse the prompt options of a fresh execution request, before any
    /// operation runs. Absent options keep the legacy default, so an unchanged
    /// call behaves exactly as before.
    ///
    /// Unlike `route_operation`, which can report an unattested bound as an
    /// unverified figure, a dispatch boundary has only two outcomes: hold the
    /// limit or refuse the prompt. So a `token_limit` here must come with the
    /// attestation that makes the bound a basis, and a present but unusable
    /// option is a typed tool error rather than a silent revert to unchecked
    /// dispatch — that revert would be the downgrade this policy exists to
    /// prevent.
    fn parse(arguments: &Value) -> Result<Option<Self>, String> {
        let (limit, attested) = attested_limit(arguments)?;
        let mut envelope = prompt_envelope(arguments)?;
        match (limit, attested) {
            (None, _) => Ok(None),
            (Some(limit), false) => Err(format!(
                "`token_limit` {limit} needs `tokenizer_attestation` = {TOKENIZER_ATTESTATION}: \
                 no target tokenizer can cross JSON, so an unattested bound cannot carry a \
                 strict limit, and this server will not dispatch the prompt unchecked instead"
            )),
            (Some(limit), true) => {
                if arguments.get("reserved_output_tokens").is_none() {
                    envelope.reserved_output_tokens = DEFAULT_SAMPLING_MAX_TOKENS;
                }
                if envelope.reserved_output_tokens == 0 {
                    return Err(
                        "`reserved_output_tokens` must be positive for strict synthesis".into(),
                    );
                }
                Ok(Some(Self { limit, envelope }))
            }
        }
    }

    /// The shared policy these options declare: the byte bound, attested, with
    /// the host framing charged inside the same limit, and with this server's
    /// own schema instruction counted as part of the prompt.
    ///
    /// Projection is set here and nowhere else because this server is the only
    /// dispatcher that appends the instruction. Without it a host that sized its
    /// limit to the prompt it was handed would still be overrun by bytes only
    /// the transport adds; charging them in the host's envelope instead would
    /// ask it to pre-pay a string it cannot measure.
    fn policy(&self) -> PromptPolicy {
        // The same one-token-per-original-byte bound `route_operation` packs
        // with, so the attestation string names the condition for exactly this
        // basis and the bound is never re-declared here.
        let bytes_per_token = ConservativeBound::one_token_per_byte().bytes_per_token();
        PromptPolicy::strict(self.limit, StrictBasis::bound(bytes_per_token, true))
            .with_envelope(self.envelope)
            .with_schema_projection()
    }
}

/// The prompt options a caller may not re-declare on resume: the policy belongs
/// to the checkpoint that issued the handle, so the arguments can neither widen
/// nor downgrade it, and accepting them would only pretend otherwise.
const PROMPT_OPTIONS: [&str; 5] = [
    "token_limit",
    "stable_prefix_tokens",
    "tool_overhead_tokens",
    "reserved_output_tokens",
    "tokenizer_attestation",
];

/// Refuse a `resume_plan` call that tries to restate the prompt policy, before
/// the store is consulted, so the attempt costs no revision and leaves the
/// frontier usable.
///
/// Only the explicit resume tool needs this. A native retry replays the original
/// call's arguments because the protocol requires it, so refusing them there
/// would break every legitimate retry; they are not refused but simply never
/// read, because the retry path parses nothing but the session, the request state
/// and the responses. Either way the governing declaration is the one the
/// checkpoint carries, which a caller can neither widen nor downgrade.
fn reject_resume_prompt_options(arguments: &Value) -> Result<(), String> {
    let Some(present) = PROMPT_OPTIONS
        .iter()
        .find(|option| arguments.get(**option).is_some())
    else {
        return Ok(());
    };
    Err(format!(
        "`{present}` is an execute_plan synthesis prompt option; resume uses the prompt \
         policy persisted with the checkpoint, which resume can neither widen nor downgrade"
    ))
}

/// An absent token count is unset; a value that is present but not a
/// non-negative integer is a typed error, never a silent
/// revert to the legacy path or to zero.
fn optional_tokens(arguments: &Value, field: &str) -> Result<Option<u64>, String> {
    match arguments.get(field) {
        None => Ok(None),
        Some(value) => value.as_u64().map(Some).ok_or_else(|| {
            format!("`{field}` must be a non-negative integer token count, got {value}")
        }),
    }
}

fn attest_tokenizer(arguments: &Value) -> Result<bool, String> {
    match arguments.get("tokenizer_attestation") {
        None => Ok(false),
        Some(value @ Value::String(_)) if value.as_str() == Some(TOKENIZER_ATTESTATION) => Ok(true),
        Some(value) => Err(format!(
            "`tokenizer_attestation` must be {TOKENIZER_ATTESTATION} (the bound's condition \
             holds for the target tokenizer, with all normalization, markers and framing \
             inside the counted bytes and envelope), got {value}"
        )),
    }
}

/// Pack against a host-declared limit over the whole rendered request when one
/// is supplied. Over JSON no target tokenizer can cross the transport, so the
/// limit is carried by the byte bound; without an explicit attestation that the
/// bound's condition holds for the tokenizer behind it, the accounting is still
/// reported but the fit stays unverified rather than claimed.
fn strict_pack(
    routing: &Routing,
    context: &ResolvedContext,
) -> Result<Option<StrictPacket>, String> {
    let Some(limit) = routing.limit else {
        return Ok(None);
    };
    let limits = if routing.attested {
        Limits::conservative(limit)
    } else {
        Limits::unattested_bound(limit)
    };
    StrictPacket::pack(context, &routing.envelope, &limits, &Material::default())
        .map(Some)
        .map_err(|error| error.to_string())
}

/// What the returned token figures are, whether the limit holds, and whether
/// anyone attested the counting basis. The heuristic path never reports a
/// satisfied limit, and an unattested bound never claims one. `null` under
/// `total_request_tokens` means the total exceeds every expressible limit rather
/// than standing in for one.
fn token_accounting(
    packet: &ContextPacket,
    strict: Option<&StrictPacket>,
    attested: bool,
) -> Value {
    let mut accounting = json!({
        "basis": value_of(&packet.fit_basis),
        "verified": packet.verified,
        "attested": attested,
        "fit": value_of(&Fit::Unverified {
            limit: None,
            reason: UnverifiedReason::NoBasis,
        }),
        "limit": null,
        "render_tokens": null,
        "header_tokens": 0,
        "reserved_output_tokens": 0,
        "total_request_tokens": null,
        "render_token_bound": byte_bound(&packet.render()),
        "injected_token_estimate": packet.injected_tokens,
    });
    if let Some(packed) = strict {
        accounting["fit"] = value_of(&packed.fit());
        accounting["limit"] = json!(packed.limit());
        accounting["render_tokens"] = json!(packed.content_tokens());
        accounting["header_tokens"] = json!(packed.header_tokens());
        accounting["reserved_output_tokens"] = json!(packed.reserved_output_tokens());
        accounting["total_request_tokens"] = json!(packed.total_tokens());
    }
    accounting
}

fn value_of<T: Serialize>(value: &T) -> Value {
    serde_json::to_value(value).unwrap_or_else(|_| json!("unavailable"))
}

fn protocol_is_mrtr(version: &str) -> bool {
    version >= MRTR_PROTOCOL_VERSION
}

fn request_protocol(params: &Value) -> String {
    params
        .get("_meta")
        .and_then(|meta| {
            meta.get("protocolVersion")
                .or_else(|| meta.get("io.modelcontextprotocol/protocolVersion"))
        })
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| negotiated_protocol().lock().unwrap().clone())
}

fn input_required_result(pending: PendingSynthesis) -> Value {
    let mut input_requests = serde_json::Map::new();
    for request in pending.requests {
        let mut meta =
            json!({"qualityFloor": request.quality_floor, "qualityPolicy": request.quality_policy});
        if request.output_schema.is_some() {
            meta["outputSchema"] = value_of(&request.output_schema);
        }
        // The admitted bytes, exactly: under a projecting policy this is the
        // text admission counted, including the schema instruction; under a
        // non-projecting one it is the v0 message, instruction included, which
        // the host charged as its own framing.
        let prompt = request.sampling_prompt();
        let max_tokens = request
            .reserved_output_tokens
            .map_or(DEFAULT_SAMPLING_MAX_TOKENS, |reserved| {
                reserved.get().min(DEFAULT_SAMPLING_MAX_TOKENS)
            });
        input_requests.insert(
            request.operation_id,
            json!({
                "method": "sampling/createMessage",
                "params": {
                    "messages": [{
                        "role": "user",
                        "content": {"type": "text", "text": prompt}
                    }],
                    "modelPreferences": request.model_preferences,
                    "maxTokens": max_tokens,
                    "_meta": meta,
                }
            }),
        );
    }
    json!({
        "resultType": "input_required",
        "inputRequests": input_requests,
        "requestState": pending.request_state,
    })
}

fn pending_fallback(pending: PendingSynthesis) -> Value {
    json!({
        "status": "pending_synthesis",
        "requests": pending.requests,
        "request_state": pending.request_state,
        "instructions": "Complete every synthesis request, then call resume_plan with request_state and correlated results. Include the original session_id if one was supplied to execute_plan.",
    })
}

fn resume_native_sampling(
    request_state: &str,
    arguments: &Value,
    input_responses: &Value,
) -> Result<ToolDispatch, String> {
    // `arguments` is the original call replayed whole on a protocol retry, prompt
    // options included. Nothing here reads them — only the session, the state and
    // the responses — so a replay cannot widen the policy the checkpoint admitted
    // the pending frontier under. Refusing them instead would break every
    // legitimate retry.
    let constrained = match checkpoint_store() {
        Ok(Some(store)) => match store.status(&session_id(arguments), request_state) {
            Ok(CheckpointStatus::Pending(pending)) if pending.request_state == request_state => {
                pending
                    .requests
                    .into_iter()
                    .filter(|request| request.output_schema.is_some())
                    .map(|request| request.operation_id)
                    .collect()
            }
            // Resume returns its normal stale or interrupted error.
            Ok(_) => BTreeSet::new(),
            Err(error) => return Ok(ToolDispatch::CheckpointRejected(error)),
        },
        Ok(None) => schema_constrained_synthesis_ids(verified_state(request_state)?)
            .map_err(|error| error.to_string())?,
        Err(error) => return Ok(ToolDispatch::CheckpointRejected(error)),
    };
    let results = results_from_input_responses(input_responses, &constrained)?;
    resume_execution(request_state, arguments, results)
}

fn results_from_input_responses(
    input_responses: &Value,
    constrained: &BTreeSet<String>,
) -> Result<Vec<SynthesisResult>, String> {
    let responses = input_responses
        .as_object()
        .ok_or_else(|| "inputResponses must be an object keyed by operation_id".to_string())?;
    responses
        .iter()
        .map(|(operation_id, response)| {
            let cost = response
                .get("_meta")
                .and_then(|meta| meta.get("cost"))
                .cloned()
                .map(serde_json::from_value)
                .transpose()
                .map_err(|error| format!("invalid cost telemetry for '{operation_id}': {error}"))?
                .unwrap_or_default();
            Ok(SynthesisResult {
                operation_id: operation_id.clone(),
                output: if constrained.contains(operation_id) {
                    native_json_output(operation_id, response)?
                } else {
                    response.clone()
                },
                cost,
                raw_confidence: response
                    .get("_meta")
                    .and_then(|meta| meta.get("confidence"))
                    .and_then(Value::as_f64),
                observed_success: response
                    .get("_meta")
                    .and_then(|meta| meta.get("observedSuccess"))
                    .and_then(Value::as_bool),
                model_id: response
                    .get("model")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            })
        })
        .collect()
}

fn native_json_output(operation_id: &str, response: &Value) -> Result<Value, String> {
    let block = match &response["content"] {
        Value::Array(blocks) if blocks.len() == 1 => &blocks[0],
        content => content,
    };
    let text = block["text"]
        .as_str()
        .filter(|_| block["type"] == "text")
        .ok_or_else(|| {
            format!("invalid synthesis output for '{operation_id}': expected one text block")
        })?;
    serde_json::from_str(text)
        .map_err(|error| format!("invalid synthesis output for '{operation_id}': {error}"))
}

fn wrap_complete_tool_result(structured: Value) -> Value {
    json!({
        "content": [{ "type": "text", "text": structured.to_string() }],
        "structuredContent": structured,
        "isError": false
    })
}

/// Handle one JSON-RPC request. Returns the response, or None for a
/// notification (a request without an id).
pub fn handle_request(request: &Value) -> Option<Value> {
    // Notifications carry no id and get no response.
    let id = request.get("id").cloned()?;
    let method = request.get("method").and_then(Value::as_str).unwrap_or("");

    let result: Result<Value, (i64, String)> = match method {
        "initialize" => {
            let requested = request
                .get("params")
                .and_then(|params| params.get("protocolVersion"))
                .and_then(Value::as_str)
                .unwrap_or(LEGACY_PROTOCOL_VERSION);
            let selected = if protocol_is_mrtr(requested) {
                MRTR_PROTOCOL_VERSION
            } else {
                LEGACY_PROTOCOL_VERSION
            };
            *negotiated_protocol().lock().unwrap() = selected.to_string();
            Ok(json!({
                "protocolVersion": selected,
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "compute-offload", "version": env!("CARGO_PKG_VERSION") }
            }))
        }
        "tools/list" => Ok(tool_definitions()),
        "tools/call" => {
            let params = request.get("params").cloned().unwrap_or(Value::Null);
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let arguments = params.get("arguments").cloned().unwrap_or(json!({}));
            let dispatch = if name == "execute_plan"
                && params.get("requestState").and_then(Value::as_str).is_some()
            {
                (|| -> Result<ToolDispatch, String> {
                    let request_state = params["requestState"].as_str().unwrap();
                    let input_responses = params
                        .get("inputResponses")
                        .ok_or_else(|| "missing inputResponses".to_string())?;
                    resume_native_sampling(request_state, &arguments, input_responses)
                })()
            } else {
                call_tool(name, &arguments)
            };
            Ok(dispatch_tool_response(dispatch, &params))
        }
        other => Err((-32601, format!("method not found: {other}"))),
    };

    Some(match result {
        Ok(value) => json!({ "jsonrpc": "2.0", "id": id, "result": value }),
        Err((code, message)) => {
            json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
        }
    })
}

fn dispatch_tool_response(dispatch: Result<ToolDispatch, String>, params: &Value) -> Value {
    match dispatch {
        Ok(ToolDispatch::Complete(structured)) => wrap_complete_tool_result(structured),
        Ok(ToolDispatch::Pending(pending)) if protocol_is_mrtr(&request_protocol(params)) => {
            input_required_result(pending)
        }
        Ok(ToolDispatch::Pending(pending)) => wrap_complete_tool_result(pending_fallback(pending)),
        Ok(ToolDispatch::Failed(failure)) => {
            let structured = serde_json::to_value(failure).expect("execution failure serializes");
            json!({
                "content": [{ "type": "text", "text": structured.to_string() }],
                "structuredContent": structured,
                "isError": true
            })
        }
        Ok(ToolDispatch::CheckpointRejected(error)) => json!({
            "content": [{ "type": "text", "text": error.to_string() }],
            "structuredContent": { "error": error },
            "isError": true
        }),
        Ok(ToolDispatch::ResumeRejected(error)) => json!({
            "content": [{ "type": "text", "text": error.to_string() }],
            "structuredContent": { "error": error },
            "isError": true
        }),
        Ok(ToolDispatch::PreparationRejected(error)) => json!({
            "content": [{ "type": "text", "text": error.to_string() }],
            "structuredContent": { "status": "error", "error": error },
            "isError": true
        }),
        // A tool-level failure is a successful call with isError set.
        Err(message) => json!({
            "content": [{ "type": "text", "text": message }],
            "isError": true
        }),
    }
}

fn main() -> io::Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = stdout.lock();
    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let request: Value = match serde_json::from_str(&line) {
            Ok(value) => value,
            Err(_) => continue,
        };
        if let Some(response) = handle_request(&request) {
            writeln!(out, "{response}")?;
            out.flush()?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(id: i64, name: &str, arguments: Value) -> Value {
        let request = json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": { "name": name, "arguments": arguments }
        });
        handle_request(&request).unwrap()
    }

    #[test]
    fn initialize_and_list_expose_all_tools() {
        let init = handle_request(&json!({"jsonrpc":"2.0","id":1,"method":"initialize"})).unwrap();
        assert_eq!(init["result"]["serverInfo"]["name"], "compute-offload");

        let list = handle_request(&json!({"jsonrpc":"2.0","id":2,"method":"tools/list"})).unwrap();
        let names: Vec<&str> = list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            [
                "plan",
                "decompose_and_plan",
                "execute_plan",
                "resume_plan",
                "ledger_totals",
                "route_operation",
                "route_ledger",
                "validate_plan_v1",
                "offload",
                "offload_resume",
                "structured_problem_profile",
                "prepare_structured_problem"
            ]
        );
        let ledger = list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == "ledger_totals")
            .unwrap();
        assert!(ledger["inputSchema"]["properties"]["session_id"].is_object());
        assert!(ledger["inputSchema"].get("required").is_none());
        let profile = list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == "structured_problem_profile")
            .unwrap();
        assert_eq!(profile["inputSchema"]["additionalProperties"], false);
        let prepare = list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == "prepare_structured_problem")
            .unwrap();
        assert_eq!(prepare["inputSchema"]["required"], json!(["problem"]));
        assert!(prepare["inputSchema"]["$defs"]["StructuredProblem"].is_object());
        assert_eq!(prepare["inputSchema"]["additionalProperties"], false);
    }

    #[test]
    fn structured_problem_profile_rejects_extra_arguments() {
        let response = call(
            3,
            "structured_problem_profile",
            json!({"worker": "/bin/sh"}),
        );
        assert_eq!(response["result"]["isError"], true);
        assert!(response["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("takes no arguments"));
    }

    #[test]
    fn prepare_structured_problem_reports_unsupported_version_before_unknown_fields() {
        let response = call(
            4,
            "prepare_structured_problem",
            json!({"problem": {"version": 2, "future_field": true}}),
        );
        assert_eq!(response["result"]["isError"], true);
        assert_eq!(
            response["result"]["structuredContent"],
            json!({
                "status": "error",
                "error": {"code": "unsupported_version", "detail": 2}
            })
        );
    }

    #[test]
    fn bounded_session_retention_preserves_the_current_entry() {
        let mut records = BTreeMap::new();
        for index in 0..=MAX_SESSION_RECORDS {
            records.insert(
                format!("session-{index}"),
                SessionRecord {
                    value: index,
                    last_used: index as u64,
                },
            );
        }
        prune_sessions(&mut records, "session-0");
        assert_eq!(records.len(), MAX_SESSION_RECORDS);
        assert!(records.contains_key("session-0"));
    }

    #[test]
    fn malformed_snapshot_is_a_tool_error() {
        let response = call(
            9,
            "execute_plan",
            json!({
                "operations": [{"operation_id": "filter", "kind": "predicate_filter"}],
                "snapshot": {"not": "a graph snapshot"}
            }),
        );
        assert_eq!(response["result"]["isError"], true);
        assert!(response["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("invalid 'snapshot'"));
    }

    #[test]
    fn completed_runs_accumulate_within_a_session() {
        let arguments = json!({
            "session_id": "accumulation-session",
            "operations": [{
                "operation_id": "derive",
                "kind": "datalog_derivation",
                "input_key": {"edges": [["a", "b"]]}
            }]
        });
        assert_eq!(
            call(10, "execute_plan", arguments.clone())["result"]["isError"],
            false
        );
        let first = call(
            11,
            "ledger_totals",
            json!({"session_id": "accumulation-session"}),
        );
        assert_eq!(
            call(12, "execute_plan", arguments)["result"]["isError"],
            false
        );
        let second = call(
            13,
            "ledger_totals",
            json!({"session_id": "accumulation-session"}),
        );
        assert_eq!(
            second["result"]["structuredContent"]["baseline_prompt_tokens"]
                .as_f64()
                .unwrap(),
            first["result"]["structuredContent"]["baseline_prompt_tokens"]
                .as_f64()
                .unwrap()
                * 2.0
        );
    }

    #[test]
    fn route_operation_compacts_by_default_expands_on_full_and_taps_the_ledger() {
        // A bucket-1 fixture whose transitive closure (820 pairs) overflows the
        // 800-token injection budget.
        let edges: Vec<Value> = (0..40)
            .map(|i| json!([format!("n{i}"), format!("n{}", i + 1)]))
            .collect();
        let args = json!({
            "operations": [{
                "operation_id": "reach",
                "kind": "datalog_derivation",
                "input_key": { "edges": edges }
            }],
            "caller_surface": "test"
        });

        // Default: compact, capped, truncated with the full count still reported.
        let compact = call(20, "route_operation", args.clone());
        let sc = &compact["result"]["structuredContent"];
        assert_eq!(compact["result"]["isError"], false);
        assert!(sc["injected_token_estimate"].as_u64().unwrap() <= 800);
        assert!(sc["truncated"].as_bool().unwrap());
        assert_eq!(sc["total_available"].as_u64().unwrap(), 820);
        assert!(sc["receipt_digest"]
            .as_str()
            .unwrap()
            .starts_with("sha256:"));
        assert!(!sc["receipt_digest"]
            .as_str()
            .unwrap()
            .starts_with("sha256:sha256:"));
        assert!(!sc["residual_instruction"].as_str().unwrap().is_empty());
        assert_eq!(sc["token_accounting"]["verified"], false);
        assert_eq!(sc["token_accounting"]["basis"]["basis"], "heuristic");
        assert_eq!(sc["token_accounting"]["fit"]["fit"], "unverified");
        assert!(sc["token_accounting"]["limit"].is_null());
        assert!(
            sc["token_accounting"]["render_token_bound"]
                .as_u64()
                .unwrap()
                > sc["injected_token_estimate"].as_u64().unwrap(),
            "the sound bound exceeds the raw-line estimate it replaces"
        );

        // detail: full returns the complete set with no truncation.
        let mut full_args = args.clone();
        full_args["detail"] = json!("full");
        let full = call(21, "route_operation", full_args);
        let sf = &full["result"]["structuredContent"];
        assert!(!sf["truncated"].as_bool().unwrap());
        assert!(
            sf["injected_token_estimate"].as_u64().unwrap()
                > sc["injected_token_estimate"].as_u64().unwrap()
        );

        // W4: the ledger tapped both calls with every field populated.
        let ledger = call(22, "route_ledger", json!({}));
        let entries = ledger["result"]["structuredContent"]["entries"]
            .as_array()
            .unwrap();
        assert!(entries.len() >= 2);
        let row = &entries[0];
        assert!(row["operation_kinds"]
            .as_array()
            .unwrap()
            .contains(&json!("datalog_derivation")));
        assert!(row["cpu_ms"].is_number());
        assert!(row["injected_tokens"].is_number());
        assert!(row["receipt_digest"]
            .as_str()
            .unwrap()
            .starts_with("sha256:"));
        assert!(!row["receipt_digest"]
            .as_str()
            .unwrap()
            .starts_with("sha256:sha256:"));
        assert_eq!(row["caller_surface"], "test");
    }

    /// A four-edge chain, small enough that its bounded prompt fits an ample
    /// limit and large enough that omissions are observable.
    fn routing_fixture() -> Value {
        let edges: Vec<Value> = (0..4)
            .map(|i| json!([format!("m{i}"), format!("m{}", i + 1)]))
            .collect();
        json!({
            "operations": [{
                "operation_id": "reach",
                "kind": "datalog_derivation",
                "input_key": { "edges": edges }
            }],
            "caller_surface": "test"
        })
    }

    /// CO-CTX-02 over MCP: a host-supplied `token_limit` packs the whole rendered
    /// request and returns the exact counted bytes, but verifies the limit only
    /// under an explicit host attestation of the bound's condition.
    #[test]
    fn route_operation_token_limit_verifies_only_under_attestation() {
        let mut args = routing_fixture();
        args["token_limit"] = json!(4000);
        args["stable_prefix_tokens"] = json!(300);
        args["tool_overhead_tokens"] = json!(50);
        args["reserved_output_tokens"] = json!(200);
        args["tokenizer_attestation"] = json!(TOKENIZER_ATTESTATION);
        let attested = call(30, "route_operation", args.clone());
        let sc = &attested["result"]["structuredContent"];
        assert_eq!(attested["result"]["isError"], false);
        let accounting = &sc["token_accounting"];
        assert_eq!(accounting["basis"]["basis"], "conservative");
        assert_eq!(accounting["basis"]["bytes_per_token"], 1);
        assert_eq!(accounting["attested"], true);
        assert_eq!(accounting["verified"], true);
        assert_eq!(accounting["fit"]["fit"], "verified");
        assert_eq!(accounting["fit"]["limit"], 4000);
        assert_eq!(accounting["header_tokens"], 350);
        assert_eq!(accounting["reserved_output_tokens"], 200);
        assert_eq!(
            accounting["total_request_tokens"],
            accounting["render_tokens"].as_u64().unwrap() + 550,
            "the header and reserved output are inside the limit"
        );
        assert_eq!(sc["truncated"], false);

        // The audited bytes are returned, not raw lines plus separate text.
        let prompt = sc["rendered_prompt"]
            .as_str()
            .expect("the counted prompt is exposed");
        assert!(prompt.contains("[exact_computation]"), "{prompt}");
        assert_eq!(
            accounting["render_tokens"].as_u64().unwrap(),
            u64::try_from(prompt.len()).unwrap() + 1,
            "render_tokens is the bound over the exact bytes returned"
        );
        assert!(
            prompt.len() > sc["facts"].as_str().unwrap().len(),
            "the counted prompt carries more than the raw fact lines"
        );

        // Without attestation the same accounting is reported against the same
        // requested limit, and fit stays unverified instead of claiming it.
        let mut unattested = args.clone();
        unattested
            .as_object_mut()
            .unwrap()
            .remove("tokenizer_attestation");
        let unsure = call(31, "route_operation", unattested);
        let uc = &unsure["result"]["structuredContent"]["token_accounting"];
        assert_eq!(uc["attested"], false);
        assert_eq!(uc["verified"], false);
        assert_eq!(uc["basis"]["basis"], "conservative");
        assert_eq!(uc["fit"]["fit"], "unverified");
        assert_eq!(uc["fit"]["reason"]["reason"], "unattested_bound");
        assert_eq!(uc["fit"]["reason"]["bytes_per_token"], 1);
        assert_eq!(uc["limit"], 4000, "the requested limit is still named");
        assert_eq!(uc["render_tokens"], accounting["render_tokens"]);
        assert_eq!(
            unsure["result"]["structuredContent"]["rendered_prompt"],
            json!(prompt)
        );
        assert_eq!(
            unsure["result"]["structuredContent"]["total_available"], sc["total_available"],
            "nothing is trimmed to chase a limit that was never in play"
        );
        assert_eq!(unsure["result"]["structuredContent"]["truncated"], false);
    }

    /// An attested limit the material cannot meet is an explicit outcome, not a
    /// quiet trim: every omission keeps a handle and the shortfall is reported.
    #[test]
    fn route_operation_reports_needs_more_budget_with_handles() {
        let mut args = routing_fixture();
        args["token_limit"] = json!(1);
        args["tokenizer_attestation"] = json!(TOKENIZER_ATTESTATION);
        let squeezed = call(32, "route_operation", args);
        let sc = &squeezed["result"]["structuredContent"];
        let accounting = &sc["token_accounting"];
        assert_eq!(accounting["fit"]["fit"], "needs_more_budget");
        assert_eq!(accounting["fit"]["limit"], 1);
        assert!(accounting["fit"]["shortfall"].as_u64().unwrap() >= 1);
        assert_eq!(accounting["verified"], false);
        assert_eq!(sc["truncated"], true);
        let omissions = sc["omissions"].as_array().unwrap();
        assert_eq!(
            omissions.len(),
            sc["total_available"].as_u64().unwrap() as usize,
            "every omitted fact keeps its handle"
        );
        for omission in omissions {
            assert_eq!(omission["producer"], "reach");
        }
    }

    /// Present but unusable options are typed errors, not silent reverts to the
    /// legacy heuristic path or to a zero framing. Parsing happens before the
    /// operations execute, so no exact work is spent on a bad request.
    #[test]
    fn route_operation_rejects_invalid_routing_options_before_dispatch() {
        let args = routing_fixture();
        let invalid = [
            ("token_limit", Value::Null),
            ("token_limit", json!(-1)),
            ("token_limit", json!("4000")),
            ("token_limit", json!(1.5)),
            ("stable_prefix_tokens", Value::Null),
            ("stable_prefix_tokens", json!(-5)),
            ("tool_overhead_tokens", json!(1.5)),
            ("reserved_output_tokens", json!([4000])),
            ("tokenizer_attestation", Value::Null),
            ("tokenizer_attestation", json!("all_providers_fit")),
            ("tokenizer_attestation", json!(true)),
        ];
        for (field, value) in invalid {
            let mut bad = args.clone();
            bad[field] = value.clone();
            let error =
                Routing::parse(&bad).expect_err(&format!("{field}={value} must be refused"));
            assert!(error.contains(field), "{error} names {field}");
            let response = call(33, "route_operation", bad);
            assert_eq!(response["result"]["isError"], true, "{field}={value}");
            assert!(response["result"]["structuredContent"].is_null());
        }

        // An attestation with no limit attests a bound nobody asked to check.
        let mut orphan = args.clone();
        orphan["tokenizer_attestation"] = json!(TOKENIZER_ATTESTATION);
        let error = Routing::parse(&orphan).expect_err("attestation requires a limit");
        assert!(error.contains("token_limit"), "{error}");

        // Only absent options select the legacy path.
        let legacy = Routing::parse(&args).expect("no options is the legacy path");
        assert_eq!(legacy.limit, None);
        assert!(!legacy.attested);
        assert_eq!(legacy.envelope, PromptEnvelope::default());
    }

    /// CO-CTX-02 over MCP: the token options are the whole prompt policy a JSON
    /// caller can declare, and they become the shared strict bound policy
    /// itself — the server adds no calculator, and no host closure crosses JSON.
    #[test]
    fn execute_plan_token_options_become_the_shared_strict_policy() {
        use compute_offload::context::{Admission, AdmissionRefusal, PackBasis, TokenCounters};
        use std::num::NonZeroU32;

        let mut arguments = json!({
            "token_limit": 60,
            "stable_prefix_tokens": 8,
            "tool_overhead_tokens": 2,
            "reserved_output_tokens": 10,
            "tokenizer_attestation": TOKENIZER_ATTESTATION
        });
        let policy = PromptDeclaration::parse(&arguments)
            .expect("a complete declaration")
            .expect("a policy, not legacy")
            .policy();
        assert_eq!(
            policy,
            PromptPolicy::strict(60, StrictBasis::bound(NonZeroU32::MIN, true))
                .with_envelope(PromptEnvelope {
                    stable_prefix_tokens: 8,
                    tool_overhead_tokens: 2,
                    reserved_output_tokens: 10
                })
                .with_schema_projection(),
            "the declaration is the shared policy, on the attested byte bound, projecting \
             this server's schema instruction into the counted prompt"
        );
        assert!(
            policy.projects_schema(),
            "a strict MCP declaration always projects, so the counted prompt is the \
             message the transport sends"
        );

        // The bound counts the prompt bytes and the declared framing is charged
        // inside the same limit, so a prompt that fits alone can still be too
        // big for the request.
        let prompt = "x".repeat(20);
        assert_eq!(
            policy.admit(&TokenCounters::new(), &prompt),
            Admission::Fitted {
                tokens: 21,
                limit: 60,
                basis: PackBasis::Conservative {
                    bytes_per_token: NonZeroU32::MIN
                }
            }
        );
        arguments["token_limit"] = json!(25);
        let tight = PromptDeclaration::parse(&arguments)
            .expect("still a declaration")
            .expect("a policy")
            .policy();
        assert_eq!(
            tight.admit(&TokenCounters::new(), &prompt),
            Admission::Refused(AdmissionRefusal::NeedsMoreBudget {
                limit: 25,
                shortfall: 16
            }),
            "21 prompt tokens plus 20 framing tokens against a limit of 25"
        );
    }

    #[test]
    fn strict_synthesis_reserves_the_native_ceiling_when_output_is_omitted() {
        let arguments = json!({
            "token_limit": 4096,
            "tokenizer_attestation": TOKENIZER_ATTESTATION,
        });
        let declaration = PromptDeclaration::parse(&arguments).unwrap().unwrap();
        assert_eq!(declaration.envelope.reserved_output_tokens, 2048);
    }

    /// Present but unusable prompt options are refused by the parser, before the
    /// operations are even read, rather than reverting to unchecked dispatch.
    #[test]
    fn execute_plan_rejects_unusable_prompt_options_before_execution() {
        let invalid = [
            ("token_limit", json!(null)),
            ("token_limit", json!(-1)),
            ("token_limit", json!("4000")),
            ("token_limit", json!(1.5)),
            ("stable_prefix_tokens", json!(null)),
            ("stable_prefix_tokens", json!(-5)),
            ("tool_overhead_tokens", json!(1.5)),
            ("reserved_output_tokens", json!(0)),
            ("reserved_output_tokens", json!([4000])),
            ("tokenizer_attestation", json!(null)),
            ("tokenizer_attestation", json!("all_providers_fit")),
            ("tokenizer_attestation", json!(true)),
        ];
        for (field, value) in invalid {
            let mut arguments = json!({});
            for (key, option) in json!({
                "token_limit": 4000,
                "stable_prefix_tokens": 300,
                "tool_overhead_tokens": 50,
                "reserved_output_tokens": 200,
                "tokenizer_attestation": TOKENIZER_ATTESTATION
            })
            .as_object()
            .unwrap()
            {
                arguments[key] = option.clone();
            }
            arguments[field] = value.clone();
            let error = PromptDeclaration::parse(&arguments)
                .err()
                .unwrap_or_else(|| panic!("{field}={value} must be refused"));
            assert!(error.contains(field), "{error} names {field}");
        }

        // An attestation with no limit attests a bound nobody asked to check.
        let orphan = json!({"tokenizer_attestation": TOKENIZER_ATTESTATION});
        let error = PromptDeclaration::parse(&orphan).expect_err("attestation requires a limit");
        assert!(error.contains("token_limit"), "{error}");

        // A limit with no attestation cannot carry a strict limit over JSON.
        let unattested = json!({"token_limit": 4000});
        let error = PromptDeclaration::parse(&unattested).expect_err("a limit needs attestation");
        assert!(error.contains("tokenizer_attestation"), "{error}");
        assert!(error.contains("unchecked"), "{error} says why not a revert");

        // Only absent options select the legacy default, off the wire entirely.
        assert!(PromptDeclaration::parse(&json!({ "detail": "full" }))
            .expect("absent options parse")
            .is_none());
        assert!(PromptPolicy::default().is_legacy());
    }

    /// A resume call may not redeclare the prompt policy: the checkpoint's own
    /// policy governs every later frontier, so the options are refused before
    /// the store is consulted and the handle stays usable.
    #[test]
    fn resume_arguments_cannot_replace_the_checkpointed_prompt_policy() {
        for option in PROMPT_OPTIONS {
            let mut arguments = json!({"request_state": "offload-checkpoint:1:run:0"});
            arguments[option] = json!(1);
            let error = reject_resume_prompt_options(&arguments)
                .expect_err(&format!("{option} is refused"));
            assert!(error.contains(option), "{error} names {option}");
            assert!(
                error.contains("checkpoint"),
                "{error} points at the policy's owner"
            );
            assert!(error.contains("widen"), "{error} rules out a downgrade too");
        }
        assert!(reject_resume_prompt_options(&json!({
            "request_state": "offload-checkpoint:1:run:0",
            "session_id": "same-session",
            "results": []
        }))
        .is_ok());
    }

    /// A native retry replays the original call's arguments, prompt options
    /// included, because the protocol asks it to. Those options must neither be
    /// refused — which would break every legitimate retry — nor honoured, which
    /// would let a retry widen the limit the run started under.
    #[test]
    fn a_native_retry_that_replays_prompt_options_proceeds_under_the_original_limit() {
        let schema = json!({"type": "boolean"});
        let first = "Is the graph connected?";
        let instruction =
            "\n\nReturn one JSON value matching this schema in a single text block without Markdown fences.\n";
        // The conservative bound includes one possible boundary token plus the
        // output token reserved for the Boolean response.
        let limit = (first.len() + instruction.len() + schema.to_string().len()) as u64 + 2;
        let mut arguments = json!({
            "session_id": "replay-session",
            "operations": [
                {"operation_id": "boolean", "kind": "neural_synthesis",
                 "input_key": first,
                 "interpretation": {"synthesis_output_schema": schema}},
                {"operation_id": "review", "kind": "neural_synthesis",
                 "dependencies": ["boolean"],
                 "input_key": {"answer": {"$from": "boolean", "path": ""},
                               "padding": "z".repeat(600)}}
            ]
        });
        arguments["token_limit"] = json!(limit);
        arguments["tokenizer_attestation"] = json!(TOKENIZER_ATTESTATION);
        arguments["reserved_output_tokens"] = json!(1);
        let opened = handle_request(&json!({
            "jsonrpc": "2.0", "id": 60, "method": "tools/call",
            "params": {
                "name": "execute_plan",
                "_meta": {"protocolVersion": MRTR_PROTOCOL_VERSION},
                "arguments": arguments
            }
        }))
        .expect("an execution gets a response");
        // The tool call itself pends; the projection is what admission counted.
        let opened = opened["result"].clone();
        assert_eq!(opened["resultType"], "input_required", "{opened}");
        assert_eq!(opened["inputRequests"]["boolean"]["params"]["maxTokens"], 1);

        // The retry replays the same arguments, widened in hope.
        arguments["token_limit"] = json!(100_000);
        let retried = handle_request(&json!({
            "jsonrpc": "2.0", "id": 61, "method": "tools/call",
            "params": {
                "name": "execute_plan",
                "_meta": {"protocolVersion": MRTR_PROTOCOL_VERSION},
                "arguments": arguments,
                "requestState": opened["requestState"],
                "inputResponses": {"boolean": {
                    "role": "assistant", "model": "fixture",
                    "content": {"type": "text", "text": "true"}
                }}
            }
        }))
        .expect("a retry gets a response");
        let retried = &retried["result"];
        assert_eq!(
            retried["structuredContent"]["error"]["error"], "prompt_refused",
            "{retried} the original limit still governs the next frontier"
        );
        assert_eq!(
            retried["structuredContent"]["error"]["detail"]["refusal"]["limit"], limit,
            "{retried} the replayed 100_000 was ignored, not honoured"
        );
        assert_eq!(
            retried["structuredContent"]["error"]["detail"]["operation_id"],
            "review"
        );
    }

    /// The instruction lives in the library, so the wire wording is pinned from
    /// out here: `sampling_prompt` is the admitted prompt plus exactly the text v0
    /// has always appended, and a schema-free request is left alone.
    #[test]
    fn the_sampling_message_carries_exactly_the_v0_instruction() {
        use compute_offload::resumable::SynthesisRequest;

        let schema = json!({"type": "boolean"});
        // The library owns this type and may add fields, so a host reads it off
        // the wire rather than spelling it out.
        let request: SynthesisRequest = serde_json::from_value(json!({
            "operation_id": "boolean",
            "prompt": "Is the graph connected?",
            "quality_floor": 0.0,
            "model_preferences": {},
            "output_schema": schema,
        }))
        .expect("a wire request deserializes");
        assert_eq!(
            request.sampling_prompt(),
            format!(
                "Is the graph connected?\n\nReturn one JSON value matching this schema in a single text block without Markdown fences.\n{schema}"
            ),
            "the byte-for-byte v0 message, so no legacy client sees a change"
        );
        // The serialized request keeps the bare prompt: projection changes what is
        // counted and sampled, never the reply contract or the fallback string.
        let wire = serde_json::to_value(&request).expect("a request serializes");
        assert_eq!(wire["prompt"], "Is the graph connected?");
        assert_eq!(wire["output_schema"], schema);

        let mut plain = request;
        plain.output_schema = None;
        assert_eq!(plain.sampling_prompt(), plain.prompt);
    }

    /// Projection is counted once, as prompt rather than as framing, and a
    /// non-projecting policy still refuses the longer message a projecting run
    /// would have handed the host.
    #[test]
    fn projection_counts_the_instruction_once_and_leaves_legacy_wire_keys_alone() {
        use compute_offload::context::{
            Admission, AdmissionRefusal, PackBasis, PromptPolicy, StrictBasis, TokenCounters,
        };
        use std::num::NonZeroU32;

        let schema = json!({"type": "boolean"});
        let prompt = "Is the graph connected?";
        // Spelled out rather than borrowed, because the formatter is crate-internal:
        // this pins the wire wording the server appends, so a change to it has to
        // be a deliberate one made in both places.
        let instruction =
            "\n\nReturn one JSON value matching this schema in a single text block without Markdown fences.\n";
        let projected = format!("{prompt}{instruction}{schema}");
        assert_eq!(
            instruction.len() + schema.to_string().len(),
            projected.len() - prompt.len(),
            "the counted extra is exactly the instruction plus the canonical schema"
        );

        let bare = PromptPolicy::strict(64, StrictBasis::bound(NonZeroU32::MIN, true));
        // Room for the projected message and nothing spare: the instruction is
        // inside the counted prompt, charged exactly once.
        let projecting = PromptPolicy::strict(
            byte_bound(&projected),
            StrictBasis::bound(NonZeroU32::MIN, true),
        )
        .with_schema_projection();
        assert_eq!(
            bare.admit(&TokenCounters::new(), prompt),
            Admission::Fitted {
                tokens: byte_bound(prompt),
                limit: 64,
                basis: PackBasis::Conservative {
                    bytes_per_token: NonZeroU32::MIN
                }
            }
        );
        assert_eq!(
            projecting.admit(&TokenCounters::new(), &projected),
            Admission::Fitted {
                tokens: byte_bound(&projected),
                limit: byte_bound(&projected),
                basis: PackBasis::Conservative {
                    bytes_per_token: NonZeroU32::MIN
                }
            },
            "the projected message fits a limit set for it, charged once"
        );
        assert!(
            matches!(
                bare.clone()
                    .with_schema_projection()
                    .admit(&TokenCounters::new(), &projected),
                Admission::Refused(AdmissionRefusal::NeedsMoreBudget { limit: 64, .. })
            ),
            "a limit sized to the bare prompt no longer admits the message the \
             transport sends"
        );
        assert!(
            !bare.clone().projects_schema(),
            "an unbuilt policy never projects"
        );
        assert!(!PromptPolicy::default().projects_schema());
        assert!(
            PromptPolicy::Legacy.with_schema_projection().is_legacy(),
            "legacy checks nothing, so there is nothing to project into it"
        );

        // False is the omitted encoding, so a non-projecting strict policy writes
        // the key set it always did — envelope included, as it has been since the
        // policy was introduced — and an old checkpoint still decodes.
        assert_eq!(
            serde_json::to_value(&bare).expect("serializes"),
            json!({
                "policy": "strict",
                "limit": 64,
                "basis": {"basis": "bound", "bytes_per_token": 1, "attested": true},
                "envelope": {
                    "stable_prefix_tokens": 0,
                    "tool_overhead_tokens": 0,
                    "reserved_output_tokens": 0
                }
            })
        );
        let tightened = PromptPolicy::strict(64, StrictBasis::bound(NonZeroU32::MIN, true))
            .with_schema_projection();
        assert_eq!(
            serde_json::to_value(&tightened).expect("serializes")["schema_projection"],
            json!(true)
        );
        // A checkpoint written before projection existed — same keys, no
        // `schema_projection` — still decodes, to a policy that never projects.
        let restored: PromptPolicy = serde_json::from_value(json!({
            "policy": "strict",
            "limit": 64,
            "basis": {"basis": "bound", "bytes_per_token": 1, "attested": true},
            "envelope": {
                "stable_prefix_tokens": 0,
                "tool_overhead_tokens": 0,
                "reserved_output_tokens": 0
            }
        }))
        .expect("a pre-projection checkpoint decodes");
        assert_eq!(restored, bare, "absent projection is the old behavior");
        assert!(!restored.projects_schema());
    }

    /// `with_envelope` and projection are independent declarations: charging the
    /// host's framing must never drop the projection the dispatcher declared.
    #[test]
    fn an_envelope_declaration_keeps_the_projection() {
        use compute_offload::context::{PromptPolicy, StrictBasis};
        use std::num::NonZeroU32;

        let policy = PromptPolicy::strict(100, StrictBasis::bound(NonZeroU32::MIN, true))
            .with_schema_projection()
            .with_envelope(PromptEnvelope {
                stable_prefix_tokens: 10,
                tool_overhead_tokens: 20,
                reserved_output_tokens: 30,
            });
        assert!(
            policy.projects_schema(),
            "declaration order must not matter"
        );
        assert_eq!(
            policy,
            PromptPolicy::strict(100, StrictBasis::bound(NonZeroU32::MIN, true))
                .with_envelope(PromptEnvelope {
                    stable_prefix_tokens: 10,
                    tool_overhead_tokens: 20,
                    reserved_output_tokens: 30
                })
                .with_schema_projection()
        );
    }

    /// The advertised surface has to match what the parser accepts, so a client
    /// generator sees the prompt options on `execute_plan` and their absence on
    /// `resume_plan`, plus the framing condition the caller owns.
    #[test]
    fn execute_plan_advertises_prompt_options_and_resume_does_not() {
        let list = handle_request(&json!({"jsonrpc": "2.0", "id": 9, "method": "tools/list"}))
            .expect("tools/list responds");
        let tools = list["result"]["tools"].as_array().unwrap();
        let tool = |name: &str| {
            tools
                .iter()
                .find(|tool| tool["name"] == name)
                .expect("the tool is listed")
                .clone()
        };
        let execute = tool("execute_plan");
        for option in [
            "token_limit",
            "stable_prefix_tokens",
            "tool_overhead_tokens",
            "reserved_output_tokens",
            "tokenizer_attestation",
        ] {
            assert!(
                execute["inputSchema"]["properties"][option].is_object(),
                "{option} is advertised"
            );
        }
        assert_eq!(
            execute["inputSchema"]["properties"]["tokenizer_attestation"]["enum"],
            json!([TOKENIZER_ATTESTATION]),
            "the same attestation value route_operation requires"
        );
        let description = execute["description"].as_str().unwrap();
        assert!(
            description.contains("must account for other provider framing"),
            "{description} discloses the host framing condition"
        );
        assert!(
            description.contains("counts the server's schema instruction once"),
            "{description} says where the server's own instruction is counted"
        );
        assert!(
            description.contains("Native sampling asks for at most this amount")
                && description
                    .contains("fallback clients receive the reservation and must enforce it"),
            "{description} distinguishes the native and fallback ceilings"
        );
        assert!(
            description.contains("native retries ignore replayed options"),
            "{description} tells a retry its options will not apply"
        );
        assert!(
            description.contains("including for fallback clients"),
            "{description} discloses the conservative pre-native admission"
        );
        assert!(
            description.contains("before a budget hold or dispatch"),
            "{description} states where a refusal lands"
        );

        let resume = tool("resume_plan");
        assert!(
            resume["inputSchema"]["properties"]
                .get("token_limit")
                .is_none(),
            "resume does not offer a policy it will not apply"
        );
        assert!(
            resume["description"]
                .as_str()
                .unwrap()
                .contains("widen nor downgrade"),
            "{}",
            resume["description"]
        );
        assert!(
            resume["description"]
                .as_str()
                .unwrap()
                .contains("ignored on that path"),
            "{}",
            resume["description"]
        );
    }

    #[test]
    fn notification_gets_no_response() {
        assert!(
            handle_request(&json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
                .is_none()
        );
    }

    #[test]
    fn all_four_tools_respond() {
        let plan = call(
            3,
            "plan",
            json!({ "operations": [{ "operation_id": "r", "kind": "graph_page_rank", "estimated_rows": 3 }] }),
        );
        assert_eq!(plan["result"]["isError"], false);
        assert!(plan["result"]["structuredContent"]["steps"].is_array());

        let decomp = call(
            4,
            "decompose_and_plan",
            json!({ "emission": { "operations": [{ "operation_id": "r", "kind": "graph_page_rank" }] } }),
        );
        assert!(decomp["result"]["structuredContent"]["plan"].is_object());

        let exec = call(
            5,
            "execute_plan",
            json!({
                "operations": [{ "operation_id": "d", "kind": "datalog_derivation", "input_key": { "edges": [["a","b"],["b","c"]] } }]
            }),
        );
        assert_eq!(exec["result"]["isError"], false);
        let receipts = exec["result"]["structuredContent"]["receipts"]
            .as_array()
            .unwrap();
        assert_eq!(receipts.len(), 1);

        let totals = call(
            6,
            "ledger_totals",
            json!({ "operations": [{ "operation_id": "r", "kind": "graph_page_rank", "estimated_rows": 3 }] }),
        );
        assert!(totals["result"]["structuredContent"]["tokens_saved"].is_number());

        let bad = call(7, "plan", json!({ "operations": [] }));
        assert_eq!(bad["result"]["isError"], true);
    }

    #[test]
    fn execute_plan_surfaces_deadlocked_raw_dag_as_typed_tool_failure() {
        let response = call(
            8,
            "execute_plan",
            json!({
                "operations": [{
                    "operation_id": "blocked",
                    "kind": "predicate_filter",
                    "dependencies": ["missing"]
                }]
            }),
        );
        assert_eq!(response["result"]["isError"], true);
        assert_eq!(
            response["result"]["structuredContent"]["error"]["error"],
            "dependency_deadlock"
        );
        assert_eq!(
            response["result"]["structuredContent"]["error"]["detail"]["blocked_operations"][0]
                ["operation_id"],
            "blocked"
        );
    }

    #[test]
    fn pre_mrtr_pending_result_resumes_and_records_calibration_and_savings() {
        let pending_request = json!({
            "jsonrpc": "2.0", "id": 30, "method": "tools/call",
            "params": {
                "name": "execute_plan",
                "_meta": {"protocolVersion": LEGACY_PROTOCOL_VERSION},
                "arguments": {
                    "session_id": "fallback-session",
                    "operations": [
                        {
                            "operation_id": "reach",
                            "kind": "datalog_derivation",
                            "input_key": {"edges": [["a", "b"], ["b", "c"]]}
                        },
                        {
                            "operation_id": "write",
                            "kind": "neural_synthesis",
                            "quality_floor": 0.7,
                            "input_key": {
                                "instruction": "summarize reachability",
                                "facts": {"$from": "reach", "path": "/closure"}
                            }
                        }
                    ]
                }
            }
        });
        let pending = handle_request(&pending_request).unwrap();
        let structured = &pending["result"]["structuredContent"];
        assert_eq!(structured["status"], "pending_synthesis");
        assert!(structured["instructions"]
            .as_str()
            .unwrap()
            .contains("resume_plan"));
        assert!(structured["requests"][0]["prompt"]
            .as_str()
            .unwrap()
            .contains("a,c"));

        let resumed = call(
            31,
            "resume_plan",
            json!({
                "session_id": "fallback-session",
                "request_state": structured["request_state"],
                "results": [{
                    "operation_id": "write",
                    "output": {"text": "done"},
                    "cost": {
                        "prompt_tokens": 12.0,
                        "completion_tokens": 3.0,
                        "gpu_seconds": 0.001,
                        "quality": 0.9
                    },
                    "raw_confidence": 0.9,
                    "observed_success": true,
                    "model_id": "fixture"
                }]
            }),
        );
        assert_eq!(resumed["result"]["isError"], false);
        assert_eq!(
            resumed["result"]["structuredContent"]["calibration_samples"]
                .as_array()
                .unwrap()
                .len(),
            1
        );

        let totals = call(
            32,
            "ledger_totals",
            json!({"session_id": "fallback-session", "operations": []}),
        );
        let totals = &totals["result"]["structuredContent"];
        assert!(totals["tokens_saved"].as_f64().unwrap() > 0.0);
        assert!(totals["gpu_seconds_saved"].as_f64().unwrap() > 0.0);
        assert_eq!(totals["calibration_sample_count"], 1);
        assert_eq!(totals["calibration"]["sample_count"], 1);
    }

    #[test]
    fn resume_rejects_a_session_id_that_does_not_match_pending_state() {
        let pending = call(
            33,
            "execute_plan",
            json!({
                "session_id": "preserved-session",
                "operations": [{
                    "operation_id": "write",
                    "kind": "neural_synthesis",
                    "input_key": {"prompt": "write"}
                }]
            }),
        );
        let request_state = pending["result"]["structuredContent"]["request_state"].clone();
        let result = json!([{
            "operation_id": "write",
            "output": {"text": "done"}
        }]);
        let mismatch = call(
            34,
            "resume_plan",
            json!({
                "session_id": "other-session",
                "request_state": request_state.clone(),
                "results": result.clone()
            }),
        );
        assert_eq!(mismatch["result"]["isError"], true);
        assert!(mismatch["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("does not match preserved session"));

        let resumed = call(
            35,
            "resume_plan",
            json!({
                "session_id": "preserved-session",
                "request_state": request_state,
                "results": result
            }),
        );
        assert_eq!(resumed["result"]["isError"], false);
    }

    #[test]
    fn mrtr_client_gets_native_input_required_and_can_retry_original_call() {
        let pending_request = json!({
            "jsonrpc": "2.0", "id": 40, "method": "tools/call",
            "params": {
                "name": "execute_plan",
                "_meta": {"protocolVersion": MRTR_PROTOCOL_VERSION},
                "arguments": {
                    "session_id": "mrtr-session",
                    "operations": [{
                        "operation_id": "write",
                        "kind": "neural_synthesis",
                        "quality_floor": 0.7,
                        "input_key": {"prompt": "summarize"}
                    }]
                }
            }
        });
        let pending = handle_request(&pending_request).unwrap();
        assert_eq!(pending["result"]["resultType"], "input_required");
        assert!(pending["result"]["inputRequests"]["write"].is_object());
        assert_eq!(
            pending["result"]["inputRequests"]["write"]["method"],
            "sampling/createMessage"
        );

        let resumed = handle_request(&json!({
            "jsonrpc": "2.0", "id": 41, "method": "tools/call",
            "params": {
                "name": "execute_plan",
                "_meta": {"protocolVersion": MRTR_PROTOCOL_VERSION},
                "arguments": {},
                "requestState": pending["result"]["requestState"],
                "inputResponses": {
                    "write": {
                        "role": "assistant",
                        "content": {"type": "text", "text": "done"},
                        "model": "fixture"
                    }
                }
            }
        }))
        .unwrap();
        assert_eq!(resumed["result"]["isError"], false);
        assert_eq!(
            resumed["result"]["structuredContent"]["receipts"][0]["operation_id"],
            "write"
        );
        let totals = call(42, "ledger_totals", json!({"session_id": "mrtr-session"}));
        assert_eq!(
            totals["result"]["structuredContent"]["session_id"],
            "mrtr-session"
        );
        assert_eq!(
            totals["result"]["structuredContent"]["calibration_sample_count"],
            0
        );
    }

    const OVERLAP_TASK: &str = "Which customers appear in both the March list and the April list? \
        March: ana, ben, cy. April: ben, cy, dee.";

    fn overlap_operation(id: &str) -> Value {
        json!({
            "operation_id": id,
            "kind": "set_intersection",
            "input_key": {"left": ["ana", "ben", "cy"], "right": ["ben", "cy", "dee"]}
        })
    }

    #[test]
    fn offload_passes_ordinary_conversation() {
        let response = call(
            40,
            "offload",
            json!({"text": "Thanks, how was your weekend?"}),
        );
        assert_eq!(response["result"]["isError"], false);
        let result = &response["result"]["structuredContent"];
        assert_eq!(result["status"], "pass");
        assert!(result.get("context").is_none());
    }

    #[test]
    fn offload_executes_an_explicit_dag_and_returns_the_context_block() {
        let response = call(
            41,
            "offload",
            json!({
                "task_id": "overlap",
                "text": "overlap of the two lists",
                "structured": {"operations": [overlap_operation("o")]}
            }),
        );
        let result = &response["result"]["structuredContent"];
        assert_eq!(result["status"], "executed", "{result}");
        let evidence = &result["outcomes"][0]["evidence"][0];
        assert_eq!(evidence["operation_id"], "o");
        let context = result["context"].as_str().expect("context block");
        assert!(context.contains("overlap of the two lists"));
        assert!(context.contains(evidence["handle"].as_str().unwrap()));
    }

    #[test]
    fn offload_requests_formulation_and_resume_executes_the_emission() {
        let first = call(42, "offload", json!({"text": OVERLAP_TASK}));
        let result = &first["result"]["structuredContent"];
        assert_eq!(result["status"], "needs_formulation", "{result}");
        assert!(result["request"]["prompt"]
            .as_str()
            .unwrap()
            .contains(OVERLAP_TASK));
        let resumed = call(
            43,
            "offload_resume",
            json!({
                "state": result["state"].clone(),
                "emission": {"operations": [overlap_operation("both")]}
            }),
        );
        let resumed = &resumed["result"]["structuredContent"];
        assert_eq!(resumed["status"], "executed", "{resumed}");
        assert_eq!(
            resumed["outcomes"][0]["grounding"]["objective"],
            OVERLAP_TASK
        );
        assert!(resumed["context"].as_str().unwrap().contains("both"));
    }

    #[test]
    fn offload_tools_report_bad_input_as_tool_errors() {
        let missing = call(44, "offload", json!({}));
        assert_eq!(missing["result"]["isError"], true);
        let first = call(45, "offload", json!({"text": OVERLAP_TASK}));
        let mut state = first["result"]["structuredContent"]["state"].clone();
        state["task"]["text"] = json!("something else");
        let tampered = call(
            46,
            "offload_resume",
            json!({"state": state, "emission": {"operations": []}}),
        );
        assert_eq!(tampered["result"]["isError"], true);
        let no_emission = call(
            47,
            "offload_resume",
            json!({"state": first["result"]["structuredContent"]["state"].clone()}),
        );
        assert_eq!(no_emission["result"]["isError"], true);
    }
}
