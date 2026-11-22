use std::collections::{BTreeMap, BTreeSet};

use jsonschema::{Draft, Retrieve, Uri, Validator};
use petgraph::{algo::toposort, graphmap::DiGraphMap};
use serde_json::Value;

use super::*;

#[derive(Debug)]
pub struct ValidatedPlan {
    pub(super) plan: LogicalPlan,
    pub(super) schemas: BTreeMap<SchemaId, Validator>,
    pub(super) operations: BTreeMap<OperationId, usize>,
    order: Vec<OperationId>,
}

impl ValidatedPlan {
    pub fn plan(&self) -> &LogicalPlan {
        &self.plan
    }
    pub fn operation_order(&self) -> &[OperationId] {
        &self.order
    }

    /// Validate inputs after the host resolves all dependencies. No type
    /// compatibility is inferred from arbitrary JSON Schema or JSON Pointers.
    pub fn validate_resolved_input(
        &self,
        operation: &OperationId,
        value: &Value,
    ) -> Result<(), ContractError> {
        let operation = self.operation(operation)?;
        check_json_bounds(value)?;
        validate_instance(&self.schemas[&operation.input_schema], value, "input")
    }

    pub(super) fn operation(&self, id: &OperationId) -> Result<&LogicalOperation, ContractError> {
        self.operations
            .get(id)
            .map(|&index| &self.plan.operations[index])
            .ok_or_else(|| {
                ContractError::new(
                    ContractErrorCode::UnknownReference,
                    "operation",
                    id.as_str(),
                )
            })
    }
}

/// Parse bounded external bytes once and validate the neutral plan. Unsupported
/// versions fail before interpreting version-specific fields.
pub fn validate_json(bytes: &[u8]) -> Result<ValidatedPlan, ContractError> {
    if bytes.len() > MAX_CONTROL_BYTES {
        return Err(ContractError::new(
            ContractErrorCode::LimitExceeded,
            "request",
            "control message exceeds 1 MiB",
        ));
    }
    let value: Value = serde_json::from_slice(bytes).map_err(malformed)?;
    check_json_bounds(&value)?;
    check_version(value.pointer("/plan/version"))?;
    let request = decode_wire(value)?;
    validate_request(request)
}

/// Validate host-constructed typed declarations. Hosts must still enforce their
/// own installed-backend, authorization, budget and inference policies.
pub fn validate_request(request: PlanRequest) -> Result<ValidatedPlan, ContractError> {
    check_request_bounds(&request)?;
    let plan = request.plan;
    let schemas = compile_schemas(&plan.schemas)?;
    let definitions = compile_operators(&request.operators)?;
    let operations = index_operations(&plan.operations)?;
    validate_plan_records(&plan, &schemas, &definitions)?;
    let order = validate_graph(&plan.operations, &operations)?;
    validate_fragments(&plan, &operations)?;
    Ok(ValidatedPlan {
        plan,
        schemas,
        operations,
        order,
    })
}

fn check_request_bounds(request: &PlanRequest) -> Result<(), ContractError> {
    check_json_bounds(&serde_json::to_value(request).map_err(malformed)?)?;
    if request.plan.operations.is_empty() || request.plan.operations.len() > MAX_OPERATIONS {
        return Err(ContractError::new(
            ContractErrorCode::LimitExceeded,
            "operations",
            "expected 1..1024 operations",
        ));
    }
    Ok(())
}

fn validate_plan_records(
    plan: &LogicalPlan,
    schemas: &BTreeMap<SchemaId, Validator>,
    definitions: &Definitions<'_>,
) -> Result<(), ContractError> {
    validate_relations(plan, schemas)?;
    for source in &plan.sources {
        validate_source(source)?;
    }
    for operation in &plan.operations {
        validate_operation(operation, schemas, definitions)?;
    }
    Ok(())
}

pub(super) fn malformed(error: impl std::fmt::Display) -> ContractError {
    ContractError::new(ContractErrorCode::Malformed, "request", error.to_string())
}

pub(super) fn check_version(value: Option<&Value>) -> Result<(), ContractError> {
    if value != Some(&Value::String("1".into())) {
        return Err(ContractError::new(
            ContractErrorCode::UnsupportedVersion,
            "version",
            "only contract version 1 is supported",
        ));
    }
    Ok(())
}

pub(super) fn check_json_bounds(value: &Value) -> Result<(), ContractError> {
    let mut pending = vec![(value, 0)];
    while let Some((value, depth)) = pending.pop() {
        if depth > MAX_JSON_DEPTH {
            return Err(ContractError::new(
                ContractErrorCode::LimitExceeded,
                "json",
                "maximum depth is 64",
            ));
        }
        match value {
            Value::Array(values) => pending.extend(values.iter().map(|v| (v, depth + 1))),
            Value::Object(values) => pending.extend(values.values().map(|v| (v, depth + 1))),
            _ => {}
        }
    }
    if serde_json::to_vec(value).map_err(malformed)?.len() > MAX_CONTROL_BYTES {
        return Err(ContractError::new(
            ContractErrorCode::LimitExceeded,
            "json",
            "control value exceeds 1 MiB",
        ));
    }
    Ok(())
}

// Explicitly refuse retrieval even if another consumer enables jsonschema's
// HTTP/file Cargo features through feature unification.
struct NoRetrieval;
impl Retrieve for NoRetrieval {
    fn retrieve(&self, _: &Uri<String>) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
        Err("external schema retrieval is disabled".into())
    }
}

pub(crate) fn compile_schema(value: &Value, path: &str) -> Result<Validator, ContractError> {
    if let Some(draft) = value.get("$schema") {
        if draft != "https://json-schema.org/draft/2020-12/schema" {
            return Err(ContractError::new(
                ContractErrorCode::InvalidSchema,
                path,
                "only Draft 2020-12 is supported",
            ));
        }
    }
    jsonschema::options()
        .with_draft(Draft::Draft202012)
        .with_retriever(NoRetrieval)
        .build(value)
        .map_err(|error| {
            ContractError::new(ContractErrorCode::InvalidSchema, path, error.to_string())
        })
}

fn compile_schemas(
    schemas: &[SchemaDefinition],
) -> Result<BTreeMap<SchemaId, Validator>, ContractError> {
    let mut compiled = BTreeMap::new();
    for schema in schemas {
        let validator = compile_schema(&schema.document, schema.id.as_str())?;
        insert_unique(&mut compiled, schema.id.clone(), validator, "schemas")?;
    }
    Ok(compiled)
}

type Definitions<'a> = BTreeMap<OperatorRef, (&'a OperatorDefinition, Validator)>;

fn compile_operators(operators: &[OperatorDefinition]) -> Result<Definitions<'_>, ContractError> {
    let mut definitions = BTreeMap::new();
    for definition in operators {
        let validator = compile_schema(&definition.parameter_schema, "parameter_schema")?;
        insert_unique(
            &mut definitions,
            definition.operator.clone(),
            (definition, validator),
            "operators",
        )?;
    }
    Ok(definitions)
}

fn index_operations(
    operations: &[LogicalOperation],
) -> Result<BTreeMap<OperationId, usize>, ContractError> {
    let mut index = BTreeMap::new();
    for (position, operation) in operations.iter().enumerate() {
        insert_unique(&mut index, operation.id.clone(), position, "operations")?;
    }
    Ok(index)
}

pub(super) fn insert_unique<K: Ord, V>(
    map: &mut BTreeMap<K, V>,
    key: K,
    value: V,
    path: &str,
) -> Result<(), ContractError> {
    if map.insert(key, value).is_some() {
        return Err(ContractError::new(
            ContractErrorCode::DuplicateIdentity,
            path,
            "identity occurs more than once",
        ));
    }
    Ok(())
}

fn require_schema<'a>(
    schemas: &'a BTreeMap<SchemaId, Validator>,
    id: &SchemaId,
) -> Result<&'a Validator, ContractError> {
    schemas.get(id).ok_or_else(|| {
        ContractError::new(ContractErrorCode::UnknownReference, "schema", id.as_str())
    })
}

fn validate_relations(
    plan: &LogicalPlan,
    schemas: &BTreeMap<SchemaId, Validator>,
) -> Result<(), ContractError> {
    let mut identities = BTreeMap::new();
    for relation in plan
        .relations
        .iter()
        .chain(plan.operations.iter().map(|op| &op.output_relation))
    {
        insert_unique(&mut identities, &relation.id, (), "relations")?;
        require_schema(schemas, &relation.schema)?;
        if relation.scope != plan.scope {
            return Err(ContractError::new(
                ContractErrorCode::ScopeMismatch,
                "relations",
                "relation is outside the declared scope",
            ));
        }
    }
    Ok(())
}

pub(crate) fn validate_source(source: &SourceRef) -> Result<(), ContractError> {
    let valid = match source.locator {
        SourceLocator::Bytes { start, end } => start < end,
        SourceLocator::Cells {
            row_start,
            row_end,
            column_start,
            column_end,
            ..
        } => row_start < row_end && column_start < column_end,
        _ => true,
    };
    if !valid {
        return Err(ContractError::new(
            ContractErrorCode::InvalidLineage,
            "source.locator",
            "source ranges must be nonempty and increasing",
        ));
    }
    Ok(())
}

fn validate_operation(
    operation: &LogicalOperation,
    schemas: &BTreeMap<SchemaId, Validator>,
    definitions: &Definitions<'_>,
) -> Result<(), ContractError> {
    let (definition, validator) = definitions.get(&operation.operator).ok_or_else(|| {
        ContractError::new(
            ContractErrorCode::UnsupportedOperator,
            operation.id.as_str(),
            "operator/version is not declared",
        )
    })?;
    validate_operator_contract(operation, definition, validator)?;
    require_schema(schemas, &operation.input_schema)?;
    require_schema(schemas, &operation.output_schema)?;
    if operation.output_schema != operation.output_relation.schema {
        return Err(ContractError::new(
            ContractErrorCode::SchemaViolation,
            "output_relation.schema",
            "output relation must use the operation's output schema",
        ));
    }
    validate_input_bindings(operation, schemas)
}

fn validate_operator_contract(
    operation: &LogicalOperation,
    definition: &OperatorDefinition,
    validator: &Validator,
) -> Result<(), ContractError> {
    validate_instance(validator, &operation.parameters, "parameters")?;
    if !definition.effects.contains(&operation.effect) {
        return Err(ContractError::new(
            ContractErrorCode::UnsupportedEffect,
            operation.id.as_str(),
            "effect is not supported by the operator",
        ));
    }
    if !definition
        .required_capabilities
        .is_subset(&operation.capabilities)
    {
        return Err(ContractError::new(
            ContractErrorCode::MissingCapability,
            operation.id.as_str(),
            "required capability is not declared",
        ));
    }
    Ok(())
}

fn validate_input_bindings(
    operation: &LogicalOperation,
    schemas: &BTreeMap<SchemaId, Validator>,
) -> Result<(), ContractError> {
    crate::decompose::validate_binding_shapes(&operation.input, "input").map_err(
        |(path, message)| ContractError::new(ContractErrorCode::Malformed, path, message),
    )?;
    let targets = crate::binding::collect_binding_targets(&operation.input);
    validate_binding_dependencies(operation, &targets)?;
    if targets.is_empty() {
        validate_instance(&schemas[&operation.input_schema], &operation.input, "input")?;
    }
    Ok(())
}

fn validate_binding_dependencies(
    operation: &LogicalOperation,
    targets: &BTreeSet<String>,
) -> Result<(), ContractError> {
    for target in targets {
        if !operation
            .dependencies
            .iter()
            .any(|id| id.as_str() == target)
        {
            return Err(ContractError::new(
                ContractErrorCode::UndeclaredDependency,
                operation.id.as_str(),
                target,
            ));
        }
    }
    Ok(())
}

pub(super) fn validate_instance(
    validator: &Validator,
    value: &Value,
    path: &str,
) -> Result<(), ContractError> {
    validator.validate(value).map_err(|error| {
        ContractError::new(ContractErrorCode::SchemaViolation, path, error.to_string())
    })
}

fn validate_graph(
    operations: &[LogicalOperation],
    index: &BTreeMap<OperationId, usize>,
) -> Result<Vec<OperationId>, ContractError> {
    let mut graph = DiGraphMap::<&OperationId, ()>::new();
    for id in index.keys() {
        graph.add_node(id);
    }
    for operation in operations {
        for dependency in &operation.dependencies {
            if !index.contains_key(dependency) {
                return Err(ContractError::new(
                    ContractErrorCode::UnknownReference,
                    "dependencies",
                    dependency.as_str(),
                ));
            }
            graph.add_edge(dependency, &operation.id, ());
        }
    }
    toposort(&graph, None)
        .map(|order| order.into_iter().cloned().collect())
        .map_err(|_| ContractError::new(ContractErrorCode::Cycle, "operations", "dependency cycle"))
}

fn validate_fragments(
    plan: &LogicalPlan,
    index: &BTreeMap<OperationId, usize>,
) -> Result<(), ContractError> {
    let mut owners = BTreeMap::new();
    let mut ids = BTreeMap::new();
    for fragment in &plan.fragments {
        insert_unique(&mut ids, &fragment.id, (), "fragments")?;
        validate_fragment_members(fragment, plan, index, &mut owners)?;
    }
    for operation in &plan.operations {
        for dependency in &operation.dependencies {
            validate_materialization(operation, dependency, &owners)?;
        }
    }
    validate_fragment_graph(plan, &owners)
}

#[derive(Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Hash)]
enum ExecutionUnit<'a> {
    Fragment(&'a FragmentId),
    Operation(&'a OperationId),
}

fn execution_unit<'a>(
    id: &'a OperationId,
    owners: &BTreeMap<&OperationId, &'a SemanticFragment>,
) -> ExecutionUnit<'a> {
    owners
        .get(id)
        .map_or(ExecutionUnit::Operation(id), |fragment| {
            ExecutionUnit::Fragment(&fragment.id)
        })
}

fn validate_fragment_graph(
    plan: &LogicalPlan,
    owners: &BTreeMap<&OperationId, &SemanticFragment>,
) -> Result<(), ContractError> {
    let mut graph = DiGraphMap::<ExecutionUnit<'_>, ()>::new();
    for operation in &plan.operations {
        let target = execution_unit(&operation.id, owners);
        graph.add_node(target);
        for dependency in &operation.dependencies {
            let source = execution_unit(dependency, owners);
            if source != target {
                graph.add_edge(source, target, ());
            }
        }
    }
    toposort(&graph, None).map(|_| ()).map_err(|_| {
        ContractError::new(
            ContractErrorCode::InvalidFragment,
            "fragments",
            "delegated fragments must form an acyclic execution graph",
        )
    })
}

fn validate_fragment_members<'a>(
    fragment: &'a SemanticFragment,
    plan: &LogicalPlan,
    index: &BTreeMap<OperationId, usize>,
    owners: &mut BTreeMap<&'a OperationId, &'a SemanticFragment>,
) -> Result<(), ContractError> {
    if fragment.operations.is_empty()
        || !fragment
            .materialized_outputs
            .is_subset(&fragment.operations)
    {
        return Err(ContractError::new(
            ContractErrorCode::InvalidFragment,
            fragment.id.as_str(),
            "empty fragment or foreign materialized output",
        ));
    }
    for id in &fragment.operations {
        let position = index.get(id).ok_or_else(|| {
            ContractError::new(
                ContractErrorCode::UnknownReference,
                "fragments",
                id.as_str(),
            )
        })?;
        if matches!(
            plan.operations[*position].effect,
            EffectClass::Write | EffectClass::ExternalAction
        ) {
            return Err(ContractError::new(
                ContractErrorCode::UnsupportedEffect,
                "fragments",
                "semantic rewrites cannot enclose writes or external actions",
            ));
        }
        insert_unique(owners, id, fragment, "fragment ownership")?;
    }
    Ok(())
}

fn validate_materialization(
    operation: &LogicalOperation,
    dependency: &OperationId,
    owners: &BTreeMap<&OperationId, &SemanticFragment>,
) -> Result<(), ContractError> {
    if let Some(producer) = owners.get(dependency) {
        let same_fragment = owners
            .get(&operation.id)
            .is_some_and(|consumer| consumer.id == producer.id);
        if !same_fragment && !producer.materialized_outputs.contains(dependency) {
            return Err(ContractError::new(
                ContractErrorCode::InvalidFragment,
                "materialized_outputs",
                "dependency crosses an unmaterialized fragment boundary",
            ));
        }
    }
    Ok(())
}

// Serde collections can normalize duplicate set entries. Validate the authored
// wire shape first so JSON clients and Rust consumers enforce the same contract.
pub(super) fn decode_wire<T: serde::de::DeserializeOwned + schemars::JsonSchema>(
    value: Value,
) -> Result<T, ContractError> {
    let schema = serde_json::to_value(schemars::schema_for!(T)).map_err(malformed)?;
    compile_schema(&schema, "wire_schema")?
        .validate(&value)
        .map_err(malformed)?;
    serde_json::from_value(value).map_err(malformed)
}
