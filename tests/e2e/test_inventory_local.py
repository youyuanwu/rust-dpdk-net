import io
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import inventory_local


MACS = {"vm1": "52:54:00:00:00:01", "vm2": "52:54:00:00:00:02"}
ADDRESSES = {"vm1": "192.168.122.10", "vm2": "192.168.122.11"}


def lease(mac, address, hostname="-"):
    return f"2026-12-06 06:00:00 {mac} ipv4 {address}/24 {hostname} -\n"


def leases(addresses):
    return "".join(lease(MACS[vm], address) for vm, address in addresses.items())


class InventoryTests(unittest.TestCase):
    def test_discovery_uses_management_macs_not_boot_hostnames(self):
        def domain(vm):
            return subprocess.CompletedProcess([], 0, stdout=f"""
                <domain><devices>
                  <interface><mac address="52:54:00:00:ff:ff"/>
                    <source network="dpdk-data-net"/></interface>
                  <interface><mac address="{MACS[vm]}"/>
                    <source network="default"/></interface>
                </devices></domain>
            """)

        output = (
            lease(MACS["vm1"].upper(), ADDRESSES["vm1"], "ubuntu")
            + lease(MACS["vm2"], ADDRESSES["vm2"])
            + lease("52:54:00:00:ff:ff", "10.0.1.4", "dpdk-vm1")
        )
        with patch.object(inventory_local, "run_command", side_effect=[
            domain("vm1"), domain("vm2"), subprocess.CompletedProcess([], 0, stdout=output),
        ]):
            inventory = inventory_local.load_inventory()
        self.assertEqual(inventory["vms"]["hosts"], ["vm1", "vm2"])
        self.assertEqual(
            {vm: variables["ansible_host"] for vm, variables in inventory["_meta"]["hostvars"].items()},
            ADDRESSES,
        )

    def test_missing_vm_cannot_produce_partial_inventory(self):
        with patch.object(inventory_local, "get_management_macs", return_value=MACS), \
                patch.object(inventory_local, "get_dhcp_leases", return_value=leases({"vm2": ADDRESSES["vm2"]})):
            with self.assertRaisesRegex(ValueError, "Missing management IPv4 leases for: vm1"):
                inventory_local.load_inventory()

    def test_readiness_refreshes_ips_and_waits_for_both_cloud_init_results(self):
        changed = {**ADDRESSES, "vm1": "192.168.122.12"}
        final = {**ADDRESSES, "vm1": "192.168.122.13"}
        statuses = ["running", "done", "done", "done", "done", "done"]
        with patch.object(inventory_local, "get_management_macs", return_value=MACS), \
                patch.object(inventory_local, "get_dhcp_leases", side_effect=[
                    leases(ADDRESSES), leases(changed), leases(final), leases(final), leases(final),
                ]), \
                patch.object(inventory_local, "run_command", side_effect=[
                    subprocess.CompletedProcess([], 0, stdout=json.dumps({"status": state}), stderr="")
                    for state in statuses
                ]) as commands, \
                patch.object(inventory_local.time, "monotonic", return_value=0), \
                patch.object(inventory_local.time, "sleep") as sleep, \
                patch("sys.stderr", new=io.StringIO()):
            inventory = inventory_local.wait_for_vms(60)
        self.assertEqual(inventory["_meta"]["hostvars"]["vm1"]["ansible_host"], final["vm1"])
        self.assertEqual(
            [call.args[0][-2] for call in commands.call_args_list[::2]],
            [f"azureuser@{addresses['vm1']}" for addresses in (ADDRESSES, changed, final)],
        )
        self.assertEqual(sleep.call_count, 2)

    def test_missing_leases_exhaust_one_shared_deadline(self):
        clock = [0]

        def sleep(seconds):
            clock[0] += seconds

        with patch.object(inventory_local, "get_management_macs", return_value=MACS), \
                patch.object(inventory_local, "get_dhcp_leases", return_value=""), \
                patch.object(inventory_local.time, "monotonic", side_effect=lambda: clock[0]), \
                patch.object(inventory_local.time, "sleep", side_effect=sleep), \
                patch("sys.stderr", new=io.StringIO()):
            with self.assertRaisesRegex(TimeoutError, "VM readiness timed out:.*vm1:.*vm2:"):
                inventory_local.wait_for_vms(3)
        self.assertEqual(clock[0], 3)

    def test_cloud_init_errors_fail_instead_of_becoming_readiness_retries(self):
        for code in (0, 2):
            with self.subTest(returncode=code), patch.object(inventory_local, "run_command", return_value=
                    subprocess.CompletedProcess([], code, stdout=json.dumps({
                        "status": "done", "recoverable_errors": {"WARNING": ["bad cloud config"]},
                    }), stderr="")):
                with self.assertRaisesRegex(RuntimeError, "cloud-init (failed|reported errors)"):
                    inventory_local.cloud_init_ready("vm1", ADDRESSES["vm1"], 60)

    def test_ssh_probe_timeout_is_retryable_but_still_deadline_bounded(self):
        with patch.object(inventory_local.time, "monotonic", return_value=10), \
                patch.object(inventory_local.subprocess, "run", side_effect=
                    subprocess.TimeoutExpired("ssh", 0.5)) as command:
            ready, reason = inventory_local.cloud_init_ready("vm1", ADDRESSES["vm1"], 10.5)
        self.assertFalse(ready)
        self.assertIn("timed out", reason)
        self.assertEqual(command.call_args.kwargs["timeout"], 0.5)

    def test_runner_rejects_missing_hosts_and_reuses_valid_snapshot(self):
        script = Path(__file__).with_name("run_tests.sh").resolve()
        with tempfile.TemporaryDirectory(prefix="e2e-readiness-") as directory:
            root = Path(directory)
            snapshot = root / "inventory snapshot.json"
            marker = root / "ansible-inventory"
            ansible = root / "ansible-playbook"
            ansible.write_text('#!/bin/sh\nprintf "%s\\n" "$2" > "$TEST_MARKER"\n')
            ansible.chmod(0o755)
            virsh = root / "virsh"
            virsh.write_text("#!/bin/sh\nexit 99\n")
            virsh.chmod(0o755)
            environment = {
                **os.environ,
                "PATH": f"{root}:{os.environ['PATH']}",
                "E2E_INVENTORY": str(snapshot),
                "TEST_MARKER": str(marker),
            }
            inventory = inventory_local.snapshot_inventory(inventory_local.make_inventory(ADDRESSES))
            del inventory["vms"]["hosts"]["vm1"]
            snapshot.write_text(json.dumps(inventory))
            result = subprocess.run(
                ["bash", str(script), "--local", "playbooks/setup_dpdk.yml"],
                env=environment, capture_output=True, text=True,
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("must contain both vm1 and vm2", result.stderr)
            self.assertFalse(marker.exists())

            snapshot.write_text(json.dumps(
                inventory_local.snapshot_inventory(inventory_local.make_inventory(ADDRESSES))
            ))
            for playbook in ("setup_dpdk.yml", "http_server_test.yml"):
                result = subprocess.run(
                    ["bash", str(script), "--local", f"playbooks/{playbook}"],
                    env=environment, capture_output=True, text=True,
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(marker.read_text().strip(), str(snapshot))


if __name__ == "__main__":
    unittest.main()
