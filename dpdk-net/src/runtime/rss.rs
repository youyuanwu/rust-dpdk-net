use crate::api::rte::eth::{EthDev, rss_hf};
use crate::api::{Errno, Result};
use crate::device::Ipv4TransportRss;
use crate::socket::ConnectError;
use smoltcp::wire::Ipv4Address;
use std::ffi::CStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tracing::error;

/// Immutable reply-placement policy for the qualified QEMU/virtio RSS profile.
///
/// The backend must use QEMU in-process, ordinary Toeplitz RSS without overriding
/// flow rules. Readback cannot establish that deployment contract by itself.
/// Keep device configuration stable for all live and retained closing sockets.
#[derive(Clone)]
pub struct RssPolicy<const FLOW: u64> {
    inner: Arc<Policy>,
}

pub type TcpRssPolicy = RssPolicy<{ rss_hf::NONFRAG_IPV4_TCP }>;
pub type UdpRssPolicy = RssPolicy<{ rss_hf::NONFRAG_IPV4_UDP }>;

#[derive(Clone, PartialEq, Eq)]
struct Snapshot {
    driver: Vec<u8>,
    queues: u16,
    flags: u64,
    key: Vec<u8>,
    reta: Vec<u16>,
}

enum Source {
    Native,
    #[cfg(any(test, feature = "test-utils"))]
    Software,
    #[cfg(test)]
    Injected(Arc<Mutex<Result<Snapshot>>>),
}

struct Policy {
    port: u16,
    address: Ipv4Address,
    snapshot: Snapshot,
    rss: Ipv4TransportRss,
    source: Source,
    query: Mutex<()>,
    invalid: AtomicBool,
}

impl Snapshot {
    fn read(port: u16) -> Result<Self> {
        let device = EthDev::new(port);
        let info = device.info()?;
        if info.driver_name.is_null() {
            return Err(Errno::EOPNOTSUPP);
        }
        let driver = unsafe { CStr::from_ptr(info.driver_name) }
            .to_bytes()
            .to_vec();
        let (flags, key) = device.rss_hash_conf()?;
        Ok(Self {
            driver,
            queues: info.nb_rx_queues,
            flags,
            key,
            reta: device.query_rss_reta()?,
        })
    }

    fn mapping(&self, queues: u16, flow: u64) -> Result<Ipv4TransportRss> {
        let allowed = rss_hf::NONFRAG_IPV4_TCP
            | rss_hf::NONFRAG_IPV6_TCP
            | rss_hf::NONFRAG_IPV4_UDP
            | rss_hf::NONFRAG_IPV6_UDP;
        let supported = self.driver == b"net_virtio"
            || (cfg!(feature = "test-utils") && self.driver == b"net_mock");
        if !supported
            || self.queues != queues
            || self.flags & flow == 0
            || self.flags & !allowed != 0
            || (0..queues).any(|queue| !self.reta.contains(&queue))
        {
            return Err(Errno::EOPNOTSUPP);
        }
        Ipv4TransportRss::new(&self.key, self.reta.clone(), queues)
    }
}

impl<const FLOW: u64> RssPolicy<FLOW> {
    /// Capture effective RSS after device startup, before any worker sockets exist.
    ///
    /// Only `net_virtio` with the documented QEMU in-process backend is supported.
    /// Other PMDs, unreadable settings, incomplete tuples and unreachable queues
    /// fail explicitly. This method never changes NIC configuration.
    pub fn query(port: u16, address: Ipv4Address, queues: u16) -> Result<Self> {
        let snapshot = Snapshot::read(port)?;
        let rss = snapshot.mapping(queues, FLOW)?;
        Ok(Self::create(port, address, snapshot, rss, Source::Native))
    }

    fn create(
        port: u16,
        address: Ipv4Address,
        snapshot: Snapshot,
        rss: Ipv4TransportRss,
        source: Source,
    ) -> Self {
        Self {
            inner: Arc::new(Policy {
                port,
                address,
                snapshot,
                rss,
                source,
                query: Mutex::new(()),
                invalid: AtomicBool::new(false),
            }),
        }
    }

    /// Supply the placement model of an isolated software-steering test.
    ///
    /// This test-only feature is not a native RSS fallback or production
    /// qualification. The fixture must independently steer every reply.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn for_software_test(
        port: u16,
        address: Ipv4Address,
        key: &[u8],
        reta: Vec<u16>,
        queues: u16,
    ) -> Result<Self> {
        let snapshot = Snapshot {
            driver: b"net_virtio".to_vec(),
            queues,
            flags: FLOW,
            key: key.to_vec(),
            reta,
        };
        let rss = snapshot.mapping(queues, FLOW)?;
        Ok(Self::create(port, address, snapshot, rss, Source::Software))
    }

    /// Port, local address, and queue count bound to this policy.
    pub fn domain(&self) -> (u16, Ipv4Address, u16) {
        (
            self.inner.port,
            self.inner.address,
            self.inner.snapshot.queues,
        )
    }

    pub(crate) fn reply_queue(&self, remote: Ipv4Address, remote_port: u16, port: u16) -> u16 {
        self.inner
            .rss
            .queue(remote, self.inner.address, remote_port, port)
    }

    pub(crate) fn check_unchanged(&self) -> std::result::Result<(), ConnectError> {
        let _query = self.inner.query.lock().expect("RSS query lock poisoned");
        if self.inner.invalid.load(Ordering::Acquire) {
            return Err(ConnectError::RssChanged);
        }
        let current = match &self.inner.source {
            Source::Native => Snapshot::read(self.inner.port),
            #[cfg(any(test, feature = "test-utils"))]
            Source::Software => Ok(self.inner.snapshot.clone()),
            #[cfg(test)]
            Source::Injected(value) => value.lock().expect("Test query poisoned").clone(),
        };
        match current {
            Ok(snapshot) if snapshot == self.inner.snapshot => Ok(()),
            result => {
                self.inner.invalid.store(true, Ordering::Release);
                match result {
                    Err(cause) => {
                        error!(port = self.inner.port, flow = FLOW, error = %cause, "RSS readback failed; closing client admission");
                        Err(ConnectError::Device(cause))
                    }
                    Ok(_) => {
                        error!(
                            port = self.inner.port,
                            flow = FLOW,
                            "RSS configuration changed; closing client admission"
                        );
                        Err(ConnectError::RssChanged)
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::rte::eth::RSS_KEY_40;

    fn snapshot() -> Snapshot {
        Snapshot {
            driver: b"net_virtio".to_vec(),
            queues: 2,
            flags: rss_hf::NONFRAG_IPV4_TCP,
            key: RSS_KEY_40.to_vec(),
            reta: vec![1, 0, 1, 0],
        }
    }

    #[test]
    fn reply_order_and_non_round_robin_table_use_the_remote_tuple() {
        let policy = TcpRssPolicy::for_software_test(
            0,
            Ipv4Address::new(161, 142, 100, 80),
            &RSS_KEY_40,
            vec![1, 0, 1, 0],
            2,
        )
        .unwrap();
        // Published reverse-tuple hash 0x51ccc178 selects RETA entry zero.
        assert_eq!(
            policy.reply_queue(Ipv4Address::new(66, 9, 149, 187), 2794, 1766),
            1
        );
        let mut bad = snapshot();
        bad.flags |= rss_hf::IPV4;
        assert!(bad.mapping(2, rss_hf::NONFRAG_IPV4_TCP).is_err());
        assert!(snapshot().mapping(3, rss_hf::NONFRAG_IPV4_TCP).is_err());
        assert!(snapshot().mapping(2, rss_hf::NONFRAG_IPV4_UDP).is_err());
        let mut udp = snapshot();
        udp.flags = rss_hf::NONFRAG_IPV4_UDP;
        assert!(udp.mapping(2, rss_hf::NONFRAG_IPV4_UDP).is_ok());
        assert!(udp.mapping(2, rss_hf::NONFRAG_IPV4_TCP).is_err());
        udp.flags |= rss_hf::NONFRAG_IPV4_TCP;
        assert!(udp.mapping(2, rss_hf::NONFRAG_IPV4_TCP).is_ok());
    }

    #[test]
    fn changed_and_failed_readback_invalidate_all_policy_clones() {
        changed_readback::<{ rss_hf::NONFRAG_IPV4_TCP }>();
        changed_readback::<{ rss_hf::NONFRAG_IPV4_UDP }>();
    }

    fn changed_readback<const FLOW: u64>() {
        for fail in [false, true] {
            let mut expected = snapshot();
            expected.flags = FLOW;
            let current = Arc::new(Mutex::new(Ok(expected.clone())));
            let policy = RssPolicy::<FLOW>::create(
                0,
                Ipv4Address::new(192, 0, 2, 1),
                expected.clone(),
                expected.mapping(2, FLOW).unwrap(),
                Source::Injected(current.clone()),
            );
            let other = policy.clone();
            policy.check_unchanged().unwrap();
            *current.lock().unwrap() = if fail {
                Err(Errno::EIO)
            } else {
                let mut changed = expected;
                changed.reta.swap(0, 1);
                Ok(changed)
            };
            assert_eq!(
                policy.check_unchanged(),
                Err(if fail {
                    ConnectError::Device(Errno::EIO)
                } else {
                    ConnectError::RssChanged
                })
            );
            assert_eq!(other.check_unchanged(), Err(ConnectError::RssChanged));
        }
    }
}
