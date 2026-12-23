use super::{driver, rings};
use dpdk_net::api::rte::eth::{RSS_KEY_40, rss_hf};
use dpdk_net_sys::ffi;
use nix::errno::Errno;
use smoltcp::wire::{EthernetFrame, EthernetProtocol, IpProtocol, Ipv4Packet};
use std::ffi::c_int;
use std::ptr;

pub(super) const RETA_SIZE: u16 = 64;
pub(super) const SUPPORTED: u64 =
    rss_hf::NONFRAG_IPV4_TCP | rss_hf::NONFRAG_IPV4_UDP | rss_hf::NONFRAG_IPV6_TCP;

// rte_softrss reads the key as native 32-bit words.
#[repr(align(4))]
struct Key([u8; 40]);

pub(super) struct Rss {
    flags: u64,
    key: Key,
    reta: [u16; RETA_SIZE as usize],
}

impl Default for Rss {
    fn default() -> Self {
        Self {
            flags: 0,
            key: Key(RSS_KEY_40),
            reta: [0; RETA_SIZE as usize],
        }
    }
}

impl Rss {
    pub(super) fn queue(&self, bytes: &[u8]) -> u16 {
        let Ok(frame) = EthernetFrame::new_checked(bytes) else {
            return 0;
        };
        let mut tuple = [0u32; 9];
        let words = match frame.ethertype() {
            EthernetProtocol::Ipv4 => {
                let Ok(ip) = Ipv4Packet::new_checked(frame.payload()) else {
                    return 0;
                };
                let flag = match ip.next_header() {
                    IpProtocol::Tcp => rss_hf::NONFRAG_IPV4_TCP,
                    IpProtocol::Udp => rss_hf::NONFRAG_IPV4_UDP,
                    _ => return 0,
                };
                if self.flags & flag == 0
                    || ip.version() != 4
                    || ip.more_frags()
                    || ip.frag_offset() != 0
                {
                    return 0;
                }
                let Some(ports) = ip.payload().first_chunk() else {
                    return 0;
                };
                tuple[0] = u32::from_be_bytes(ip.src_addr().octets());
                tuple[1] = u32::from_be_bytes(ip.dst_addr().octets());
                tuple[2] = u32::from_be_bytes(*ports);
                3
            }
            // The workspace enables only IPv4 in smoltcp. A plain IPv6 TCP
            // tuple is the two addresses immediately followed by both ports.
            EthernetProtocol::Ipv6 if self.flags & rss_hf::NONFRAG_IPV6_TCP != 0 => {
                let ip = frame.payload();
                if ip.len() < 44 || ip[0] >> 4 != 6 || ip[6] != 6 {
                    return 0;
                }
                for (word, bytes) in tuple.iter_mut().zip(ip[8..44].as_chunks::<4>().0) {
                    *word = u32::from_be_bytes(*bytes);
                }
                9
            }
            _ => return 0,
        };
        let hash = unsafe { ffi::rust_softrss(tuple.as_mut_ptr(), words, self.key.0.as_ptr()) };
        self.reta[hash as usize & (self.reta.len() - 1)]
    }

    unsafe fn set_hash(&mut self, conf: &driver::rte_eth_rss_conf) -> nix::Result<()> {
        if conf.rss_hf & !SUPPORTED != 0 {
            return Err(Errno::EINVAL);
        }
        if !conf.rss_key.is_null() {
            if conf.rss_key_len != 40 {
                return Err(Errno::EINVAL);
            }
            // The application key is borrowed only during configure/update.
            unsafe { ptr::copy_nonoverlapping(conf.rss_key, self.key.0.as_mut_ptr(), 40) };
        }
        self.flags = conf.rss_hf;
        Ok(())
    }
}

pub(super) unsafe fn configure(data: &driver::rte_eth_dev_data) -> nix::Result<Rss> {
    let mut rss = Rss::default();
    if data.nb_rx_queues > 0 {
        for (i, queue) in rss.reta.iter_mut().enumerate() {
            *queue = i as u16 % data.nb_rx_queues;
        }
    }
    unsafe { rss.set_hash(&data.dev_conf.rx_adv_conf.rss_conf)? };
    Ok(rss)
}

pub(super) unsafe extern "C" fn update(
    dev: *mut driver::rte_eth_dev,
    conf: *mut driver::rte_eth_rss_conf,
) -> c_int {
    let Ok(mut rss) = unsafe { rings(dev) }.rss.write() else {
        return -nix::libc::EIO;
    };
    match unsafe { rss.set_hash(&*conf) } {
        Ok(()) => 0,
        Err(err) => -(err as c_int),
    }
}

pub(super) unsafe extern "C" fn query(
    dev: *mut driver::rte_eth_dev,
    conf: *mut driver::rte_eth_rss_conf,
) -> c_int {
    let Ok(rss) = unsafe { rings(dev) }.rss.read() else {
        return -nix::libc::EIO;
    };
    let conf = unsafe { &mut *conf };
    if !conf.rss_key.is_null() {
        if conf.rss_key_len < 40 {
            return -nix::libc::EINVAL;
        }
        unsafe { ptr::copy_nonoverlapping(rss.key.0.as_ptr(), conf.rss_key, 40) };
    }
    conf.rss_key_len = 40;
    conf.rss_hf = rss.flags;
    0
}

pub(super) unsafe extern "C" fn reta_update(
    dev: *mut driver::rte_eth_dev,
    group: *mut driver::rte_eth_rss_reta_entry64,
    size: u16,
) -> c_int {
    if size != RETA_SIZE {
        return -nix::libc::EINVAL;
    }
    let Ok(mut rss) = unsafe { rings(dev) }.rss.write() else {
        return -nix::libc::EIO;
    };
    let group = unsafe { &*group };
    let mut next = rss.reta;
    for (i, slot) in next.iter_mut().enumerate() {
        if group.mask & (1 << i) != 0 {
            if group.reta[i] >= unsafe { (*(*dev).data).nb_rx_queues } {
                return -nix::libc::EINVAL;
            }
            *slot = group.reta[i];
        }
    }
    rss.reta = next;
    0
}

pub(super) unsafe extern "C" fn reta_query(
    dev: *mut driver::rte_eth_dev,
    group: *mut driver::rte_eth_rss_reta_entry64,
    size: u16,
) -> c_int {
    if size != RETA_SIZE {
        return -nix::libc::EINVAL;
    }
    let Ok(rss) = unsafe { rings(dev) }.rss.read() else {
        return -nix::libc::EIO;
    };
    let group = unsafe { &mut *group };
    for (i, slot) in group.reta.iter_mut().enumerate() {
        if group.mask & (1 << i) != 0 {
            *slot = rss.reta[i];
        }
    }
    0
}
