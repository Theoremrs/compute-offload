//! An independent host consuming neutral contracts; no Theorem or Python needed.
//! Fixtures declare a future LOTUS fragment. This example does not execute LOTUS.

use compute_offload::contracts::validate_json;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let plan = validate_json(include_bytes!("../tests/fixtures/planner_contract.json"))?;
    let result =
        plan.validate_result_json(include_bytes!("../tests/fixtures/result_contract.json"))?;
    println!(
        "Validated plan {} revision {}",
        plan.plan().identity.plan.as_str(),
        plan.plan().identity.revision
    );
    println!("Operation order: {:?}", plan.operation_order());
    println!(
        "Preserved {} row identities with {:?} coverage",
        result.lineage.len(),
        result.coverage.scope
    );
    println!("Fixture contract validation only; no semantic backend executed.");
    Ok(())
}
