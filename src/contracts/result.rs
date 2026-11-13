use std::collections::BTreeSet;

use serde_json::Value;

use super::validate::{check_json_bounds, check_version, malformed, validate_instance};
use super::*;

impl ValidatedPlan {
    /// Validate a bounded result message against this immutable plan revision.
    /// Lineage reference checks establish declared identity, not row existence
    /// in a remote adapter or factual support in the referenced source text.
    pub fn validate_result_json(&self, bytes: &[u8]) -> Result<ResultEnvelope, ContractError> {
        if bytes.len() > MAX_CONTROL_BYTES {
            return Err(ContractError::new(
                ContractErrorCode::LimitExceeded,
                "result",
                "result exceeds 1 MiB",
            ));
        }
        let wire: Value = serde_json::from_slice(bytes).map_err(malformed)?;
        check_json_bounds(&wire)?;
        check_version(wire.get("version"))?;
        let result = serde_json::from_value(wire).map_err(malformed)?;
        self.validate_result(&result)?;
        Ok(result)
    }

    pub fn validate_result(&self, result: &ResultEnvelope) -> Result<(), ContractError> {
        check_json_bounds(&serde_json::to_value(result).map_err(malformed)?)?;
        let operation = self.operation(&result.operation)?;
        validate_correlation(&self.plan, operation, result)?;
        validate_coverage(operation, result)?;
        validate_quality(operation, result)?;
        self.validate_result_value(operation, result)
    }

    fn validate_result_value(
        &self,
        operation: &LogicalOperation,
        result: &ResultEnvelope,
    ) -> Result<(), ContractError> {
        if let Some(value) = result.outcome.value() {
            validate_instance(
                &self.schemas[&operation.output_schema],
                value,
                "result.value",
            )?;
            validate_lineage(&self.plan, operation, result, value)?;
        } else if !result.lineage.is_empty() {
            return Err(ContractError::new(
                ContractErrorCode::InvalidLineage,
                "lineage",
                "no output exists for this lineage",
            ));
        }
        Ok(())
    }
}

fn validate_correlation(
    plan: &LogicalPlan,
    operation: &LogicalOperation,
    result: &ResultEnvelope,
) -> Result<(), ContractError> {
    if result.plan != plan.identity {
        return Err(ContractError::new(
            ContractErrorCode::StaleResult,
            "plan",
            "run, plan or revision differs",
        ));
    }
    if result.relation != operation.output_relation
        || result.output_schema != operation.output_schema
    {
        return Err(ContractError::new(
            ContractErrorCode::UnknownReference,
            "result.relation",
            "output identity/schema differs from its declaration",
        ));
    }
    for fragment in &plan.fragments {
        if fragment.operations.contains(&operation.id) && fragment.backend != result.backend {
            return Err(ContractError::new(
                ContractErrorCode::UnknownReference,
                "backend",
                "backend differs from the delegated fragment",
            ));
        }
    }
    if result.evidence.is_empty() || result.receipts.is_empty() {
        return Err(ContractError::new(
            ContractErrorCode::Malformed,
            "result",
            "evidence classification and receipt references are required",
        ));
    }
    Ok(())
}

fn validate_coverage(
    operation: &LogicalOperation,
    result: &ResultEnvelope,
) -> Result<(), ContractError> {
    let coverage = &result.coverage;
    let invalid_count = coverage
        .total
        .is_some_and(|total| coverage.evaluated > total);
    if invalid_count || coverage.scope != operation.coverage {
        return Err(ContractError::new(
            ContractErrorCode::InvalidCoverage,
            "coverage",
            "coverage counts or declared scope differ",
        ));
    }
    if coverage.scope == CoverageScope::Full
        && matches!(result.outcome, ResultOutcome::Complete { .. })
        && (coverage.total != Some(coverage.evaluated) || !coverage.omissions.is_empty())
    {
        return Err(ContractError::new(
            ContractErrorCode::InvalidCoverage,
            "coverage",
            "complete full-scope evaluation requires known total and no omissions",
        ));
    }
    if matches!(result.outcome, ResultOutcome::Partial { .. }) && coverage.omissions.is_empty() {
        return Err(ContractError::new(
            ContractErrorCode::InvalidCoverage,
            "coverage.omissions",
            "partial evaluation must report omitted work",
        ));
    }
    Ok(())
}

fn validate_quality(
    operation: &LogicalOperation,
    result: &ResultEnvelope,
) -> Result<(), ContractError> {
    validate_quality_references(result)?;
    if result.outcome.value().is_none() {
        return Ok(());
    }
    if matches!(operation.quality, QualityPolicy::Require { .. })
        && matches!(result.outcome, ResultOutcome::Degraded { .. })
    {
        return Err(ContractError::new(
            ContractErrorCode::QualityPolicy,
            "quality",
            "require does not permit degraded results",
        ));
    }
    match &operation.quality {
        QualityPolicy::Exploratory => Ok(()),
        QualityPolicy::Require { metric, minimum }
        | QualityPolicy::PermitDegraded { metric, minimum } => {
            validate_threshold(operation, result, metric, f64::from(*minimum))
        }
    }
}

fn validate_threshold(
    operation: &LogicalOperation,
    result: &ResultEnvelope,
    metric: &OperatorName,
    minimum: f64,
) -> Result<(), ContractError> {
    let meets = result.quality.iter().any(|report| match report {
        QualityEvidence::CalibratedEstimate {
            metric: reported,
            value,
            ..
        } => reported == metric && f64::from(*value) >= minimum,
        _ => false,
    });
    if meets {
        return Ok(());
    }
    if matches!(operation.quality, QualityPolicy::PermitDegraded { .. })
        && matches!(result.outcome, ResultOutcome::Degraded { .. })
    {
        return Ok(());
    }
    Err(ContractError::new(ContractErrorCode::QualityPolicy, "quality", "no qualifying calibrated estimate; require blocks, permit_degraded requires a degraded outcome"))
}

fn validate_quality_references(result: &ResultEnvelope) -> Result<(), ContractError> {
    let mut calibrated_metrics = BTreeSet::new();
    for report in &result.quality {
        let receipt = match report {
            QualityEvidence::RawConfidence { .. } => continue,
            QualityEvidence::CalibratedEstimate {
                metric,
                calibration,
                ..
            } => {
                if !calibrated_metrics.insert(metric) {
                    return Err(ContractError::new(
                        ContractErrorCode::DuplicateIdentity,
                        "quality",
                        "ambiguous calibration for the same metric",
                    ));
                }
                calibration
            }
            QualityEvidence::ObservedOutcome { observation, .. } => observation,
        };
        if !result.receipts.contains(receipt) {
            return Err(ContractError::new(
                ContractErrorCode::UnknownReference,
                "quality",
                "quality provenance receipt is missing",
            ));
        }
    }
    Ok(())
}

fn expected_pointers(
    shape: &OutputShape,
    value: &Value,
) -> Result<BTreeSet<String>, ContractError> {
    match shape {
        OutputShape::Scalar => Ok(BTreeSet::from([String::new()])),
        OutputShape::Rows => value
            .as_array()
            .map(|rows| (0..rows.len()).map(|i| format!("/{i}")).collect())
            .ok_or_else(|| {
                ContractError::new(
                    ContractErrorCode::SchemaViolation,
                    "output_shape",
                    "rows output must be an array",
                )
            }),
    }
}

fn validate_lineage(
    plan: &LogicalPlan,
    operation: &LogicalOperation,
    result: &ResultEnvelope,
    value: &Value,
) -> Result<(), ContractError> {
    let expected = expected_pointers(&operation.output_shape, value)?;
    let mut pointers = BTreeSet::new();
    let mut rows = BTreeSet::new();
    for lineage in &result.lineage {
        if !rows.insert(&lineage.row) || !pointers.insert(lineage.pointer.clone()) {
            return Err(ContractError::new(
                ContractErrorCode::DuplicateIdentity,
                "lineage",
                "duplicate row ID or output location",
            ));
        }
        if result.evidence.contains(&EvidenceClass::SourceAssertion) && lineage.sources.is_empty() {
            return Err(ContractError::new(
                ContractErrorCode::InvalidLineage,
                "lineage.sources",
                "source assertions require a source reference for each output row",
            ));
        }
        validate_lineage_refs(plan, operation, lineage)?;
    }
    if pointers != expected {
        return Err(ContractError::new(
            ContractErrorCode::InvalidLineage,
            "lineage",
            "every output row must have exactly one lineage record",
        ));
    }
    Ok(())
}

fn validate_lineage_refs(
    plan: &LogicalPlan,
    operation: &LogicalOperation,
    lineage: &RowLineage,
) -> Result<(), ContractError> {
    for source in &lineage.sources {
        if !plan.sources.contains(source) {
            return Err(ContractError::new(
                ContractErrorCode::UnknownReference,
                "lineage.sources",
                "source revision/extraction/locator is not declared",
            ));
        }
    }
    for parent in &lineage.parents {
        validate_parent(plan, operation, parent)?;
    }
    Ok(())
}

fn validate_parent(
    plan: &LogicalPlan,
    operation: &LogicalOperation,
    parent: &RowRef,
) -> Result<(), ContractError> {
    let inputs = plan.relations.iter();
    let dependencies = plan
        .operations
        .iter()
        .filter(|op| operation.dependencies.contains(&op.id))
        .map(|op| &op.output_relation);
    if !inputs
        .chain(dependencies)
        .any(|relation| relation.id == parent.relation && relation.snapshot == parent.snapshot)
    {
        return Err(ContractError::new(
            ContractErrorCode::UnknownReference,
            "lineage.parents",
            "parent relation snapshot is not an input or declared dependency",
        ));
    }
    Ok(())
}
