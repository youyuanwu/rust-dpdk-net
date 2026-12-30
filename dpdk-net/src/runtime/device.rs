use super::{PollMode, RxRegistration};
use crate::api::rte::eth::{EthDev, PortId};

/// Packet port and optional separate RX notification source, independent of
/// the worker polling policy. Only the packet port is configured and started.
pub struct DeviceProfile {
    port_id: PortId,
    rx_interrupt_source: Option<PortId>,
    validator: Option<fn(&EthDev, &EthDev) -> crate::Result<()>>,
}

impl From<PortId> for DeviceProfile {
    fn from(port_id: PortId) -> Self {
        Self::new(port_id)
    }
}

impl DeviceProfile {
    /// Use the packet port itself for RX notifications.
    pub fn new(port_id: PortId) -> Self {
        Self {
            port_id,
            rx_interrupt_source: None,
            validator: None,
        }
    }

    /// Return the packet I/O port, which may differ from the RX notification port.
    pub fn port_id(&self) -> PortId {
        self.port_id
    }

    /// Select a separate port for RX notifications, not packet I/O.
    ///
    /// # Safety
    /// When using interrupts, the source must be started with RX interrupts
    /// enabled and map queue IDs one-to-one to the packet port. Guarantee
    /// exclusive interrupt use and keep both ports stable until all workers
    /// and registrations have been released. Hot removal is not supported.
    pub unsafe fn with_rx_interrupt_source(mut self, source: PortId) -> Self {
        self.rx_interrupt_source = Some(source);
        self
    }

    /// Check deployment-specific constraints on the started packet port and
    /// notification source before registering interrupts.
    pub fn with_validator(mut self, validate: fn(&EthDev, &EthDev) -> crate::Result<()>) -> Self {
        self.validator = Some(validate);
        self
    }

    /// Register RX notifications in packet queue order. Busy mode does not
    /// query or register either port.
    ///
    /// # Safety
    /// Uphold [`PollMode::register_port`]'s ownership and lifetime requirements
    /// for the selected notification source.
    pub unsafe fn register_interrupts(
        &self,
        mode: PollMode,
    ) -> crate::Result<Option<Vec<RxRegistration>>> {
        if mode == PollMode::Busy {
            return Ok(None);
        }
        let data = EthDev::new(self.port_id);
        let source = EthDev::new(self.rx_interrupt_source.unwrap_or(self.port_id));
        if data.port_id() != source.port_id() {
            let queues = data.info()?.nb_rx_queues;
            if source.info()?.nb_rx_queues != queues {
                return Err(format!(
                    "RX interrupt port {} does not match port {} RX queue count {queues}",
                    source.port_id(),
                    self.port_id
                )
                .into());
            }
        }
        if let Some(validate) = self.validator {
            validate(&data, &source)?;
        }
        unsafe { mode.register_port(&source) }
    }
}
