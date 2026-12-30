//! Bounded IPv4/TCP reassembly for explicitly configured ingress domains.

use std::fmt;
use std::ops::Range;
use std::ptr::NonNull;
use std::sync::Arc;

use arrayvec::ArrayVec;
use dpdk_net_sys::ffi;
use smoltcp::wire::{
    EthernetAddress, EthernetFrame, EthernetProtocol, IpProtocol, Ipv4Address, Ipv4Packet,
    TcpPacket,
};

use crate::api::Errno;
use crate::api::rte::{mbuf::Mbuf, pktmbuf::MemPool};

const ETHERNET_LEN: usize = 14;
const IPV4_LEN: usize = 20;
const MAX_FRAGMENTS: usize = ffi::RUST_IP_FRAG_MAX_FRAG as usize;

/// Explicit limits for one ingress domain's IPv4/TCP reassembler.
#[derive(Clone, Copy, Debug)]
pub struct Ipv4ReassemblyConfig {
    /// Maximum number of datagrams tracked at once, including invalidated assemblies.
    pub max_datagrams: u32,
    /// Maximum fragments per datagram, bounded by the DPDK build's fragment limit.
    pub max_fragments: usize,
    /// Maximum complete IPv4 length, including its header.
    pub max_packet_len: usize,
    /// Retained mbuf allocation bytes, including pool object headers/trailers.
    /// Table/ledger memory is separately bounded by `max_datagrams`.
    pub max_retained_bytes: usize,
    /// Do not retain another fragment if fewer free pool objects remain.
    pub reserve_mbufs: u32,
    /// DPDK expires an assembly when elapsed milliseconds exceed this value.
    pub timeout_ms: u64,
}

impl Ipv4ReassemblyConfig {
    /// Check the limits independently of the packet pool and return `EINVAL` if invalid.
    pub fn validate(&self) -> crate::api::Result<()> {
        if self.max_datagrams == 0
            || self
                .max_datagrams
                .div_ceil(4)
                .checked_next_power_of_two()
                .and_then(|buckets| buckets.checked_mul(8))
                .is_none()
            || !(2..=MAX_FRAGMENTS).contains(&self.max_fragments)
            || !(40..=usize::from(u16::MAX)).contains(&self.max_packet_len)
            || self.max_retained_bytes == 0
            || self.timeout_ms == 0
            || self.reserve_mbufs == 0
        {
            return Err(Errno::EINVAL);
        }
        Ok(())
    }

    /// Validate pool-dependent limits before launching application workers.
    pub fn validate_for_pool(&self, pool: &MemPool) -> crate::api::Result<()> {
        self.validate()?;
        if self.reserve_mbufs >= unsafe { (*pool.as_ptr()).size } {
            return Err(Errno::EINVAL);
        }
        Ok(())
    }
}

/// Admission, completion and expiry counters for one reassembly table.
#[derive(Clone, Copy, Debug, Default)]
pub struct Ipv4ReassemblyStats {
    /// Fragments handed to DPDK, not proof that its table retained them.
    pub accepted: u64,
    /// Fragment submissions that returned an error.
    pub rejected: u64,
    /// Datagrams successfully assembled into complete Ethernet frames.
    pub completed: u64,
    /// Expired admission records, including invalidated assemblies.
    pub expired: u64,
}

/// Reason a fragment or an assembly could not be processed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ipv4ReassemblyError {
    /// The fragment is not an exclusively owned direct mbuf from the configured pool.
    InvalidBuffer,
    /// An IPv4 fragment has malformed headers, lengths or offsets.
    InvalidFragment,
    /// The packet is not fragmented IPv4/TCP without IP options.
    UnsupportedFragment,
    /// The fragment does not target this ingress domain's local addresses.
    WrongDestination,
    /// The clock moved backwards or the expiry timestamp would overflow.
    InvalidTimestamp,
    /// The table cannot admit another datagram.
    DatagramLimit,
    /// The assembly would exceed the fragment count limit.
    FragmentLimit,
    /// The packet length or retained allocation would exceed its byte budget.
    ByteLimit,
    /// Keeping the fragment would dip into the pool's reserved mbufs.
    PoolReserve,
    /// Fragments conflict with each other or the assembly was already invalidated.
    ConflictingFragments,
    /// Storage for the completed frame could not be allocated.
    AllocationFailed,
    /// DPDK's reassembly result did not match the tracked fragments.
    EngineFailure,
}

impl fmt::Display for Ipv4ReassemblyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidBuffer => "fragment must exclusively own one direct mbuf from this pool",
            Self::InvalidFragment => "invalid IPv4 fragment",
            Self::UnsupportedFragment => "only fragmented IPv4/TCP without IP options is supported",
            Self::WrongDestination => "fragment is not addressed to this ingress domain",
            Self::InvalidTimestamp => "reassembly timestamps must be monotonic and not overflow",
            Self::DatagramLimit => "reassembly datagram limit reached",
            Self::FragmentLimit => "reassembly fragment count limit reached",
            Self::ByteLimit => "reassembly byte limit exceeded",
            Self::PoolReserve => "retaining fragment would violate the packet pool reserve",
            Self::ConflictingFragments => "conflicting or invalidated fragment assembly",
            Self::AllocationFailed => "completed packet allocation failed",
            Self::EngineFailure => "DPDK did not produce the expected complete packet",
        })
    }
}

impl std::error::Error for Ipv4ReassemblyError {}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Key {
    source: Ipv4Address,
    destination: Ipv4Address,
    identification: u16,
}

struct Fragment {
    key: Key,
    range: Range<usize>,
    more: bool,
}

struct Entry {
    key: Key,
    started_ms: u64,
    ranges: ArrayVec<Range<usize>, MAX_FRAGMENTS>,
    total_len: Option<usize>,
    retained_bytes: usize,
    invalid: bool,
}

impl Entry {
    fn validate(
        &self,
        fragment: &Fragment,
        max_fragments: usize,
    ) -> Result<(), Ipv4ReassemblyError> {
        use Ipv4ReassemblyError as Error;
        if self.invalid {
            return Err(Error::ConflictingFragments);
        }
        if self.ranges.len() == max_fragments {
            return Err(Error::FragmentLimit);
        }
        if self
            .ranges
            .iter()
            .any(|range| range.start < fragment.range.end && fragment.range.start < range.end)
            || self.total_len.is_some_and(|total| {
                fragment.range.end > total || (!fragment.more && fragment.range.end != total)
            })
            || (!fragment.more
                && self
                    .ranges
                    .iter()
                    .any(|range| range.end > fragment.range.end))
        {
            return Err(Error::ConflictingFragments);
        }
        Ok(())
    }

    fn complete_len(&self) -> Option<usize> {
        let total = self.total_len?;
        (self.ranges.iter().map(|range| range.len()).sum::<usize>() == total).then_some(total)
    }
}

/// Single-owner reassembly state for one local Ethernet/IPv4 receive domain.
///
/// The pool is retained until DPDK has released every fragment. Inputs must
/// exclusively own a single direct mbuf from that pool. Returned frames are
/// contiguous and owned by the caller; normalization temporarily allocates at
/// most one frame of `max_packet_len + 14` bytes in addition to retained mbufs.
///
/// This does not select a TCP worker or enable fragment support on `DpdkDevice`.
pub struct Ipv4Reassembler {
    table: NonNull<ffi::rte_ip_frag_tbl>,
    death_row: ffi::rte_ip_frag_death_row,
    pool: Arc<MemPool>,
    config: Ipv4ReassemblyConfig,
    local_mac: EthernetAddress,
    local_ip: Ipv4Address,
    entries: Vec<Entry>,
    retained_bytes: usize,
    last_ms: u64,
    stats: Ipv4ReassemblyStats,
}

impl Ipv4Reassembler {
    /// Maximum fragments per datagram supported by the installed DPDK headers.
    pub const MAX_FRAGMENTS: usize = MAX_FRAGMENTS;

    /// Allocate a reassembly table for one unicast MAC and IPv4 address using the given pool.
    pub fn new(
        pool: Arc<MemPool>,
        local_mac: EthernetAddress,
        local_ip: Ipv4Address,
        config: Ipv4ReassemblyConfig,
    ) -> crate::api::Result<Self> {
        config.validate_for_pool(&pool)?;
        let buckets = config.max_datagrams.div_ceil(4).next_power_of_two();
        if !local_mac.is_unicast()
            || local_ip.is_unspecified()
            || local_ip.is_multicast()
            || local_ip.is_broadcast()
        {
            return Err(Errno::EINVAL);
        }
        let mut entries = Vec::new();
        entries
            .try_reserve_exact(config.max_datagrams as usize)
            .map_err(|_| Errno::ENOMEM)?;
        let table = NonNull::new(unsafe {
            ffi::rte_ip_frag_table_create(buckets, 4, config.max_datagrams, config.timeout_ms, -1)
        })
        .ok_or(Errno::ENOMEM)?;
        Ok(Self {
            table,
            // A zero count makes every null death-row slot inactive.
            death_row: unsafe { std::mem::zeroed() },
            pool,
            config,
            local_mac,
            local_ip,
            entries,
            retained_bytes: 0,
            last_ms: 0,
            stats: Ipv4ReassemblyStats::default(),
        })
    }

    /// Return cumulative counters for this table.
    pub fn stats(&self) -> Ipv4ReassemblyStats {
        self.stats
    }

    /// Count admission records still held, including invalidated assemblies awaiting expiry.
    pub fn pending_datagrams(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn next_expiry_ms(&self) -> Option<u64> {
        // expire() uses a strict greater-than comparison.
        let first = self.entries.iter().map(|entry| entry.started_ms).min()?;
        Some((first + self.config.timeout_ms).saturating_add(1))
    }

    /// Return the current allocation charge for retained mbufs in bytes.
    pub fn retained_bytes(&self) -> usize {
        self.retained_bytes
    }

    /// Consume one fragment, returning only a complete normalized Ethernet frame.
    /// `now_ms` must use the same monotonic millisecond clock as `expire`.
    pub fn push(
        &mut self,
        packet: Mbuf,
        now_ms: u64,
    ) -> Result<Option<Vec<u8>>, Ipv4ReassemblyError> {
        let result = self.push_inner(packet, now_ms);
        if result.is_err() {
            self.stats.rejected += 1;
        }
        result
    }

    fn push_inner(
        &mut self,
        packet: Mbuf,
        now_ms: u64,
    ) -> Result<Option<Vec<u8>>, Ipv4ReassemblyError> {
        use Ipv4ReassemblyError as Error;
        self.expire(now_ms)?;
        let charged = unsafe { ffi::rust_ip_frag_mbuf_size(packet.as_ptr(), self.pool.as_ptr()) };
        let charged = usize::try_from(charged).map_err(|_| Error::ByteLimit)?;
        if charged == 0 {
            return Err(Error::InvalidBuffer);
        }
        let fragment = self.parse(packet.data())?;
        let index = self
            .entries
            .iter()
            .position(|entry| entry.key == fragment.key);
        if let Some(index) = index {
            if let Err(error) = self.entries[index].validate(&fragment, self.config.max_fragments) {
                self.entries[index].invalid = true;
                return Err(error);
            }
        } else if self.entries.len() == self.config.max_datagrams as usize {
            return Err(Error::DatagramLimit);
        }
        let retained_bytes = self
            .retained_bytes
            .checked_add(charged)
            .filter(|bytes| *bytes <= self.config.max_retained_bytes)
            .ok_or(Error::ByteLimit)?;
        if self.pool.avail_count() < self.config.reserve_mbufs {
            return Err(Error::PoolReserve);
        }
        let index = match index {
            Some(index) => index,
            None => {
                self.entries.push(Entry {
                    key: fragment.key,
                    started_ms: now_ms,
                    ranges: ArrayVec::new(),
                    total_len: None,
                    retained_bytes: 0,
                    invalid: false,
                });
                self.entries.len() - 1
            }
        };
        let entry = &mut self.entries[index];
        if !fragment.more {
            entry.total_len = Some(fragment.range.end);
        }
        entry.ranges.push(fragment.range);
        entry.retained_bytes += charged;
        self.retained_bytes = retained_bytes;
        let expected_len = entry
            .complete_len()
            .map(|len| ETHERNET_LEN + IPV4_LEN + len);

        // DPDK consumes the mbuf on every outcome, including a null result.
        let submitted = packet.into_raw();
        let completed = unsafe {
            ffi::rust_ipv4_frag_reassemble(
                self.table.as_ptr(),
                &mut self.death_row,
                submitted,
                now_ms,
            )
        };
        let rejected = self.death_row.row[..self.death_row.cnt as usize].contains(&submitted);
        self.free_death_row();
        self.stats.accepted += 1;
        let Some(completed) = (unsafe { Mbuf::from_raw(completed) }) else {
            if expected_len.is_some() || rejected {
                // Retrying a failed insertion could create a native entry with
                // a later deadline than this admission record.
                self.entries[index].invalid = true;
                return Err(Error::EngineFailure);
            }
            // Null also covers engine failures; retain conservative accounting
            // and the original deadline rather than claim a successful insert.
            return Ok(None);
        };
        self.retained_bytes -= self.entries.swap_remove(index).retained_bytes;
        let expected_len = expected_len.ok_or(Error::EngineFailure)?;
        let frame = self.normalize(&completed, expected_len)?;
        self.stats.completed += 1;
        Ok(Some(frame))
    }

    fn parse(&self, bytes: &[u8]) -> Result<Fragment, Ipv4ReassemblyError> {
        use Ipv4ReassemblyError as Error;
        let ethernet = EthernetFrame::new_checked(bytes).map_err(|_| Error::InvalidFragment)?;
        if ethernet.ethertype() != EthernetProtocol::Ipv4 {
            return Err(Error::UnsupportedFragment);
        }
        let ip = Ipv4Packet::new_checked(ethernet.payload()).map_err(|_| Error::InvalidFragment)?;
        if ip.version() != 4 || !ip.verify_checksum() {
            return Err(Error::InvalidFragment);
        }
        if ip.header_len() != IPV4_LEN as u8
            || ip.next_header() != IpProtocol::Tcp
            || (!ip.more_frags() && ip.frag_offset() == 0)
        {
            return Err(Error::UnsupportedFragment);
        }
        if ethernet.dst_addr() != self.local_mac || ip.dst_addr() != self.local_ip {
            return Err(Error::WrongDestination);
        }
        let start = usize::from(ip.frag_offset());
        let length = ip.payload().len();
        let end = start + length;
        if ip.dont_frag()
            || bytes[ETHERNET_LEN + 6] & 0x80 != 0
            || length == 0
            || (ip.more_frags() && !length.is_multiple_of(8))
            || end > self.config.max_packet_len - IPV4_LEN
            || ip.src_addr().is_unspecified()
            || ip.src_addr().is_multicast()
            || ip.src_addr().is_broadcast()
        {
            return Err(Error::InvalidFragment);
        }
        Ok(Fragment {
            key: Key {
                source: ip.src_addr(),
                destination: ip.dst_addr(),
                identification: ip.ident(),
            },
            range: start..end,
            more: ip.more_frags(),
        })
    }

    fn normalize(
        &self,
        packet: &Mbuf,
        expected_len: usize,
    ) -> Result<Vec<u8>, Ipv4ReassemblyError> {
        use Ipv4ReassemblyError as Error;
        if packet.pkt_len() != expected_len {
            return Err(Error::EngineFailure);
        }
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(expected_len)
            .map_err(|_| Error::AllocationFailed)?;
        bytes.resize(expected_len, 0);
        if unsafe {
            ffi::rust_pktmbuf_copy_packet(packet.as_ptr(), bytes.as_mut_ptr(), expected_len as u32)
        } != 0
        {
            return Err(Error::EngineFailure);
        }
        let mut ip = Ipv4Packet::new_unchecked(&mut bytes[ETHERNET_LEN..]);
        ip.set_total_len((expected_len - ETHERNET_LEN) as u16);
        ip.set_more_frags(false);
        ip.set_frag_offset(0);
        ip.fill_checksum();
        TcpPacket::new_checked(ip.payload_mut()).map_err(|_| Error::InvalidFragment)?;
        Ok(bytes)
    }

    /// Expire pending and invalidated assemblies, including when RX is idle.
    pub fn expire(&mut self, now_ms: u64) -> Result<(), Ipv4ReassemblyError> {
        if now_ms < self.last_ms || now_ms.checked_add(self.config.timeout_ms).is_none() {
            return Err(Ipv4ReassemblyError::InvalidTimestamp);
        }
        self.last_ms = now_ms;
        // One expiry call can fill the finite death row before all entries have
        // been removed. Drain and repeat before releasing admission accounting.
        loop {
            unsafe {
                ffi::rte_ip_frag_table_del_expired_entries(
                    self.table.as_ptr(),
                    &mut self.death_row,
                    now_ms,
                );
            }
            let freed = self.death_row.cnt;
            self.free_death_row();
            if freed == 0 {
                break;
            }
        }
        self.entries.retain(|entry| {
            if now_ms - entry.started_ms > self.config.timeout_ms {
                self.retained_bytes -= entry.retained_bytes;
                self.stats.expired += 1;
                false
            } else {
                true
            }
        });
        Ok(())
    }

    fn free_death_row(&mut self) {
        unsafe { ffi::rte_ip_frag_free_death_row(&mut self.death_row, 0) };
    }
}

impl Drop for Ipv4Reassembler {
    fn drop(&mut self) {
        self.free_death_row();
        unsafe { ffi::rte_ip_frag_table_destroy(self.table.as_ptr()) };
    }
}
