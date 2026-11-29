//! Phase 8 thin host adapter, single-owner parity flags, rollback control,
//! developer-only fixture comparison harness, and local NDJSON-RPC stdio transport.

pub mod adapter;
pub mod comparison;
pub mod protocol;
pub mod slices;
pub mod transport;
pub mod ytdlp;

pub use adapter::{HostAdapter, HostAdapterConfig};
pub use comparison::{
    ComparisonConfig, ComparisonReport, FieldDiff, compare_fixture_outputs,
    is_forbidden_comparison_method,
};
pub use protocol::{
    HostError, HostEvent, HostEventEnvelope, HostRequest, HostResponse, method_slice,
};
pub use slices::{BackendOwner, MigrationSlice, SliceChangeReport, SliceOwnershipManager};
pub use transport::{HostWireFrame, run_ndjson_loop};
