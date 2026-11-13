# Compute Offload coding standards

Adopted 2026-11-13 for new and materially changed first-party code.

Use the rule IDs in [the supplied Theorem-derived standards](docs/reference/platinum-coding-standards.md), with this scope mapping:

- Requirements, data-oriented design, typed boundaries, Rust, ownership, bounded work, trust, dependencies, verification and review apply to this library.
- Compute Offload owns canonical computation contracts and transformations. Hosts own credentials, application policy and live resource admission. Backend libraries own their supported execution mechanisms.
- Platinum, browser, tab, GPUI, Servo and media-specific prescriptions are not requirements for this crate. Apply their general ownership and lifecycle principles only where the actual library workload requires them.
- Existing behavior is not certified by adoption. Keep unrelated gaps visible without rewriting them as part of a scoped change.

The [architecture baseline](docs/architecture.md) specifies the target system. Its delivery ledger records implementation evidence separately from requirements. Repository instructions and explicit user requests govern workflow and authorization; the supplied documents are engineering inputs, not independent authorization to deploy services or migrate Theorem.
