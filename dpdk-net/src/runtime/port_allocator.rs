const EPHEMERAL_PORT_START: u16 = 49152;
const EPHEMERAL_PORT_COUNT: usize = u16::MAX as usize - EPHEMERAL_PORT_START as usize + 1;

pub(super) struct TcpPortAllocator {
    next: u16,
}

impl TcpPortAllocator {
    pub(super) fn new() -> Self {
        Self {
            next: EPHEMERAL_PORT_START,
        }
    }

    #[cfg(test)]
    pub(super) fn allocate(&mut self, occupied: impl IntoIterator<Item = u16>) -> Option<u16> {
        self.allocate_matching(occupied, |_| true)
    }

    pub(super) fn allocate_matching(
        &mut self,
        occupied: impl IntoIterator<Item = u16>,
        mut eligible: impl FnMut(u16) -> bool,
    ) -> Option<u16> {
        // Snapshot once so exhaustion does not repeatedly scan the socket set.
        let mut used = [false; EPHEMERAL_PORT_COUNT];
        for port in occupied {
            if let Some(index) = port.checked_sub(EPHEMERAL_PORT_START) {
                used[usize::from(index)] = true;
            }
        }
        for _ in 0..EPHEMERAL_PORT_COUNT {
            let port = self.next;
            self.next = port.checked_add(1).unwrap_or(EPHEMERAL_PORT_START);
            if !used[usize::from(port - EPHEMERAL_PORT_START)] && eligible(port) {
                return Some(port);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skips_occupied_ports_and_uses_fresh_ownership() {
        let mut allocator = TcpPortAllocator::new();
        assert_eq!(
            allocator.allocate([0, 80, EPHEMERAL_PORT_START]),
            Some(EPHEMERAL_PORT_START + 1)
        );
        assert_eq!(
            allocator.allocate([EPHEMERAL_PORT_START + 1, EPHEMERAL_PORT_START + 2]),
            Some(EPHEMERAL_PORT_START + 3)
        );
    }

    #[test]
    fn wraps_and_reports_exhaustion() {
        let mut allocator = TcpPortAllocator { next: u16::MAX };
        assert_eq!(allocator.allocate(EPHEMERAL_PORT_START..=u16::MAX), None);
        assert_eq!(
            allocator.allocate(
                (EPHEMERAL_PORT_START..=u16::MAX)
                    .filter(|port| *port != u16::MAX && *port != EPHEMERAL_PORT_START)
            ),
            Some(u16::MAX)
        );
        assert_eq!(
            allocator.allocate((EPHEMERAL_PORT_START + 1)..=u16::MAX),
            Some(EPHEMERAL_PORT_START)
        );
    }
}
