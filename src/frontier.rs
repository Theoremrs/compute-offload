//! Provider identity is part of a frontier cost observation, not merely a model label.
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Precision {
    #[default]
    ProviderDefault,
    Float32,
    BFloat16,
    Float16,
    Int8,
    Int4,
    Named(String),
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
pub struct FrontierBindingKey {
    pub model: String,
    pub provider: String,
    pub precision: Precision,
}
