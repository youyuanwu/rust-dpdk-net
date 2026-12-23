use super::{Args, Backend, Protocol};
use clap::ValueEnum;
use dpdk_net::Result;
use hdrhistogram::Histogram;
use nix::time::ClockId;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

fn cpu_time(clocks: &[ClockId]) -> Result<Duration> {
    clocks.iter().try_fold(Duration::ZERO, |sum, clock| {
        Ok(sum + Duration::from(clock.now()?))
    })
}

pub(super) struct Samples {
    pub start: Instant,
    pub bytes: Vec<u64>,
    latency: Histogram<u64>,
    server_cpu: Duration,
    client_cpu: Duration,
}

impl Samples {
    pub fn new(args: Args) -> Result<Self> {
        let flows = if args.protocol == Protocol::Idle {
            0
        } else {
            args.connections
        };
        Ok(Self {
            start: Instant::now(),
            bytes: vec![0; flows.into()],
            latency: Histogram::new(3)?,
            server_cpu: Duration::ZERO,
            client_cpu: Duration::ZERO,
        })
    }

    pub fn begin(&mut self, clocks: &[ClockId]) -> Result<()> {
        self.bytes.fill(0);
        self.latency.reset();
        self.server_cpu = cpu_time(clocks)?;
        self.client_cpu = ClockId::CLOCK_THREAD_CPUTIME_ID.now()?.into();
        self.start = Instant::now();
        Ok(())
    }

    pub fn echo(&mut self, index: usize, sent: Instant, len: usize) -> Result<()> {
        // Exclude echoes crossing the warmup boundary.
        if sent >= self.start {
            self.latency.record(sent.elapsed().as_nanos() as u64)?;
            self.bytes[index] += len as u64;
        }
        Ok(())
    }

    pub fn report(
        &self,
        args: Args,
        clocks: &[ClockId],
        interrupts: Option<usize>,
    ) -> Result<Value> {
        let seconds = self.start.elapsed().as_secs_f64();
        let client = Duration::from(ClockId::CLOCK_THREAD_CPUTIME_ID.now()?) - self.client_cpu;
        let server = cpu_time(clocks)? - self.server_cpu;
        if let Some(index) = self.bytes.iter().position(|&bytes| bytes == 0) {
            return Err(format!("Flow {index} made no progress during measurement").into());
        }
        let bytes: u64 = self.bytes.iter().sum();
        let mode = (args.backend == Backend::Dpdk).then(|| {
            args.poll_mode
                .unwrap_or_default()
                .to_possible_value()
                .unwrap()
        });
        let mut report = json!({
            "backend": args.backend.to_possible_value().unwrap().get_name(),
            "protocol": args.protocol.to_possible_value().unwrap().get_name(),
            "poll_mode": mode.as_ref().map(|value| value.get_name()),
            "idle_poll_threshold": args.idle_poll_threshold,
            "queues": args.queues,
            "connections": self.bytes.len(),
            "payload_bytes": if self.bytes.is_empty() { 0 } else { args.payload },
            "duration_secs": seconds,
            "server_cpu_percent": 100.0 * server.as_secs_f64() / seconds,
            "client_cpu_percent": 100.0 * client.as_secs_f64() / seconds,
            "rx_interrupts": interrupts,
            "bytes_received": bytes,
            "gbps": bytes as f64 * 8.0 / seconds / 1e9,
        });
        if !self.latency.is_empty() {
            report["requests"] = json!(self.latency.len());
            report["requests_per_sec"] = json!(self.latency.len() as f64 / seconds);
            report["latency_us"] = json!({
                "p50": self.latency.value_at_quantile(0.50) as f64 / 1000.0,
                "p99": self.latency.value_at_quantile(0.99) as f64 / 1000.0,
            });
        }
        Ok(report)
    }
}
