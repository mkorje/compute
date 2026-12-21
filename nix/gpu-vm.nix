{
  system,
  nixpkgs,
  binaries,
  module,
}:
let
  pkgs = import nixpkgs {
    inherit system;
    config.allowUnfreePredicate = pkg: builtins.elem (nixpkgs.lib.getName pkg) [ "nvidia-x11" ];
  };
  test = import ./gpu-test.nix {
    inherit pkgs module binaries;
    hardware = true;
  };
in
pkgs.writeShellApplication {
  name = "compute-gpu-vm";
  text = ''
    if [[ $# != 1 || ! $1 =~ ^[[:xdigit:]]{4}:[[:xdigit:]]{2}:[[:xdigit:]]{2}\.[0-7]$ ]]; then
      echo "Usage: compute-gpu-vm PCI_ADDRESS" >&2
      exit 2
    fi
    device="/sys/bus/pci/devices/$1"
    if [[ ! -e $device/vendor || $(cat "$device/vendor") != 0x10de ||
          ! $device/driver -ef /sys/bus/pci/drivers/vfio-pci ||
          $(cat "$device/class") != 0x03* ||
          ( -e $device/boot_vga && $(cat "$device/boot_vga") != 0 ) ]]; then
      echo "Expected a non-boot NVIDIA GPU already assigned to vfio-pci" >&2
      exit 1
    fi
    export QEMU_OPTS="-device vfio-pci,host=$1"
    exec ${test.driver}/bin/nixos-test-driver
  '';
}
