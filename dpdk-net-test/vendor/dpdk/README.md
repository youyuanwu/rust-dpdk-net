# DPDK driver headers

These files are unmodified from [DPDK v25.11.3](https://github.com/DPDK/dpdk/tree/4f6640ffddd528599c3cb8a62a701a1e4637f046).
The headers retain their copyright notices and are distributed under the
[BSD-3-Clause license](bsd-3-clause.txt).

Ubuntu's `libdpdk-dev` provides the public headers and libraries, but not the
driver SDK. Only the [Rust test PMD](../../src/mock/mod.rs) uses these internal
headers. Its [build script](../../build.rs) generates private Rust bindings and
C wrappers for inline helpers with bindgen. It requires `pkg-config` to report
the exact release in [VERSION](VERSION). It does not fetch or build DPDK.

When updating the [CMake pin](../../../CMakeLists.txt), copy these paths from
the same upstream commit into this directory, keeping their basenames:

- `VERSION`
- `license/bsd-3-clause.txt`
- `drivers/bus/vdev/bus_vdev_driver.h`
- `lib/eal/include/dev_driver.h`
- `lib/ethdev/ethdev_driver.h`
- `lib/ethdev/ethdev_vdev.h`

Update the source link above and run `cargo test -p dpdk-net-test --test mock_pmd_test`.
The test exercises virtual device creation, RSS updates, packet steering, and
interrupt cleanup through ethdev. See [multi-queue testing](../../../docs/Design/MultiQueueTesting.md)
for the transport and application scenarios.
