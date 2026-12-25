//! Ownership of the started Ethernet port and its backing packet pool.

use super::{DpdkApp, PollMode};
use dpdk_net::api::rte::eth::{
    EthConf, EthDev, EthDevBuilder, RSS_KEY_40, RxQueueConf, TxQueueConf, rss_hf,
};
use dpdk_net::api::rte::pktmbuf::{MemPool, MemPoolConfig};
use std::sync::Arc;
use tracing::{error, info, warn};

const MBUF_HEADROOM: u16 = 128;
pub(super) const MBUF_CAPACITY: usize = 2048;

/// Only a successfully started port belongs to the application. Keep the
/// pool alive until both stop and close have been attempted, even on unwind.
pub(super) struct AppDevice {
    port: Option<EthDev>,
    pub(super) pool: Arc<MemPool>,
}

impl AppDevice {
    pub(super) fn open(app: &DpdkApp, queues: u16) -> Self {
        let port_id = app.device.port_id();
        let reta_size = EthDev::new(port_id)
            .info()
            .expect("Failed to get device info")
            .reta_size;
        let strict_rss =
            queues > 1 && (app.tcp_active_open_rss.is_some() || app.udp_client_rss.is_some());
        if strict_rss && reta_size == 0 {
            if app.tcp_active_open_rss.is_some() {
                panic!("TCP active opens require a qualified RSS-capable device");
            }
            panic!("UDP clients require a qualified RSS-capable device");
        }

        let config = MemPoolConfig::new()
            .num_mbufs(app.mbufs_per_queue * u32::from(queues))
            .data_room_size(MBUF_CAPACITY as u16 + MBUF_HEADROOM);
        let pool =
            Arc::new(MemPool::create("dpdk_app_pool", &config).expect("Failed to create mempool"));

        // Outbound connections depend on predictable reply placement. Unlike
        // best-effort server RSS, they require a known key and verified policy.
        let eth_conf = if strict_rss {
            let mut flags = rss_hf::NONFRAG_IPV4_TCP;
            if app.udp_client_rss.is_some() {
                flags |= rss_hf::NONFRAG_IPV4_UDP;
            }
            let mut conf = EthConf::new().rss_with_hash(flags);
            conf.rss_key = Some(RSS_KEY_40.to_vec());
            conf
        } else if reta_size > 0 && queues > 1 {
            info!(reta_size, "Enabling RSS for multi-queue");
            EthConf::new().rss_with_hash(rss_hf::NONFRAG_IPV4_TCP | rss_hf::NONFRAG_IPV6_TCP)
        } else {
            if queues > 1 {
                warn!(
                    "Device does not support RSS (reta_size=0), multi-queue may not work properly"
                );
            }
            EthConf::new()
        };

        let mut builder = EthDevBuilder::new(port_id)
            .eth_conf(eth_conf)
            .nb_rx_queues(queues)
            .nb_tx_queues(queues)
            .rx_queue_conf(RxQueueConf::new().nb_desc(app.rx_desc))
            .tx_queue_conf(TxQueueConf::new().nb_desc(app.tx_desc));
        if strict_rss {
            builder = builder.strict_rss();
        }
        if app.poll_mode != PollMode::Busy {
            builder = builder.rx_interrupts();
        }
        let port = builder
            .build(&pool)
            .expect("Failed to configure ethernet device");
        Self {
            port: Some(port),
            pool,
        }
    }

    pub(super) fn port(&self) -> &EthDev {
        self.port
            .as_ref()
            .expect("Application device already closed")
    }

    pub(super) fn close(&mut self) -> dpdk_net::Result<()> {
        let Some(port) = self.port.take() else {
            return Ok(());
        };
        let stopped = port.stop();
        let closed = port.close();
        if let Err(cause) = &stopped {
            error!(%cause, "Failed to stop application device");
        }
        if let Err(cause) = &closed {
            error!(%cause, "Failed to close application device");
        }
        stopped.and(closed)?;
        Ok(())
    }
}

impl Drop for AppDevice {
    fn drop(&mut self) {
        // Setup errors and panicking callback destructors skip explicit close.
        // The cleanup path logs both errors without replacing the original one.
        let _ = self.close();
    }
}
