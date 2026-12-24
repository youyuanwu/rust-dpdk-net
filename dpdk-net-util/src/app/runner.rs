//! Application lifetime on the EAL main lcore, from port setup through joins.

use super::coordination::Coordination;
use super::device::AppDevice;
use super::network::{NetworkSetup, SharedNetwork};
use super::worker::WorkerResources;
use super::{DpdkApp, TcpRssProfile};
use crate::WorkerContext;
use dpdk_net::api::rte::lcore::Lcore;
use dpdk_net::runtime::{TcpRssPolicy, UdpRssPolicy};
use smoltcp::wire::EthernetAddress;
use std::future::Future;
use std::sync::Arc;
use tracing::info;

/// Unlaunched interrupt registrations must also drop before the port.
pub(super) struct AppRunner {
    pub(super) shared: Arc<SharedState>,
    workers: Vec<WorkerResources>,
    device: AppDevice,
}

impl AppRunner {
    pub(super) fn new(app: DpdkApp) -> dpdk_net::Result<Self> {
        assert!(
            Lcore::current().is_some_and(|lcore| lcore.is_main()),
            "DpdkApp::run must be called on the EAL main lcore"
        );
        let ip = app
            .ip_addr
            .expect("IP address not set. Call ip() before run()");
        let gateway = app
            .gateway
            .expect("Gateway not set. Call gateway() before run()");
        let lcores: Vec<_> = Lcore::all().collect();
        let queues = u16::try_from(lcores.len())?;
        assert!(
            queues > 0,
            "No lcores available. Ensure EAL is initialized with -l flag."
        );

        let arp_queue = app.arp_queue.resolve(queues)?;
        if matches!(app.tcp_active_open_rss, Some(TcpRssProfile::NetvscMana(_)))
            && (queues != 2 || app.udp_client_rss)
        {
            return Err("NetVSC/MANA TCP RSS requires two queues and TCP-only RSS".into());
        }
        let port_id = app.port_id;
        info!(num_lcores = queues, port_id, %ip, %gateway, "DpdkApp starting");
        let device = AppDevice::open(&app, queues);
        let mac = EthernetAddress(device.port().mac_addr()?.addr_bytes);
        info!(?mac, %ip, %gateway, queues, "Ethernet device configured");

        let setup = NetworkSetup {
            port_id,
            pool: device.pool.clone(),
            mac,
            ip,
            gateway,
            lcores,
            arp_queue,
            enable_time: app.enable_time,
            // SAFETY: We exclusively own the started port until all registrations
            // have been dropped, including on setup failure or partial launch.
            interrupts: unsafe { app.poll_mode.register_port(device.port())? },
            fragments: None,
            tcp_rss: match app.tcp_active_open_rss {
                Some(TcpRssProfile::NetvscMana(vf)) => {
                    Some(TcpRssPolicy::query_netvsc_mana(port_id, vf, ip)?)
                }
                Some(TcpRssProfile::Virtio) if queues > 1 => {
                    Some(TcpRssPolicy::query(port_id, ip, queues)?)
                }
                _ => None,
            },
            udp_rss: if app.udp_client_rss && queues > 1 {
                Some(UdpRssPolicy::query(port_id, ip, queues)?)
            } else {
                None
            },
        };
        let (shared, workers) = SharedState::prepare(setup)?;
        Ok(Self {
            shared,
            workers,
            device,
        })
    }

    pub(super) fn run<F, Fut>(mut self, server: F) -> dpdk_net::Result<()>
    where
        F: Fn(WorkerContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + 'static,
    {
        let result = launch_workers(self.shared, self.workers, server);
        info!("All workers finished, cleaning up");
        result.and(self.device.close())?;
        info!("DpdkApp shutdown complete");
        Ok(())
    }
}

/// The only application state shared across lcores. Port teardown stays on
/// the main lcore; cancellation also stops new TCP and UDP reservations.
pub(super) struct SharedState {
    pub(super) network: SharedNetwork,
    pub(super) coordination: Coordination,
}

impl SharedState {
    fn prepare(setup: NetworkSetup) -> dpdk_net::Result<(Arc<Self>, Vec<WorkerResources>)> {
        let (network, workers) = setup.prepare()?;
        let shared = Arc::new(Self {
            network,
            coordination: Coordination::new(workers.len()),
        });
        Ok((shared, workers))
    }

    pub(super) fn cancel(&self) {
        self.coordination.cancel();
        self.network.close_admission();
    }

    pub(super) fn fail(&self, message: String) {
        self.coordination.fail(message);
        self.network.close_admission();
    }
}

/// Prepare and run the queues without taking ownership of their port. The caller
/// keeps the device alive until all launched lcores and the final callback exit.
#[cfg(test)]
pub(super) fn run_workers<F, Fut>(setup: NetworkSetup, server: F) -> dpdk_net::Result<()>
where
    F: Fn(WorkerContext) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ()> + 'static,
{
    let (shared, workers) = SharedState::prepare(setup)?;
    launch_workers(shared, workers, server)
}

fn launch_workers<F, Fut>(
    shared: Arc<SharedState>,
    mut workers: Vec<WorkerResources>,
    server: F,
) -> dpdk_net::Result<()>
where
    F: Fn(WorkerContext) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ()> + 'static,
{
    let main = workers
        .iter()
        .position(|worker| worker.lcore.is_main())
        .ok_or("Main lcore is missing from the worker group")?;
    let main = workers.remove(main);
    let server = Arc::new(server);
    let mut launched = Vec::with_capacity(workers.len());
    for worker in workers {
        let lcore = worker.lcore;
        let state = shared.clone();
        let server = server.clone();
        if let Err(cause) = lcore.launch(move || worker.run(&state, &*server)) {
            shared.fail(cause.to_string());
            break;
        }
        launched.push(lcore);
    }
    if !shared.coordination.is_cancelled() {
        main.run(&shared, &*server);
    }
    // Never wait on an unrelated lcore whose launch returned EBUSY.
    for lcore in launched {
        lcore.wait();
    }
    shared.coordination.result()
}
