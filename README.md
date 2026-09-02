# qemu-tui

A small Omarchy-native TUI for Windows VMs built on QEMU/KVM, system libvirt,
and Btrfs. It favors fast local clones, stopped-state snapshots, predictable
network routing, and portable storage over graphics and device passthrough.

![qemu-tui showing the fictional Aurora, Borealis, and Juniper virtual machines](assets/qemu-tui-screenshot.png)

## What it does

- Creates Windows 11-ready Q35/UEFI/Secure Boot/TPM 2.0 virtual machines.
- Opens a native SPICE console with `remote-viewer`—there is no browser/noVNC
  layer.
- Uses QXL plus the Windows SPICE guest agent for automatic resolution changes
  as the viewer window is resized.
- Starts, gracefully shuts down, or explicitly force-powers-off a VM.
- Recognizes guest ACPI sleep as an active VM and wakes it with Enter. New
  definitions disable Windows S3/S4 because KVM cannot reliably resume this
  Windows/Q35 configuration; use shutdown when you are finished instead.
- Enforces one running qemu-tui VM at a time.
- Makes instant writable clones and read-only named snapshots with Btrfs.
- Restores a snapshot only while stopped and first saves the displaced state as
  a safety snapshot.
- Shows compact CPU, host-resident RAM, allocated disk, and block-I/O widgets.
- Exports compressed QCOW2 bundles with SHA-256 checksums.
- Moves a VM, including its snapshots, directly to another Btrfs filesystem
  with Btrfs send/receive. The filesystem UUID is checked before each run.
- Provides host-route NAT, physical-egress NAT, and isolated networking.
- Gives every VM its own VirtioFS share at
  `~/Documents/QemuTui/<vm-name>`, with detach, custom-path, and read-only
  controls in the TUI.

There is deliberately no emulated sound device, microphone, USB passthrough,
GPU passthrough, or live snapshot support.

## Install on Omarchy

Build as your normal user:

```bash
cd ~/Work/qemu-tui
cargo build --release
./target/release/qemu-tui install
qemu-tui download-drivers
```

The installer uses `omarchy pkg add` for QEMU, its QXL and SPICE character-device
modules, libvirt, OVMF, swtpm, VirtioFS, the SPICE viewer, ISO builder,
networking, and ACL
dependencies. It enables the modular QEMU, network,
and filter libvirt sockets (not the legacy monolithic `libvirtd` service),
installs a root-owned helper at `/usr/local/libexec/qemu-tui-helper`, and adds
“QEMU Windows VMs” to the Omarchy application launcher. It does not create or
start a VM.

`download-drivers` fetches the pinned Fedora VirtIO ISO version 0.1.285 and
WinFsp 2.2.26194. Both downloads are rejected unless their published SHA-256
checksums match. These inputs are used to build the per-host Windows integration
CD on demand.

Run diagnostics at any time:

```bash
qemu-tui doctor
```

## First Windows VM

1. Download a Windows ISO yourself and make sure the file is owned by your
   user.
2. Open the TUI and press `a`.
3. Enter a name, the absolute Windows ISO path, RAM in MiB, vCPU count, and
   virtual disk size in GiB.
4. Press Enter on the new VM. The native SPICE viewer opens when it is ready.
5. The system disk uses Windows' built-in SATA driver and networking uses the
   inbox-supported Intel `e1000e` adapter, so both work during Setup without
   loading drivers.
6. Once Windows reaches the desktop, open the attached VirtIO CD and run
   `virtio-win-guest-tools.exe` as Administrator. Reboot Windows once. This
   installs the QXL display driver and SPICE agent used for automatic resizing.
7. Shut Windows down, return to the TUI, and press `f` to detach both installer
   ISOs. Press Enter to boot normally.

## Keys

| Key | Action |
| --- | --- |
| `Enter` | Start, wake, or open the VM's native console |
| `s` / `Shift+s` | Graceful shutdown / confirmed force power-off |
| `a` | Create a VM with the guided ISO wizard |
| `c` | Clone the stopped VM |
| `n` | Snapshot the stopped VM |
| `R` | Restore the selected snapshot, with a safety snapshot |
| `r` | Rename the selected VM or snapshot |
| `g` | Cycle the stopped VM's network profile |
| `u` | Manage the stopped VM's shared folder and access mode |
| `v` | Enable adaptive QXL display or revert to compatible VGA |
| `f` | Finish installation or detach currently attached media |
| `e` | Export the VM and all snapshots as compressed QCOW2 files |
| `M` | Move the VM and snapshots to a user-owned Btrfs mount |
| `d` | Permanently delete after typing the exact name |
| `Tab`, `h`, `l` | Switch between VM and snapshot panes |
| `j`, `k` | Move selection |
| `i`, `?` | Details, help |
| `q`, `Esc` | Quit from the main screen |
| `Ctrl+C`, `Ctrl+Q` | Quit cleanly from anywhere, including a modal |

Clone, snapshot, restore, move, export, network or display changes,
finalization, and deletion require the VM to be stopped. A graceful stop never
becomes a forced stop automatically.

## Shared folders

Every new, existing, or cloned VM gets a separate read/write host directory:

```text
~/Documents/QemuTui/<vm-name>
```

Press `u` to manage sharing. While stopped, you can restore the default, select
a different existing user-owned directory, toggle read-only/read-write access,
or detach the share. The same menu can attach the Windows integration CD while
the VM is either running or stopped.
Detaching or deleting a VM never deletes shared-folder contents. Renaming a VM
moves its directory only when it still uses the default path; custom paths are
left where they are.

For one-time Windows setup, press `u` and choose **Attach Windows integration
CD**. In Windows, double-click the `QEMU_TUI_TOOLS` drive. Its console menu can
install or update Windows integration, disable or restore Windows-key
shortcuts, open its README, or browse the CD. Choosing installation requests
one UAC approval, installs WinFsp Core first, installs VirtIO-Win and the
VirtioFS service second, and offers to reboot. The share normally appears as a
drive such as `Z:` after reboot. Stop the VM and press `f` when you want to
detach the tools CD.

The generated CD is rebuilt by the trusted helper from checksum-pinned inputs
before attachment. No host-to-guest command-execution agent is installed;
Windows retains control of the UAC approval. Upstream currently calls Windows
VirtioFS a
[tech preview](https://github.com/virtio-win/kvm-guest-drivers-windows/wiki/Virtiofs%3A-Shared-file-system),
so keep backups of important files. Host ACLs permit the VM service and your
desktop user to access the selected directory; the rest of the VM/network
isolation model is unchanged.

The CD also includes `DISABLE-WINDOWS-HOTKEYS.cmd` and
`RESTORE-WINDOWS-HOTKEYS.cmd`. They are opt-in, affect only the Windows account
that runs them, and require a Windows sign-out or reboot. The first disables
Windows-key combinations such as `Win+1` to avoid Omarchy conflicts; the second
removes that policy. The scripts normally need no elevation; if Windows has
protected the policy key, they request UAC and deliberately target the original
account's loaded registry hive rather than the administrator account.

## Adaptive display

New VMs use **SPICE AUTO RESIZE** by default. `remote-viewer` opens windowed at
150% zoom and asks the guest to match later window-size changes. Windows needs
the guest component once: run `virtio-win-guest-tools.exe` from the attached
VirtIO CD as Administrator, then reboot Windows.

Existing VMs retain **COMPATIBLE VGA** when first opened after an upgrade. Stop
the VM and press `v` to enable QXL auto-resize and attach the guest-tools CD.
After installing the tools and rebooting Windows, stop the VM and press `f` to
detach the CD. If the QXL driver does not start correctly, stop the VM and press
`v` again to return to VGA.

## Networking and VPNs

`g` cycles these profiles while the VM is stopped:

- **HOST ROUTE** — public-only NAT through the host's routing table. Host VPN
  routes apply, so this is the normal choice when the guest should follow a VPN
  running on Omarchy. The guest may use DHCP/DNS but cannot initiate traffic to
  Omarchy, other guests, private LAN ranges, or IPv6 destinations. DHCP
  advertises the libvirt gateway as DNS, so dnsmasq follows the host resolver
  selected by a full-tunnel VPN instead of conflicting with VPN DNS-leak
  protection. Mullvad users must enable Local network sharing so its firewall
  permits the guest's DHCP and DNS traffic to reach the host bridge services.
- **PHYSICAL EGRESS** — NAT pinned to the currently connected Wi-Fi or Ethernet
  interface. It is intended to bypass a host VPN while still allowing a VPN
  inside Windows. It has the same host/LAN isolation and directly advertises
  public DNS to stay independent of the host resolver. Starting fails rather
  than silently falling back if no physical interface is connected. VPN clients
  with an application-enforced firewall, including Mullvad, may block this
  profile while connected; use HOST ROUTE or run the VPN inside Windows in that
  case.
- **ISOLATED** — DHCP and guest/host connectivity on a private bridge, with no
  forwarding to the internet.

The two NAT profiles do not expose guest services to the LAN. No inbound port
forwarding is created. A VPN inside Windows works like it would on a physical
machine; use HOST ROUTE to nest it over a host VPN, or PHYSICAL EGRESS to give
it the underlying physical route.

## Storage model

Managed data lives in:

```text
~/.local/share/qemu-tui/
├── state.json
├── media/
└── vms/<uuid>/
    ├── active/                 # writable Btrfs subvolume
    │   ├── disk.raw            # sparse NOCOW raw disk
    │   ├── nvram.fd
    │   ├── tpm/
    │   └── vm.toml
    └── snapshots/<uuid>/       # read-only Btrfs subvolumes
```

Btrfs snapshots share extents, so a clone or snapshot initially consumes very
little additional space and diverges as either copy changes. This is why
qemu-tui refuses direct-run storage on non-Btrfs filesystems rather than
quietly doing a full copy.

For an external drive, mount a Btrfs filesystem at a directory owned by your
user, stop the VM, press `M`, and enter that directory. The VM runs directly
from `<mount>/qemu-tui-vms/<uuid>`. Unplugging the drive leaves its registry
entry intact, but starting it fails safely until the same filesystem UUID is
mounted again.

`e` is different: it writes a transport-friendly directory named
`qemu-tui-<uuid>` containing compressed QCOW2 disks, firmware/TPM state,
metadata, and `SHA256SUMS`. Export does not change where the VM runs.

## Privilege boundary

The Ratatui application and registry run as your user. A temporary terminal
Polkit agent performs one `pkexec` authorization before fullscreen mode and
starts a line-oriented, versioned helper session. Only the
root-owned installed copy can alter system libvirt, Btrfs subvolumes, ACLs, and
virtual networks. Requests carry structured fields rather than shell command
strings; VM IDs, names, resources, paths, filesystem type/UUID, ownership, and
stopped state are validated again by the helper.

Uninstalling preserves VM data and libvirt domain definitions:

```bash
qemu-tui uninstall
```

Delete VMs from inside the TUI first if you also want their data removed.

## Development

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo build --release
```

The code is intentionally direct: `model`/`store` own the user registry,
`helper` owns privileged libvirt and Btrfs operations, `ops` contains
unprivileged utilities, and `ui` owns Ratatui state and rendering.
