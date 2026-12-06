# E2E Tests with Ansible

End-to-end tests that run against Azure VMs deployed with the Bicep templates.

For manual multi-queue TCP and fixed-peer UDP RSS qualification in an isolated local VM lab, see
[tcp-rss/](tcp-rss/README.md). Those Python tools are not currently wired into CI.

## Prerequisites

```sh
pip install ansible
```

## Setup

1. Deploy VMs:
   ```sh
   cd build && make azure_vm_deploy
   ```

2. Verify inventory:
   ```sh
   ./tests/e2e/inventory.py --list
   ```

## Run Tests

```sh
# Hello world (basic connectivity)
./tests/e2e/run_tests.sh

# Or run specific playbook
./tests/e2e/run_tests.sh playbooks/hello_world.yml
./tests/e2e/run_tests.sh playbooks/test_connectivity.yml

# HTTP server tests with different backends
./tests/e2e/run_tests.sh playbooks/http_server_test.yml                         # DPDK mode (default)
./tests/e2e/run_tests.sh playbooks/http_server_test.yml -e server_mode=tokio       # Tokio multi-threaded
./tests/e2e/run_tests.sh playbooks/http_server_test.yml -e server_mode=tokio-local # Tokio thread-per-core
./tests/e2e/run_tests.sh playbooks/http_server_test.yml -e server_mode=kimojio     # Kimojio (io_uring)

# Direct ansible-playbook usage (from tests/e2e directory)
cd tests/e2e && ansible-playbook playbooks/hello_world.yml -v


# Run full test for all modes
./tests/e2e/run_all_modes.sh

# Generate md.
python3 tests/e2e/generate_benchmark_report.py
cp build/benchmarks/BENCHMARK_COMPARISON.md docs/Bench/Bench-Temp.md
```

## Playbooks

| Playbook | Description |
|----------|-------------|
| `hello_world.yml` | Basic connectivity, OS info |
| `test_connectivity.yml` | Private network ping between VMs |

## Dynamic Inventory

The `inventory.py` script reads VM IPs from:
```
build/docs/azure-deployment-outputs.json
```

This file is created by `make azure_vm_deploy` or `make azure_vm_outputs`.

### Local KVM inventory and readiness

Local e2e playbooks require both `dpdk-vm1` and `dpdk-vm2`. Discovery matches each
domain's management NIC on the `default` libvirt network to DHCP leases by MAC,
not hostname. Missing hosts fail instead of allowing Ansible to skip a play.

CI polls both guests' SSH and cloud-init status with one 600-second deadline,
refreshing management IPs on every attempt. Cloud-init errors fail immediately.
Initial cloud-init networking enables DHCP only on management (`enp0s3`); the
isolated DPDK NIC (`enp0s4`) has its static address from boot and is optional for
network-online. It does not wait for a DHCP server on the data network.
After both guests finish booting, CI reuses one validated JSON inventory for
connectivity, DPDK setup, and HTTP tests.

To use the same readiness check manually:

```sh
export LIBVIRT_DEFAULT_URI=qemu:///system
export E2E_INVENTORY="$(mktemp --suffix=.json)"
python3 tests/e2e/inventory_local.py --wait-ready --timeout 600 > "$E2E_INVENTORY" &&
./tests/e2e/run_tests.sh --local playbooks/setup_dpdk.yml &&
./tests/e2e/run_tests.sh --local playbooks/http_server_test.yml
rm -f -- "$E2E_INVENTORY"
unset E2E_INVENTORY
```

The JSON snapshot uses Ansible's static inventory format, including host variables.
Without `E2E_INVENTORY`, each `--local` invocation snapshots and validates the
current MAC-based inventory before passing it to Ansible. DPDK setup enforces the
expected package version; HTTP tests check both binaries' shared libraries before
launch.

Run the readiness regressions without libvirt or VMs:

```sh
python3 -m unittest discover -s tests/e2e -p 'test_inventory_local.py' -v
```

## Adding New Tests

Create a new playbook in `playbooks/` directory:

```yaml
---
- name: My Test
  hosts: vms
  tasks:
    - name: Run something
      ansible.builtin.shell: echo "test"
```
