use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

use crate::helper::INSTALLED_HELPER;

const BINARY_NAME: &str = "qemu-tui";
const DESKTOP_NAME: &str = "qemu-tui.desktop";
const PACKAGES: &[&str] = &[
    "qemu-base",
    "qemu-chardev-spice",
    "qemu-ui-spice-core",
    "qemu-hw-display-qxl",
    "qemu-hw-display-virtio-vga",
    "virtiofsd",
    "libisoburn",
    "libvirt",
    "btrfs-progs",
    "virt-viewer",
    "edk2-ovmf",
    "swtpm",
    "dnsmasq",
    "iptables-nft",
    "acl",
    "curl",
];

pub fn install() -> Result<()> {
    let home = home()?;
    println!("Installing QEMU/libvirt dependencies through Omarchy…");
    checked(
        Command::new("/usr/share/omarchy/bin/omarchy-pkg-add").args(PACKAGES),
        "installing virtualization packages",
    )?;
    checked(
        Command::new("/usr/bin/sudo").args([
            "/usr/bin/systemctl",
            "disable",
            "--now",
            "libvirtd.socket",
            "libvirtd-ro.socket",
            "libvirtd-admin.socket",
            "libvirtd.service",
        ]),
        "disabling legacy monolithic libvirt",
    )?;
    checked(
        Command::new("/usr/bin/sudo").args([
            "/usr/bin/systemctl",
            "enable",
            "--now",
            "virtqemud.socket",
            "virtqemud-ro.socket",
            "virtqemud-admin.socket",
            "virtnetworkd.socket",
            "virtnetworkd-ro.socket",
            "virtnetworkd-admin.socket",
            "virtnwfilterd.socket",
            "virtnwfilterd-ro.socket",
            "virtnwfilterd-admin.socket",
            "virtlogd.socket",
            "virtlockd.socket",
        ]),
        "enabling modular libvirt sockets",
    )?;

    let current = std::env::current_exe().context("locating the current executable")?;
    let bin_dir = home.join(".local/bin");
    let user_binary = bin_dir.join(BINARY_NAME);
    fs::create_dir_all(&bin_dir)?;
    if current != user_binary {
        let temporary = bin_dir.join(format!(".{BINARY_NAME}.installing"));
        fs::copy(&current, &temporary)?;
        fs::set_permissions(&temporary, fs::Permissions::from_mode(0o755))?;
        fs::rename(temporary, &user_binary)?;
    }

    checked(
        Command::new("/usr/bin/sudo").args([
            "/usr/bin/install",
            "-d",
            "-o",
            "root",
            "-g",
            "root",
            "-m",
            "0755",
            "/usr/local/libexec",
        ]),
        "creating the trusted helper directory",
    )?;
    checked(
        Command::new("/usr/bin/sudo")
            .args(["/usr/bin/install", "-o", "root", "-g", "root", "-m", "0755"])
            .arg(&user_binary)
            .arg(INSTALLED_HELPER),
        "installing the trusted helper",
    )?;

    let applications = home.join(".local/share/applications");
    fs::create_dir_all(&applications)?;
    fs::write(
        applications.join(DESKTOP_NAME),
        "[Desktop Entry]\n\
         Version=1.0\n\
         Name=QEMU Windows VMs\n\
         Comment=Manage Btrfs-native Windows virtual machines\n\
         Exec=xdg-terminal-exec --app-id=TUI.tile -e qemu-tui\n\
         Terminal=false\n\
         Type=Application\n\
         Icon=computer\n\
         Categories=System;Virtualization;\n\
         StartupNotify=true\n",
    )?;

    println!("Installed qemu-tui and its root-owned helper.");
    println!("Next: qemu-tui download-drivers");
    println!("Then open “QEMU Windows VMs” from the Omarchy launcher.");
    Ok(())
}

pub fn uninstall() -> Result<()> {
    let home = home()?;
    if Path::new(INSTALLED_HELPER).exists() {
        checked(
            Command::new("/usr/bin/sudo").args(["/usr/bin/rm", "-f", "--", INSTALLED_HELPER]),
            "removing the trusted helper",
        )?;
    }
    remove_file_if_present(&home.join(".local/share/applications").join(DESKTOP_NAME))?;
    remove_file_if_present(&home.join(".local/bin").join(BINARY_NAME))?;
    println!("Uninstalled qemu-tui. VM data and libvirt domains were preserved.");
    Ok(())
}

pub fn doctor() -> Result<()> {
    let checks = [
        ("QEMU", "/usr/bin/qemu-system-x86_64"),
        ("libvirt", "/usr/bin/virsh"),
        ("virtqemud socket", "/run/libvirt/virtqemud-sock"),
        ("Btrfs tools", "/usr/bin/btrfs"),
        ("SPICE viewer", "/usr/bin/remote-viewer"),
        ("QXL display", "/usr/lib/qemu/hw-display-qxl.so"),
        ("SPICE agent", "/usr/lib/qemu/chardev-spice.so"),
        ("VirtioFS", "/usr/lib/virtiofsd"),
        ("tools ISO builder", "/usr/bin/xorriso"),
        ("software TPM", "/usr/bin/swtpm"),
        ("OVMF", "/usr/share/edk2/x64/OVMF_CODE.secboot.4m.fd"),
        ("trusted helper", INSTALLED_HELPER),
        ("KVM", "/dev/kvm"),
    ];
    let mut healthy = true;
    for (label, path) in checks {
        let present = Path::new(path).exists();
        healthy &= present;
        println!("{:<16} {}", label, if present { "OK" } else { "MISSING" });
    }
    let home = home()?;
    let output = Command::new("/usr/bin/findmnt")
        .args(["--raw", "--noheadings", "--output", "FSTYPE", "--target"])
        .arg(home)
        .output();
    let btrfs = output.is_ok_and(|output| {
        output.status.success() && String::from_utf8_lossy(&output.stdout).trim() == "btrfs"
    });
    healthy &= btrfs;
    println!(
        "{:<16} {}",
        "home storage",
        if btrfs { "BTRFS" } else { "NOT BTRFS" }
    );
    if !healthy {
        bail!("host is not ready; run `qemu-tui install` and review missing checks");
    }
    Ok(())
}

fn checked(command: &mut Command, action: &str) -> Result<()> {
    let status = command.status().with_context(|| action.to_owned())?;
    if !status.success() {
        bail!("{action} failed or was cancelled");
    }
    Ok(())
}

fn remove_file_if_present(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn home() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .context("HOME is not set")
}
