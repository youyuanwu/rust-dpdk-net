//! DPDK devices and bounded ARP-reply transport for smoltcp.
//!
//! This module provides:
//! - [`DpdkDevice`]: A smoltcp `Device` implementation backed by DPDK RX/TX queues
//! - [`ArpFanout`]: Single-producer reply distribution without a shared neighbor cache
//! - [`Ipv4Reassembler`]: Bounded reassembly for explicitly configured devices
//! - [`Ipv4FragmentDispatch`]: Bounded delivery using an explicit TCP RSS mapping
//!
//! # Multi-Queue ARP Sharing
//!
//! When using multiple RX queues with RSS, ARP replies may arrive on a different
//! queue than the one needing the MAC address. [`ArpFanout`] distributes actual
//! replies to each stack's normal receive path, preserving validation and expiry.
//!
//! # Usage Pattern
//!
//! 1. Create endpoints with [`ArpFanout::new`] or [`ArpFanout::with_producer`]
//! 2. Move each endpoint into its matching [`DpdkDevice::with_arp_fanout`]
//! 3. Keep the selected producer polling to distribute new wire replies
//! 4. Check [`DpdkDevice::arp_stats`] for drops and unexpected queue placement

mod arp;
mod dpdk_device;
mod inbox;
mod ipv4_dispatch;
mod ipv4_reassembly;

pub use arp::{ARP_INBOX_CAPACITY, ArpFanout, ArpStats};
pub use dpdk_device::*;
pub use ipv4_dispatch::{
    Ipv4FragmentConfig, Ipv4FragmentDispatch, Ipv4FragmentStats, Ipv4TcpRss, Ipv4TransportRss,
};
pub use ipv4_reassembly::{
    Ipv4Reassembler, Ipv4ReassemblyConfig, Ipv4ReassemblyError, Ipv4ReassemblyStats,
};
