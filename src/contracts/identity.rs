//! Host-assigned identities: opaque, bounded, case-sensitive and never offsets.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

macro_rules! identifiers {
    ($($name:ident),+ $(,)?) => {$ (
        #[doc = concat!("A validated ", stringify!($name), ". No authorization is implied.")]
        #[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize, JsonSchema)]
        #[serde(try_from = "String", into = "String")]
        #[schemars(!try_from, !into)]
        pub struct $name(#[schemars(length(min = 1, max = 128), regex(pattern = r"^[A-Za-z0-9][A-Za-z0-9._:/-]*$"))] String);

        impl $name {
            /// Parse a host-assigned identifier without normalization or truncation.
            pub fn new(value: impl Into<String>) -> Result<Self, super::ContractError> {
                let value = value.into();
                validate_identifier(&value)?;
                Ok(Self(value))
            }

            pub fn as_str(&self) -> &str { &self.0 }
        }

        impl TryFrom<String> for $name {
            type Error = super::ContractError;
            fn try_from(value: String) -> Result<Self, Self::Error> { Self::new(value) }
        }

        impl From<$name> for String {
            fn from(value: $name) -> Self { value.0 }
        }
    )+};
}

fn validate_identifier(value: &str) -> Result<(), super::ContractError> {
    let valid_start = value
        .bytes()
        .next()
        .is_some_and(|b| b.is_ascii_alphanumeric());
    let valid_body = value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"._:/-".contains(&b));
    if !valid_start || !valid_body || value.len() > 128 {
        return Err(super::ContractError::new(
            super::ContractErrorCode::InvalidIdentity,
            "identity",
            "expected 1..128 ASCII identifier characters",
        ));
    }
    Ok(())
}

identifiers!(
    RunId,
    PlanId,
    OperationId,
    SchemaId,
    ScopeId,
    SourceId,
    RevisionId,
    RelationId,
    RowId,
    AdapterId,
    BackendId,
    FragmentId,
    CapabilityId,
    InvocationId,
    ReceiptId,
    OperatorName,
    ProblemId,
    FieldId
);
