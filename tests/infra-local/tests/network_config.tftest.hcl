mock_provider "libvirt" {}
mock_provider "null" {}

variables {
  ssh_public_key = "test-only"
}

run "dual_nic_boot_network" {
  command = plan

  assert {
    condition = alltrue([
      for config in [
        libvirt_cloudinit_disk.vm1_cloudinit.network_config,
        libvirt_cloudinit_disk.vm2_cloudinit[0].network_config,
      ] :
      toset(keys(yamldecode(config).ethernets)) == toset(["enp0s3", "enp0s4"]) &&
      yamldecode(config).ethernets.enp0s3.dhcp4 &&
      !yamldecode(config).ethernets.enp0s3.dhcp6 &&
      !yamldecode(config).ethernets.enp0s4.dhcp4 &&
      !yamldecode(config).ethernets.enp0s4.dhcp6 &&
      yamldecode(config).ethernets.enp0s4.optional
    ])
    error_message = "Only management may use DHCP; the DPDK NIC must not block network-online."
  }

  assert {
    condition = (
      yamldecode(libvirt_cloudinit_disk.vm1_cloudinit.network_config).ethernets.enp0s4.addresses == ["${local.vm1_dpdk_ip}/24"] &&
      yamldecode(libvirt_cloudinit_disk.vm2_cloudinit[0].network_config).ethernets.enp0s4.addresses == ["${local.vm2_dpdk_ip}/24"]
    )
    error_message = "Both DPDK NICs must receive their static addresses in the initial cloud-init network config."
  }
}

run "single_nic_boot_network" {
  command = plan

  variables {
    vm_count    = 1
    nics_per_vm = 1
  }

  assert {
    condition = (
      toset(keys(yamldecode(libvirt_cloudinit_disk.vm1_cloudinit.network_config).ethernets)) == toset(["enp0s3"]) &&
      yamldecode(libvirt_cloudinit_disk.vm1_cloudinit.network_config).ethernets.enp0s3.dhcp4
    )
    error_message = "The single-NIC profile must configure only the management interface."
  }
}
