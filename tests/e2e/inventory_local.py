#!/usr/bin/env python3
"""
Dynamic Ansible inventory for local QEMU/KVM VMs.
Matches management NIC MAC addresses to libvirt DHCP leases.
"""

import argparse
import ipaddress
import json
import math
import subprocess
import sys
import time
import xml.etree.ElementTree as ET

VM_NAMES = ("vm1", "vm2")


def command_timeout(deadline):
    if deadline is None:
        return 5
    remaining = deadline - time.monotonic()
    if remaining <= 0:
        raise TimeoutError("Timed out waiting for VM readiness")
    return min(5, remaining)


def run_command(args, deadline=None, check=True):
    return subprocess.run(
        args, capture_output=True, text=True, check=check,
        timeout=command_timeout(deadline),
    )


def get_management_macs(deadline=None):
    macs = {}
    for vm in VM_NAMES:
        result = run_command(["virsh", "dumpxml", f"dpdk-{vm}"], deadline)
        domain = ET.fromstring(result.stdout)
        interfaces = [
            interface for interface in domain.findall("./devices/interface")
            if interface.find("source") is not None
            and interface.find("source").get("network") == "default"
        ]
        if len(interfaces) != 1:
            raise ValueError(f"{vm}: expected one management NIC on the default network")
        mac = interfaces[0].find("mac")
        if mac is None or not mac.get("address"):
            raise ValueError(f"{vm}: management NIC has no MAC address")
        macs[vm] = mac.get("address").lower()
    return macs


def get_dhcp_leases(deadline=None):
    return run_command(["virsh", "net-dhcp-leases", "default"], deadline).stdout


def parse_leases(output, macs):
    """Parse virsh net-dhcp-leases output."""
    vms = {}
    for line in output.splitlines():
        fields = line.split()
        if len(fields) < 5 or fields[3] != "ipv4":
            continue
        for vm, mac in macs.items():
            if fields[2].lower() == mac:
                address = str(ipaddress.IPv4Interface(fields[4]).ip)
                if vm in vms and vms[vm] != address:
                    raise ValueError(f"{vm}: ambiguous management DHCP leases")
                vms[vm] = address
    return vms


def make_inventory(vms):
    missing = [vm for vm in VM_NAMES if vm not in vms]
    if missing:
        raise ValueError(f"Missing management IPv4 leases for: {', '.join(missing)}")
    return {
        "_meta": {
            "hostvars": {
                vm: {
                    "ansible_host": vms[vm],
                    "private_ip": vms[vm],
                    "private_ip2": "10.0.1.4" if vm == "vm1" else "10.0.1.6",
                    "vm_name": f"dpdk-{vm}",
                    "dpdk_interface": "enp0s4",
                    "is_local": True,
                }
                for vm in VM_NAMES
            }
        },
        "all": {"children": ["vms"]},
        "vms": {"hosts": list(VM_NAMES)},
    }


def snapshot_inventory(inventory):
    return {"vms": {"hosts": inventory["_meta"]["hostvars"]}}


def validate_inventory(inventory):
    if not isinstance(inventory, dict):
        raise ValueError("Inventory must be a JSON object")
    group = inventory.get("vms")
    hosts = group.get("hosts") if isinstance(group, dict) else None
    if not isinstance(hosts, dict) or set(hosts) != set(VM_NAMES):
        raise ValueError("Local inventory must contain both vm1 and vm2")
    for vm in VM_NAMES:
        variables = hosts[vm]
        address = variables.get("ansible_host") if isinstance(variables, dict) else None
        if not isinstance(address, str):
            raise ValueError(f"{vm}: missing management IPv4 address")
        ipaddress.IPv4Address(address)


def load_inventory():
    macs = get_management_macs()
    return make_inventory(parse_leases(get_dhcp_leases(), macs))


def cloud_init_ready(vm, address, deadline):
    try:
        result = run_command([
            "ssh", "-o", "ConnectTimeout=3", "-o", "StrictHostKeyChecking=no",
            "-o", "BatchMode=yes", "-o", "UserKnownHostsFile=/dev/null",
            f"azureuser@{address}", "cloud-init status --format json",
        ], deadline, check=False)
    except subprocess.TimeoutExpired:
        return False, f"{address}: SSH/cloud-init probe timed out"
    if result.returncode == 255:
        return False, f"{address}: SSH unavailable: {result.stderr.strip()}"
    if result.returncode != 0:
        raise RuntimeError(
            f"{vm} ({address}): cloud-init failed ({result.returncode}): "
            f"{result.stdout.strip()} {result.stderr.strip()}"
        )
    try:
        status = json.loads(result.stdout)
    except json.JSONDecodeError as error:
        raise ValueError(f"{vm} ({address}): invalid cloud-init status: {result.stdout}") from error
    if not isinstance(status, dict):
        raise ValueError(f"{vm} ({address}): cloud-init status must be a JSON object")
    if status.get("errors") or status.get("recoverable_errors"):
        raise RuntimeError(f"{vm} ({address}): cloud-init reported errors: {result.stdout}")
    state = status.get("status")
    if state not in ("done", "running", "not started"):
        raise ValueError(f"{vm} ({address}): unexpected cloud-init status: {state}")
    return state == "done", f"{address}: cloud-init {state}"


def wait_for_vms(timeout):
    if not math.isfinite(timeout) or timeout <= 0:
        raise ValueError("Readiness timeout must be a positive finite number")
    deadline = time.monotonic() + timeout
    macs = get_management_macs(deadline)
    while True:
        vms = parse_leases(get_dhcp_leases(deadline), macs)
        ready = True
        states = []
        for vm in VM_NAMES:
            if vm not in vms:
                ready = False
                states.append(f"{vm}: waiting for management DHCP lease ({macs[vm]})")
                continue
            complete, state = cloud_init_ready(vm, vms[vm], deadline)
            ready = ready and complete
            states.append(f"{vm}: {state}")
        if ready:
            current = parse_leases(get_dhcp_leases(deadline), macs)
            if current == vms:
                return make_inventory(vms)
            states.append("Management leases changed during readiness checks")
        print("; ".join(states), file=sys.stderr)
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise TimeoutError(f"VM readiness timed out: {'; '.join(states)}")
        time.sleep(min(2, remaining))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--list", action="store_true")
    mode.add_argument("--snapshot", action="store_true")
    mode.add_argument("--host")
    mode.add_argument("--wait-ready", action="store_true")
    mode.add_argument("--validate", metavar="INVENTORY")
    parser.add_argument("--timeout", type=float, default=600, help="Readiness deadline in seconds")
    args = parser.parse_args()
    try:
        if args.host is not None:
            print("{}")
            return 0
        if args.validate:
            with open(args.validate) as source:
                validate_inventory(json.load(source))
            print("\n".join(VM_NAMES))
            return 0
        inventory = wait_for_vms(args.timeout) if args.wait_ready else load_inventory()
        if args.snapshot or args.wait_ready:
            inventory = snapshot_inventory(inventory)
            validate_inventory(inventory)
        print(json.dumps(inventory, indent=2))
        return 0
    except subprocess.CalledProcessError as error:
        print(f"Error: {error.cmd} failed ({error.returncode}): {error.stderr}", file=sys.stderr)
    except (OSError, ValueError, RuntimeError, ET.ParseError, subprocess.TimeoutExpired) as error:
        print(f"Error: {error}", file=sys.stderr)
    return 1


if __name__ == "__main__":
    sys.exit(main())
