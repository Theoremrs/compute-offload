//! The semantic capability index: one descriptor per operation kind, the
//! runtime's observed availability, and retrieval that nominates candidates for
//! formulation. A retrieved capability is a candidate, never an authorization:
//! the planner and executors still decide what runs.

use bm25::{Document, Language, SearchEngine, SearchEngineBuilder};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::capabilities::{self, Status};
use crate::contracts::EvidenceClass;
use crate::decompose;
use crate::executors::ExecutorRegistry;
use crate::OperationKind;

use super::{DetectionPolicy, TaskState};

/// Every operation kind, in declaration order.
pub const ALL_KINDS: &[OperationKind] = &[
    OperationKind::PredicateFilter,
    OperationKind::ContextQuery,
    OperationKind::ContextRecall,
    OperationKind::DatalogDerivation,
    OperationKind::ProbabilisticReliability,
    OperationKind::ConstraintCheck,
    OperationKind::ConstraintOptimize,
    OperationKind::GraphPageRank,
    OperationKind::GraphCommunity,
    OperationKind::GraphShortestPath,
    OperationKind::NeuralSynthesis,
    OperationKind::VerificationCheck,
    OperationKind::CodeSynthesisSurrogate,
    OperationKind::CodeExec,
    OperationKind::SetIntersection,
    OperationKind::AdamicAdar,
    OperationKind::EqualityRewrite,
    OperationKind::UnarySynthesis,
    OperationKind::NumericCalculation,
];

/// Whether this runtime can carry out a kind it describes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Availability {
    /// An executor is registered for the kind.
    Executable,
    /// The direct model route. Always reachable as a residual, never a reason to
    /// offload.
    ModelRoute,
    /// Nothing here can run it; the reason says what would.
    Unavailable { reason: String },
}

/// What one operator kind does, when it applies and how far its result can be
/// trusted, in the terms retrieval and formulation need.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CapabilityDescriptor {
    pub kind: OperationKind,
    pub summary: String,
    pub problem_classes: Vec<String>,
    pub preconditions: String,
    /// The decomposer guidance for this kind, including its input shape.
    pub input_guidance: String,
    /// The evidence class a successful result from a CPU arm carries.
    pub assurance: EvidenceClass,
    pub limitations: String,
    pub examples: Vec<String>,
    pub availability: Availability,
}

impl CapabilityDescriptor {
    fn retrieval_text(&self) -> String {
        let mut parts = vec![self.summary.clone()];
        parts.extend(self.problem_classes.iter().cloned());
        parts.extend(self.examples.iter().cloned());
        parts.join(". ")
    }
}

/// A capability retrieval nominated for a task, with the scores that put it
/// there.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CapabilityMatch {
    pub kind: OperationKind,
    pub lexical: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub semantic: Option<f32>,
}

/// A host's dense text encoder. `None` abstains, leaving lexical retrieval to
/// decide alone.
pub trait Embedder: Send + Sync {
    fn embed(&self, text: &str) -> Option<Vec<f32>>;
}

/// Static facts about a kind. Availability is observed separately, per runtime.
struct Spec {
    summary: &'static str,
    classes: &'static [&'static str],
    preconditions: &'static str,
    assurance: EvidenceClass,
    limitations: &'static str,
    examples: &'static [&'static str],
}

fn spec(kind: &OperationKind) -> Spec {
    use EvidenceClass::*;
    match kind {
        OperationKind::PredicateFilter => Spec {
            summary: "Filter rows by a numeric comparison on a field",
            classes: &["filter rows", "threshold", "greater than", "less than", "keep rows where"],
            preconditions: "explicit rows and a field, comparator and threshold",
            assurance: ExactComputation,
            limitations: "numeric comparisons on one field only",
            examples: &["keep only the orders above 100", "which rows have a score below 0.5"],
        },
        OperationKind::ContextQuery => Spec {
            summary: "Query the host's context store",
            classes: &["context query"],
            preconditions: "a host context store",
            assurance: SourceAssertion,
            limitations: "host-owned; no executor ships in this crate",
            examples: &[],
        },
        OperationKind::ContextRecall => Spec {
            summary: "Recall from the host's memory",
            classes: &["memory recall"],
            preconditions: "a host memory",
            assurance: SourceAssertion,
            limitations: "host-owned; no executor ships in this crate",
            examples: &[],
        },
        OperationKind::DatalogDerivation => Spec {
            summary: "Derive facts exactly with logical rules, reachability and transitive closure",
            classes: &["reachability", "transitive closure", "derive facts", "ancestors", "rules", "inference"],
            preconditions: "explicit edges, or rules and relations",
            assurance: ExactComputation,
            limitations: "finite relations; no arithmetic beyond the rule language",
            examples: &["which nodes are reachable from a", "find every ancestor of this module", "who reports transitively to the manager"],
        },
        OperationKind::ProbabilisticReliability => Spec {
            summary: "Estimate reliability from corroborating and contradicting observations",
            classes: &["reliability", "corroborate", "contradict", "trust", "beta bernoulli"],
            preconditions: "counts of corroborations and contradictions",
            assurance: ExactComputation,
            limitations: "a Beta-Bernoulli model only",
            examples: &["how reliable is this source given three confirmations and one contradiction"],
        },
        OperationKind::ConstraintCheck => Spec {
            summary: "Check logical constraints for consistency, entailment or a counterexample with an SMT solver",
            classes: &["satisfiable", "consistent", "entail", "counterexample", "prove", "contradiction", "constraints"],
            preconditions: "formulas or an SMT-LIB2 script, and a host SMT solver",
            assurance: SolverResult,
            limitations: "a bounded SMT-LIB2 dialogue; no user solver options",
            examples: &["are these requirements consistent", "does x > 3 and x < 2 have a solution", "find a counterexample to this claim"],
        },
        OperationKind::ConstraintOptimize => Spec {
            summary: "Optimize a discrete choice: pack under a budget, schedule tasks, assign workers",
            classes: &["optimize", "maximize", "minimize", "budget", "knapsack", "schedule", "assign", "allocate"],
            preconditions: "items with integer costs and values, or tasks and agents",
            assurance: SolverResult,
            limitations: "only the pack, schedule, assign and temporal templates",
            examples: &["pick the projects that maximize value within a budget of 10", "schedule these tasks across two people", "assign each worker one shift"],
        },
        OperationKind::GraphPageRank => Spec {
            summary: "Rank graph nodes by PageRank centrality",
            classes: &["pagerank", "centrality", "most important nodes", "influence"],
            preconditions: "a graph snapshot",
            assurance: ExactComputation,
            limitations: "requires a graph snapshot with the task",
            examples: &["which pages are most central in the link graph"],
        },
        OperationKind::GraphCommunity => Spec {
            summary: "Detect communities and clusters in a graph",
            classes: &["community", "cluster", "connected groups", "partition graph"],
            preconditions: "a graph snapshot",
            assurance: ExactComputation,
            limitations: "requires a graph snapshot with the task",
            examples: &["group these accounts into clusters by their connections"],
        },
        OperationKind::GraphShortestPath => Spec {
            summary: "Find the shortest path between two graph nodes",
            classes: &["shortest path", "route", "hops", "distance between nodes"],
            preconditions: "a graph snapshot, a source and a target",
            assurance: ExactComputation,
            limitations: "requires a graph snapshot with the task",
            examples: &["what is the shortest route from a to b", "how many hops separate these two people"],
        },
        OperationKind::NeuralSynthesis => Spec {
            summary: "Language work that needs a model",
            classes: &["write", "explain", "summarize"],
            preconditions: "a model route",
            assurance: ModelHypothesis,
            limitations: "a model judgment, not a computation",
            examples: &[],
        },
        OperationKind::VerificationCheck => Spec {
            summary: "Verify claims against a graph of facts",
            classes: &["verify claims", "fact check", "supported by facts"],
            preconditions: "claims and a fact graph",
            assurance: StructuralValidation,
            limitations: "checks structure against supplied facts only",
            examples: &["check whether each claim is supported by the facts"],
        },
        OperationKind::CodeSynthesisSurrogate => Spec {
            summary: "Reuse a cached code synthesis result",
            classes: &["cached code"],
            preconditions: "a cached synthesis",
            assurance: ModelHypothesis,
            limitations: "reuse only",
            examples: &[],
        },
        OperationKind::CodeExec => Spec {
            summary: "Run code in a host sandbox",
            classes: &["run code", "execute script", "compute with a program"],
            preconditions: "a host sandbox executor",
            assurance: ExactComputation,
            limitations: "host-owned; no executor ships in this crate",
            examples: &["run this script and report its output"],
        },
        OperationKind::SetIntersection => Spec {
            summary: "Find the exact common members of two sets or lists",
            classes: &["intersection", "overlap", "common members", "shared items", "appear in both lists", "in common"],
            preconditions: "two explicit lists of identifiers",
            assurance: ExactComputation,
            limitations: "exact identifier equality; no fuzzy matching",
            examples: &["which customers appear in both lists", "what do these two sets have in common", "find the overlap between the march and april lists"],
        },
        OperationKind::AdamicAdar => Spec {
            summary: "Score a likely link between two nodes from their common neighbors (Adamic-Adar)",
            classes: &["link prediction", "adamic adar", "common neighbors", "likely connection"],
            preconditions: "two neighbor sets and the degree of each common neighbor",
            assurance: ExactComputation,
            limitations: "every common neighbor needs an observed degree of at least 2",
            examples: &["how likely are these two users to connect given their mutual friends"],
        },
        OperationKind::EqualityRewrite => Spec {
            summary: "Simplify integer expressions by removing additions of zero",
            classes: &["algebraic simplification", "simplify an arithmetic expression", "plus zero"],
            preconditions: "an expression in the installed rule profile",
            assurance: ExactComputation,
            limitations: "only the installed x + 0 rule pack; does not evaluate sums",
            examples: &["simplify an integer expression that adds zero"],
        },
        OperationKind::NumericCalculation => Spec {
            summary: "Evaluate exact binary rational arithmetic with units",
            classes: &["exact rational arithmetic", "unit conversion", "fraction calculation"],
            preconditions: "two explicit operands and a representation in the rational SI profile",
            assurance: ExactComputation,
            limitations: "bounded binary rational arithmetic over the installed units",
            examples: &["add 1/2 metre and 25 centimetres and report an exact sum"],
        },
        OperationKind::UnarySynthesis => Spec {
            summary: "Synthesize a closed integer term equal to a linear reference over an interval",
            classes: &["synthesize function", "program synthesis", "integer term"],
            preconditions: "a host-attested cvc5 profile",
            assurance: SolverResult,
            limitations: "bounded unary integer obligations only",
            examples: &["find a term equal to 2x + 1 for every x from 0 to 10"],
        },
    }
}

fn availability(
    kind: &OperationKind,
    registry: &ExecutorRegistry,
    report: &capabilities::CapabilityReport,
) -> Availability {
    if *kind == OperationKind::NeuralSynthesis {
        return Availability::ModelRoute;
    }
    if registry.executor_for(kind).is_some() {
        return Availability::Executable;
    }
    let feature = [&report.constraint_optimize, &report.equality_rewrite]
        .into_iter()
        .find_map(|capability| match capability.status {
            Status::Unavailable { feature } if capability.operation == *kind => Some(feature),
            _ => None,
        });
    let reason = match feature {
        Some(feature) => format!("built without the `{feature}` feature"),
        None => "no executor is registered for this kind in this runtime".to_string(),
    };
    Availability::Unavailable { reason }
}

/// The evidence class a successful CPU result of `kind` carries.
pub fn assurance(kind: &OperationKind) -> EvidenceClass {
    spec(kind).assurance
}

/// Descriptors plus a lexical index over the executable ones.
pub struct CapabilityIndex {
    descriptors: Vec<CapabilityDescriptor>,
    /// Positions in `descriptors` of the kinds retrieval may nominate.
    retrievable: Vec<usize>,
    lexical: SearchEngine<usize>,
    embedder: Option<Box<dyn Embedder>>,
    vectors: Vec<Option<Vec<f32>>>,
}

impl CapabilityIndex {
    /// Describe every built-in kind, with availability observed from `registry`.
    pub fn builtin(registry: &ExecutorRegistry) -> Self {
        let report = capabilities::report(registry);
        let descriptors = ALL_KINDS
            .iter()
            .map(|kind| {
                let spec = spec(kind);
                CapabilityDescriptor {
                    kind: kind.clone(),
                    summary: spec.summary.into(),
                    problem_classes: spec.classes.iter().map(|c| c.to_string()).collect(),
                    preconditions: spec.preconditions.into(),
                    input_guidance: decompose::kind_guidance(kind).into(),
                    assurance: spec.assurance,
                    limitations: spec.limitations.into(),
                    examples: spec.examples.iter().map(|e| e.to_string()).collect(),
                    availability: availability(kind, registry, &report),
                }
            })
            .collect();
        Self::new(descriptors)
    }

    /// Index host-supplied descriptors. Only executable ones are retrievable.
    pub fn new(descriptors: Vec<CapabilityDescriptor>) -> Self {
        let retrievable: Vec<usize> = descriptors
            .iter()
            .enumerate()
            .filter(|(_, d)| d.availability == Availability::Executable)
            .map(|(i, _)| i)
            .collect();
        let documents: Vec<Document<usize>> = retrievable
            .iter()
            .map(|&i| Document {
                id: i,
                contents: descriptors[i].retrieval_text(),
            })
            .collect();
        let lexical =
            SearchEngineBuilder::<usize>::with_documents(Language::English, documents).build();
        Self {
            vectors: vec![None; descriptors.len()],
            descriptors,
            retrievable,
            lexical,
            embedder: None,
        }
    }

    /// Add a dense encoder; its similarity can nominate a capability lexical
    /// retrieval misses.
    pub fn with_embedder(mut self, embedder: Box<dyn Embedder>) -> Self {
        for &i in &self.retrievable {
            self.vectors[i] = embedder.embed(&self.descriptors[i].retrieval_text());
        }
        self.embedder = Some(embedder);
        self
    }

    pub fn descriptors(&self) -> &[CapabilityDescriptor] {
        &self.descriptors
    }

    /// The executable capabilities whose lexical or semantic score clears its
    /// floor, best first by reciprocal rank fusion.
    pub fn search(&self, text: &str, policy: &DetectionPolicy) -> Vec<CapabilityMatch> {
        let lexical: Vec<(usize, f32)> = self
            .lexical
            .search(text, self.retrievable.len())
            .into_iter()
            .map(|result| (result.document.id, result.score))
            .collect();
        let semantic = self.semantic_scores(text);
        let best = lexical.first().map_or(0.0, |(_, score)| *score);
        let lexical_floor = policy.lexical_floor.max(best * policy.relative_floor);
        let mut fused: Vec<(f64, CapabilityMatch)> = self
            .retrievable
            .iter()
            .filter_map(|&i| {
                let lexical_rank = lexical.iter().position(|(id, _)| *id == i);
                let lexical_score = lexical_rank.map_or(0.0, |rank| lexical[rank].1);
                let semantic_score = semantic.as_ref().and_then(|s| s[i]);
                let lexical_hit = lexical_score >= lexical_floor;
                let semantic_hit = semantic_score.is_some_and(|s| s >= policy.semantic_floor);
                if !lexical_hit && !semantic_hit {
                    return None;
                }
                let semantic_rank = semantic_rank(semantic.as_deref(), i);
                let fused = rrf(lexical_rank.filter(|_| lexical_hit))
                    + rrf(semantic_rank.filter(|_| semantic_hit));
                Some((
                    fused,
                    CapabilityMatch {
                        kind: self.descriptors[i].kind.clone(),
                        lexical: lexical_score,
                        semantic: semantic_score,
                    },
                ))
            })
            .collect();
        fused.sort_by(|a, b| b.0.total_cmp(&a.0));
        fused
            .into_iter()
            .take(policy.max_capabilities)
            .map(|(_, m)| m)
            .collect()
    }

    fn semantic_scores(&self, text: &str) -> Option<Vec<Option<f32>>> {
        let query = self.embedder.as_ref()?.embed(text)?;
        Some(
            self.vectors
                .iter()
                .map(|v| v.as_ref().map(|v| cosine(&query, v)))
                .collect(),
        )
    }

    /// A formulation prompt and output schema that carry only `selected` plus
    /// the residual model route.
    pub(super) fn formulation(
        &self,
        task: &TaskState,
        selected: &[OperationKind],
    ) -> (String, Value) {
        let mut kinds: Vec<OperationKind> = selected.to_vec();
        kinds.push(OperationKind::NeuralSynthesis);
        let guidance: String = kinds
            .iter()
            .map(|kind| decompose::kind_guidance(kind))
            .collect();
        let prompt = format!(
            "{FORMULATION_HEADER}Kinds:\n{guidance}{rules}\n\nTask:\n{task}",
            rules = decompose::DECOMPOSE_RULES,
            task = task.text,
        );
        (prompt, output_schema(&kinds))
    }
}

const FORMULATION_HEADER: &str = r#"You are formulating a task for a compute-offload engine. Only the operator
kinds listed below are available. If exact work in the task fits them, express
that work as operations; leave work that needs language to neural_synthesis.
If none of these kinds applies, emit {"operations": []} and the task goes to the
model directly.

Emit ONLY a JSON object of this shape, with no prose:

{
  "objective": "the task's goal, in your words",
  "assumptions": ["what you assumed to formulate it"],
  "ambiguities": ["what the task leaves open"],
  "acceptance": ["how a correct answer can be checked"],
  "operations": [
    {
      "operation_id": "unique-stable-id",
      "kind": "<one of the kinds below>",
      "description": "short human description",
      "input_key": { "any": "json or a result binding the executor needs" },
      "dependencies": ["other-operation-id"]
    }
  ]
}

"#;

fn output_schema(kinds: &[OperationKind]) -> Value {
    let names: Vec<Value> = kinds
        .iter()
        .map(|kind| serde_json::to_value(kind).expect("kinds serialize as strings"))
        .collect();
    let strings = json!({"type": "array", "items": {"type": "string"}});
    json!({
        "type": "object",
        "required": ["operations"],
        "properties": {
            "objective": {"type": "string"},
            "assumptions": strings,
            "ambiguities": strings,
            "acceptance": strings,
            "operations": {
                "type": "array",
                "items": {
                    "type": "object",
                    "required": ["operation_id", "kind"],
                    "properties": {
                        "operation_id": {"type": "string", "minLength": 1},
                        "kind": {"enum": names},
                        "description": {"type": "string"},
                        "input_key": {},
                        "dependencies": strings,
                        "quality_floor": {"type": "number", "minimum": 0, "maximum": 1}
                    }
                }
            }
        }
    })
}

/// Reciprocal rank fusion with the conventional constant.
fn rrf(rank: Option<usize>) -> f64 {
    rank.map_or(0.0, |rank| 1.0 / (60.0 + rank as f64 + 1.0))
}

fn semantic_rank(scores: Option<&[Option<f32>]>, target: usize) -> Option<usize> {
    let scores = scores?;
    let own = scores[target]?;
    Some(scores.iter().filter(|s| s.is_some_and(|s| s > own)).count())
}

fn cosine(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() {
        return 0.0;
    }
    let dot: f32 = a.iter().zip(b).map(|(x, y)| x * y).sum();
    let norm = |v: &[f32]| v.iter().map(|x| x * x).sum::<f32>().sqrt();
    let denominator = norm(a) * norm(b);
    if denominator == 0.0 {
        0.0
    } else {
        dot / denominator
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Adding an `OperationKind` variant breaks this match until the variant is
    /// also listed in [`ALL_KINDS`], so the index can never silently omit one.
    #[test]
    fn all_kinds_lists_every_variant() {
        let position = |kind: &OperationKind| -> usize {
            match kind {
                OperationKind::PredicateFilter => 0,
                OperationKind::ContextQuery => 1,
                OperationKind::ContextRecall => 2,
                OperationKind::DatalogDerivation => 3,
                OperationKind::ProbabilisticReliability => 4,
                OperationKind::ConstraintCheck => 5,
                OperationKind::ConstraintOptimize => 6,
                OperationKind::GraphPageRank => 7,
                OperationKind::GraphCommunity => 8,
                OperationKind::GraphShortestPath => 9,
                OperationKind::NeuralSynthesis => 10,
                OperationKind::VerificationCheck => 11,
                OperationKind::CodeSynthesisSurrogate => 12,
                OperationKind::CodeExec => 13,
                OperationKind::SetIntersection => 14,
                OperationKind::AdamicAdar => 15,
                OperationKind::EqualityRewrite => 16,
                OperationKind::UnarySynthesis => 17,
                OperationKind::NumericCalculation => 18,
            }
        };
        for (index, kind) in ALL_KINDS.iter().enumerate() {
            assert_eq!(position(kind), index);
        }
        assert_eq!(ALL_KINDS.len(), 19);
    }

    #[test]
    fn mismatched_or_zero_vectors_have_no_similarity() {
        assert_eq!(cosine(&[1.0], &[1.0, 0.0]), 0.0);
        assert_eq!(cosine(&[0.0, 0.0], &[1.0, 0.0]), 0.0);
        assert!((cosine(&[1.0, 1.0], &[2.0, 2.0]) - 1.0).abs() < 1e-6);
    }
}
