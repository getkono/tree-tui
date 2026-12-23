//! Directory-tree data model: a metric-agnostic skeleton plus lazily-computed,
//! cached per-lens metric layers.

mod build;
mod facet;
mod lens;
mod node;
pub mod view;

pub use build::{aggregate, aggregate_code, build_skeleton};
pub use facet::{Facet, Hidden};
pub use lens::{ColumnFormat, ColumnSpec, Lens, Rank, SubKey, Tint};
pub use node::{
    ChurnData, CodeData, LINE_RULE, Layer, NodeId, NodeKind, SortDir, StatusData, Tree, TreeNode,
};
