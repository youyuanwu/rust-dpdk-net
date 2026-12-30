// rte Runtime Environment API

/// Environment Abstraction Layer initialization and process configuration.
pub mod eal;

pub mod lcore;

/// Packet buffer pools and their allocation parameters.
pub mod pktmbuf;

/// Ethernet port discovery, configuration and queue setup.
pub mod eth;

pub mod interrupt;

/// Ownership and packet data access for individual DPDK buffers.
pub mod mbuf;

/// Burst I/O on receive and transmit queues.
pub mod queue;

/// Thread registration and CPU affinity helpers.
pub mod thread;
