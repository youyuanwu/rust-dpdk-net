mod error;
pub use error::{Errno, Result, check_rte_success, rte_errno};

/// Bindings and resource wrappers for the DPDK runtime environment.
pub mod rte;
