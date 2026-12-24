//! vg-core: the frozen cross-crate contract. Every other crate depends on this and nothing else
//! may define a cross-crate type. Changing a public signature here requires an "API change" PR
//! that touches only this crate (see AGENTS.md). Zero external dependencies on purpose.
pub mod addr;
pub mod chart;
pub mod coerce;
pub mod error;
pub mod eval;
pub mod grid;
pub mod job;
pub mod memtable;
pub mod query;
pub mod rowmap;
pub mod styles;
pub mod table;
pub mod value;

pub use addr::*;
pub use chart::{
    AnchorMode, AnchorPoint, Chart, ChartAnchor, ChartGrouping, ChartKind, ChartLoss, ChartMove,
    ChartRef, ChartSeries, ChartSource, ChartValues, SpanMap, EMU_PER_PX,
};
pub use error::{CoreError, Result};
pub use eval::*;
pub use grid::*;
pub use job::*;
pub use memtable::MemTable;
pub use query::*;
pub use rowmap::*;
pub use styles::*;
pub use table::*;
pub use value::*;
pub use vg_datetime::DateSystem;
