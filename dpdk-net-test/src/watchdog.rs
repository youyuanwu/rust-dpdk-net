//! Source-defined hard timeouts for native multi-queue tests.

use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::Duration;

pub struct Watchdog {
    cancel: Option<mpsc::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Watchdog {
    pub fn new(timeout: Duration) -> dpdk_net::Result<Self> {
        let (cancel, receiver) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("multiqueue-watchdog".into())
            .spawn(move || match receiver.recv_timeout(timeout) {
                Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => {}
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    eprintln!("Multi-queue test exceeded {timeout:?}; exiting test binary");
                    std::process::exit(1);
                }
            })?;
        Ok(Self {
            cancel: Some(cancel),
            thread: Some(thread),
        })
    }
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        self.cancel.take();
        if let Some(thread) = self.thread.take() {
            thread.join().expect("Multi-queue watchdog panicked");
        }
    }
}
