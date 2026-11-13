//! Regenerate the public v1 schemas: `cargo run --example contract_schemas`.
//! CI compares these files with the generated schemas in planner_contracts.

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let directory = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("spec/schemas");
    for (name, schema) in compute_offload::contracts::wire_schemas() {
        let json = serde_json::to_string_pretty(&schema)? + "\n";
        std::fs::write(directory.join(format!("{name}.json")), json)?;
    }
    Ok(())
}
