//! Project-specific DPDK FFI bindings generated from installed DPDK headers.
//!
//! # Example
//!
//! Initialize EAL before querying ports; callers own DPDK resource lifetimes.
//!
//! ```no_run
//! use dpdk_net_sys::ffi;
//!
//! // EAL must already be initialized and remain alive.
//! let ports = unsafe { ffi::rte_eth_dev_count_avail() };
//! println!("Available DPDK ports: {ports}");
//! ```

pub mod ffi;
