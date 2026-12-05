# dpdk-net-sys

Project-specific DPDK FFI bindings and C wrappers for
[dpdk-net](../dpdk-net/README.md). Bindings are generated from the installed
DPDK headers at build time; this is not a comprehensive DPDK binding crate.

## Requirements

- Linux with DPDK development headers/libraries and `libdpdk` pkg-config metadata.
- A C compiler, pkg-config-compatible tooling and libclang for bindgen.
- Set `LIBCLANG_PATH` if libclang is not found automatically.

DPDK must be installed separately; this crate does not download or build it.
See the repository's [installation guide](../README.md#install-dpdk).

## Example

After initializing DPDK EAL, query the available Ethernet ports:

```rust,no_run
use dpdk_net_sys::ffi;

// EAL must already be initialized and remain alive.
let ports = unsafe { ffi::rte_eth_dev_count_avail() };
println!("Available DPDK ports: {ports}");
```

Raw FFI calls are unsafe: callers own initialization, pointer validity and
resource lifetimes. Prefer `dpdk-net`'s wrappers in application code.