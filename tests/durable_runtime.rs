use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{self, Command};
use std::time::Duration;

use compute_offload::budget::{BudgetLimits, ReservationState};
use compute_offload::contracts::{
    RelationHandle, RevisionId, RunId, SchemaId, ScopeId, SourceId, SourceRef,
};
use compute_offload::corpus::{
    CorpusAccess, CorpusLimits, FileCorpus, PublishSource, Representation,
};
use compute_offload::executors::{
    ExecutionContext, ExecutionReceipt, ExecutorRegistry, OperationExecutor,
};
use compute_offload::resumable::checkpoint::{
    CheckpointError, CheckpointStatus, FileCheckpointStore,
};
use compute_offload::resumable::{execute_until_synthesis_with, ExecutionOutcome, SynthesisResult};
use compute_offload::{
    CostEstimate, ExecutorKind, Operation, OperationKind, OperationPlanner, PlannerConfig,
};
use serde_json::json;
use wait_timeout::ChildExt;

const CHILD_ROOT: &str = "OFFLOAD_DURABLE_RUNTIME_TEST_ROOT";
const CHILD_SCOPE: &str = "OFFLOAD_DURABLE_RUNTIME_TEST_SCOPE";

#[test]
fn durable_runtime_reopens_real_corpus_and_preserves_progress_when_a_process_dies() {
    if let Some(root) = std::env::var_os(CHILD_ROOT) {
        advance_in_child(Path::new(&root), &std::env::var(CHILD_SCOPE).unwrap());
        return;
    }

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let corpus = FileCorpus::open(root.join("corpus")).unwrap();
    let source = corpus
        .publish_source(
            PublishSource {
                id: SourceId::new("observations").unwrap(),
                schema: SchemaId::new("utf8").unwrap(),
                representation: Representation::Text,
                extraction_version: RevisionId::new("text-v1").unwrap(),
                segmentation_version: RevisionId::new("lines-v1").unwrap(),
                sources: Vec::new(),
            },
            b"source data that lives only in the corpus".as_slice(),
        )
        .unwrap();
    let snapshot = corpus
        .publish_snapshot(std::slice::from_ref(&source))
        .unwrap();
    fs::write(
        root.join("snapshot.json"),
        serde_json::to_vec(&snapshot).unwrap(),
    )
    .unwrap();
    let store = FileCheckpointStore::open(root.join("checkpoints")).unwrap();

    let scopes = [("success", 0), ("interrupt", 61)];
    for (scope, exit_code) in scopes {
        let (run, access) = host_grant(root, &corpus, scope);
        let handle = create_frontier(&store, scope, access.handle(), &source);
        fs::write(root.join("handle"), &handle).unwrap();
        invoke_child(root, scope, exit_code);

        let status = store.status(scope, &handle).unwrap();
        match (scope, status) {
            ("success", CheckpointStatus::Finished(outcome)) => {
                let ExecutionOutcome::Complete(run) = *outcome else {
                    panic!("unexpected completion: {outcome:?}");
                };
                assert_eq!(
                    run.receipts[1].output["text"],
                    "source data that lives only in the corpus"
                );
                assert_eq!(run.receipts[1].output["selected"], false);
                assert_eq!(run.receipts[1].output["source"], json!(source));
            }
            ("interrupt", CheckpointStatus::Interrupted(progress)) => {
                assert_eq!(progress.receipts.len(), 1);
                assert_eq!(progress.receipts[0].output, false);
                let budget = progress.budget.unwrap();
                assert_eq!(budget.reservations[0].state, ReservationState::Reconciled);
                let registry = corpus_registry(root, corpus.clone(), run, access, scope);
                let result = store.resume(
                    scope,
                    &handle,
                    vec![synthesis_reply()],
                    &registry,
                    &planner(),
                );
                assert!(matches!(result, Err(CheckpointError::Interrupted)));
            }
            (_, state) => panic!("unexpected {scope} checkpoint: {state:?}"),
        }
        assert_eq!(fs::read_to_string(root.join(scope)).unwrap(), "executed\n");
    }
}

fn planner() -> OperationPlanner {
    OperationPlanner::new(PlannerConfig {
        budget: Some(BudgetLimits::default()),
        ..PlannerConfig::default()
    })
}

fn synthesis_reply() -> SynthesisResult {
    SynthesisResult {
        operation_id: "choose".into(),
        output: json!(false),
        cost: CostEstimate {
            prompt_tokens: 12.0,
            ..CostEstimate::default()
        },
        raw_confidence: None,
        observed_success: None,
        model_id: None,
    }
}

fn create_frontier(
    store: &FileCheckpointStore,
    scope: &str,
    corpus: &RelationHandle,
    source: &SourceRef,
) -> String {
    let synthesis = Operation::new("choose", OperationKind::NeuralSynthesis);
    let read = Operation {
        input_key: json!({
            "corpus": corpus, "source": source, "selected": {"$from": "choose", "path": ""}
        }),
        ..Operation::new("read", OperationKind::CodeExec)
    };
    let planner = planner();
    let outcome = execute_until_synthesis_with(
        vec![synthesis, read],
        None,
        planner.config.clone(),
        &ExecutorRegistry::with_default_cpu_arms(),
        &planner,
    );
    let ExecutionOutcome::PendingSynthesis(pending) = outcome else {
        panic!("expected a frontier, received {outcome:?}");
    };
    assert!(!pending
        .request_state
        .contains("source data that lives only in the corpus"));
    store.save(scope, pending).unwrap().request_state
}

fn invoke_child(root: &Path, scope: &str, exit_code: i32) {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "durable_runtime_reopens_real_corpus_and_preserves_progress_when_a_process_dies",
        ])
        .env(CHILD_ROOT, root)
        .env(CHILD_SCOPE, scope)
        .spawn()
        .unwrap();
    let status = child.wait_timeout(Duration::from_secs(20)).unwrap();
    if status.is_none() {
        child.kill().unwrap();
        child.wait().unwrap();
    }
    assert_eq!(status.and_then(|status| status.code()), Some(exit_code));
}

fn advance_in_child(root: &Path, scope: &str) {
    let corpus = FileCorpus::open(root.join("corpus")).unwrap();
    let (run, access) = host_grant(root, &corpus, scope);
    let registry = corpus_registry(root, corpus, run, access, scope);
    let store = FileCheckpointStore::open(root.join("checkpoints")).unwrap();
    let handle = fs::read_to_string(root.join("handle")).unwrap();
    let outcome = store
        .resume(
            scope,
            &handle,
            vec![synthesis_reply()],
            &registry,
            &planner(),
        )
        .unwrap();
    assert!(matches!(outcome, ExecutionOutcome::Complete(_)));
}

fn host_grant(root: &Path, corpus: &FileCorpus, scope: &str) -> (RunId, CorpusAccess) {
    let run = RunId::new(scope).unwrap();
    let snapshot = serde_json::from_slice(&fs::read(root.join("snapshot.json")).unwrap()).unwrap();
    let access = corpus
        .grant(
            run.clone(),
            ScopeId::new(scope).unwrap(),
            snapshot,
            CorpusLimits::default(),
        )
        .unwrap();
    (run, access)
}

fn corpus_registry(
    root: &Path,
    corpus: FileCorpus,
    run: RunId,
    access: CorpusAccess,
    scope: &str,
) -> ExecutorRegistry {
    let mut registry = ExecutorRegistry::with_default_cpu_arms();
    registry.register(Box::new(CorpusExecutor {
        root: root.join(scope),
        corpus,
        run,
        access,
        interrupt: scope == "interrupt",
    }));
    registry
}

struct CorpusExecutor {
    root: PathBuf,
    corpus: FileCorpus,
    run: RunId,
    access: CorpusAccess,
    interrupt: bool,
}

impl OperationExecutor for CorpusExecutor {
    fn supports(&self, kind: &OperationKind) -> bool {
        *kind == OperationKind::CodeExec
    }

    fn execute(&self, operation: &Operation, _: &ExecutionContext) -> ExecutionReceipt {
        let handle = serde_json::from_value(operation.input_key["corpus"].clone()).unwrap();
        let source = serde_json::from_value(operation.input_key["source"].clone()).unwrap();
        let observed = self
            .corpus
            .read(&self.access, &self.run, &handle, &source)
            .unwrap();
        let mut file = OpenOptions::new()
            .append(true)
            .create(true)
            .open(&self.root)
            .unwrap();
        writeln!(file, "executed").unwrap();
        file.sync_all().unwrap();
        if self.interrupt {
            process::exit(61);
        }
        ExecutionReceipt::finalize_with_model(
            operation,
            ExecutorKind::CpuAffordance,
            None,
            CostEstimate::default(),
            json!({
                "source": observed.source,
                "text": String::from_utf8(observed.bytes).unwrap(),
                "selected": operation.input_key["selected"],
            }),
        )
    }
}
