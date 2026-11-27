//! Lower explicit requests for the existing exact computation profiles.

use serde::Deserialize;
use serde_json::Value;

use crate::contracts::check_json_bounds;
use crate::executors::{validate_constraint_check, SetIntersectionInput};
use crate::{numeric, Operation, OperationKind};

use super::{FrontendError, Grounding, Obligation, Stage, StructuralLowerer, TaskState};

pub(super) enum ExactLowerer {
    Numeric,
    SetIntersection,
    ShortestPath,
    ConstraintCheck,
}

impl StructuralLowerer for ExactLowerer {
    fn lower(&self, task: &TaskState) -> Option<Result<Vec<Obligation>, FrontendError>> {
        let (key, kind) = match self {
            Self::Numeric => ("numeric_calculation", OperationKind::NumericCalculation),
            Self::SetIntersection => ("set_intersection", OperationKind::SetIntersection),
            Self::ShortestPath => ("graph_shortest_path", OperationKind::GraphShortestPath),
            Self::ConstraintCheck => ("constraint_check", OperationKind::ConstraintCheck),
        };
        let input = task.structured.get(key)?;
        Some(
            self.obligation(task, key, input, kind)
                .map(|obligation| vec![obligation])
                .map_err(|reason| FrontendError::HostLowering {
                    structure: key.into(),
                    reason,
                }),
        )
    }
}

impl ExactLowerer {
    fn obligation(
        &self,
        task: &TaskState,
        key: &str,
        input: &Value,
        kind: OperationKind,
    ) -> Result<Obligation, String> {
        check_json_bounds(input).map_err(|error| error.message)?;
        let interpretation = match self {
            Self::Numeric => {
                numeric::validate_request(input)?;
                "Evaluate the declared rational arithmetic and unit conversion."
            }
            Self::SetIntersection => {
                validate_intersection(input)?;
                "Intersect the two supplied sets by exact identifier equality."
            }
            Self::ShortestPath => {
                ShortestPathInput::validate(input)?;
                "Minimize the sum of one minus edge confidence over directed paths within the hop limit."
            }
            Self::ConstraintCheck => {
                validate_constraint_check(input)?;
                "Check whether the supplied SMT assertions can all hold."
            }
        };
        let id = format!("{}:{key}", task.task_id);
        let mut operation = Operation::new(&id, kind);
        operation.description = interpretation.into();
        operation.input_key = input.clone();
        Ok(Obligation {
            id,
            origin: Stage::Structural,
            grounding: Grounding {
                objective: task.text.clone(),
                interpretation: Some(interpretation.into()),
                sources: vec![format!("structured:{key}")],
                ..Grounding::default()
            },
            operations: vec![operation],
        })
    }
}

fn validate_intersection(input: &Value) -> Result<(), String> {
    if input.as_object().is_some_and(|fields| {
        fields
            .keys()
            .any(|key| !matches!(key.as_str(), "left" | "right"))
    }) {
        return Err("set intersection accepts only left and right".into());
    }
    SetIntersectionInput::deserialize(input)
        .map_err(|error| error.to_string())?
        .validate_ids()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ShortestPathInput<'a> {
    source: &'a str,
    target: &'a str,
    max_depth: Option<usize>,
}

impl<'a> ShortestPathInput<'a> {
    fn validate(input: &'a Value) -> Result<(), String> {
        let parsed = Self::deserialize(input).map_err(|error| error.to_string())?;
        if parsed.source.trim().is_empty() || parsed.target.trim().is_empty() {
            return Err("source and target must be nonempty node IDs".into());
        }
        // A bounded search on a graph with cycles must also bound depth.
        if parsed.max_depth.is_some_and(|depth| depth > 256) {
            return Err("max_depth must be at most 256".into());
        }
        Ok(())
    }
}
