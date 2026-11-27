use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};

use crate::store::Store;

pub const VIRTIO_VERSION: &str = "0.1.285";
pub const VIRTIO_URL: &str = "https://fedorapeople.org/groups/virt/virtio-win/direct-downloads/archive-virtio/virtio-win-0.1.285-1/virtio-win-0.1.285.iso";
pub const VIRTIO_SHA256: &str = "e14cf2b94492c3e925f0070ba7fdfedeb2048c91eea9c5a5afb30232a3976331";
pub const WINFSP_VERSION: &str = "2.2.26194";
pub const WINFSP_URL: &str =
    "https://github.com/winfsp/winfsp/releases/download/v2.2B3/winfsp-2.2.26194.msi";
pub const WINFSP_SHA256: &str = "7b41020618cdcc33d699d0e15c1df660f0762a09b57080049c565857ac00bd9d";
const VIEWER_ARGS: &[&str] = &[
    "--zoom=150",
    "--auto-resize=always",
    "--spice-disable-audio",
    "--spice-disable-usbredir",
];

pub fn virtio_iso_path(store: &Store) -> PathBuf {
    store
        .media_root()
        .join(format!("virtio-win-{VIRTIO_VERSION}.iso"))
}

pub fn winfsp_msi_path(store: &Store) -> PathBuf {
    store
        .media_root()
        .join(format!("winfsp-{WINFSP_VERSION}.msi"))
}

pub fn guest_support_iso_path(store: &Store) -> PathBuf {
    store.media_root().join("qemu-tui-windows-tools.iso")
}

pub fn download_virtio_iso(store: &Store) -> Result<PathBuf> {
    let destination = virtio_iso_path(store);
    if destination.is_file() && verify_virtio_iso(&destination).is_ok() {
        println!(
            "VirtIO driver ISO is already verified: {}",
            destination.display()
        );
        return Ok(destination);
    }
    if destination.exists() {
        bail!(
            "{} exists but does not match the pinned checksum; move it aside first",
            destination.display()
        );
    }
    fs::create_dir_all(store.media_root())?;
    let temporary = destination.with_extension("iso.partial");
    let _ = fs::remove_file(&temporary);
    println!("Downloading VirtIO Windows drivers {VIRTIO_VERSION}…");
    let status = Command::new("/usr/bin/curl")
        .args(["--fail", "--location", "--progress-bar", "--output"])
        .arg(&temporary)
        .arg(VIRTIO_URL)
        .status()
        .context("running curl")?;
    if !status.success() {
        let _ = fs::remove_file(&temporary);
        bail!("VirtIO driver download failed");
    }
    let actual = sha256(&temporary)?;
    if actual != VIRTIO_SHA256 {
        let _ = fs::remove_file(&temporary);
        bail!("VirtIO ISO checksum mismatch: expected {VIRTIO_SHA256}, got {actual}");
    }
    fs::set_permissions(
        &temporary,
        std::os::unix::fs::PermissionsExt::from_mode(0o600),
    )?;
    fs::rename(&temporary, &destination)?;
    println!("Verified and saved {}", destination.display());
    Ok(destination)
}

pub fn verify_virtio_iso(path: &Path) -> Result<()> {
    let actual = sha256(path)?;
    if actual != VIRTIO_SHA256 {
        bail!("VirtIO ISO checksum mismatch: expected {VIRTIO_SHA256}, got {actual}");
    }
    Ok(())
}

pub fn download_winfsp_msi(store: &Store) -> Result<PathBuf> {
    let destination = winfsp_msi_path(store);
    if destination.is_file() && verify_winfsp_msi(&destination).is_ok() {
        return Ok(destination);
    }
    if destination.exists() {
        bail!(
            "{} exists but does not match the pinned checksum; move it aside first",
            destination.display()
        );
    }
    fs::create_dir_all(store.media_root())?;
    let temporary = destination.with_extension("msi.partial");
    let _ = fs::remove_file(&temporary);
    let output = Command::new("/usr/bin/curl")
        .args([
            "--fail",
            "--location",
            "--silent",
            "--show-error",
            "--output",
        ])
        .arg(&temporary)
        .arg(WINFSP_URL)
        .output()
        .context("downloading WinFsp")?;
    if !output.status.success() {
        let _ = fs::remove_file(&temporary);
        bail!(
            "WinFsp download failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    if let Err(error) = verify_hash(&temporary, WINFSP_SHA256, "WinFsp installer") {
        let _ = fs::remove_file(&temporary);
        return Err(error);
    }
    fs::set_permissions(
        &temporary,
        std::os::unix::fs::PermissionsExt::from_mode(0o600),
    )?;
    fs::rename(&temporary, &destination)?;
    Ok(destination)
}

pub fn verify_winfsp_msi(path: &Path) -> Result<()> {
    verify_hash(path, WINFSP_SHA256, "WinFsp installer")
}

fn verify_hash(path: &Path, expected: &str, label: &str) -> Result<()> {
    let actual = sha256(path)?;
    if actual != expected {
        bail!("{label} checksum mismatch: expected {expected}, got {actual}");
    }
    Ok(())
}

pub fn launch_viewer(uri: &str) -> Result<()> {
    if !uri.starts_with("spice://127.0.0.1:") {
        bail!("refusing a non-local VM console address");
    }
    let mut command = Command::new("/usr/bin/remote-viewer");
    if std::env::var_os("WAYLAND_DISPLAY").is_none() && std::env::var_os("DISPLAY").is_none() {
        // Started from a tmux server or SSH session that never saw the
        // desktop: borrow the user's Wayland socket so the window can open.
        let socket = wayland_socket().context(
            "no graphical display found (WAYLAND_DISPLAY and DISPLAY are unset); run qemu-tui from a desktop terminal",
        )?;
        command.env("WAYLAND_DISPLAY", socket);
    }
    command
        .args(VIEWER_ARGS)
        .args(["--title", "Windows VM — qemu-tui", uri])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("opening virt-viewer")?;
    Ok(())
}

fn wayland_socket() -> Option<String> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(format!("/run/user/{}", unsafe { libc::getuid() })));
    let mut sockets: Vec<String> = fs::read_dir(runtime)
        .ok()?
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_socket()))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| {
            name.strip_prefix("wayland-")
                .is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit()) && !n.is_empty())
        })
        .collect();
    sockets.sort();
    sockets.into_iter().next()
}

pub fn allocated_bytes(path: &Path) -> Result<u64> {
    du(path, false)
}

pub fn apparent_bytes(path: &Path) -> Result<u64> {
    du(path, true)
}

fn du(path: &Path, apparent: bool) -> Result<u64> {
    let mut command = Command::new("/usr/bin/du");
    command.args(["-s", "-B1"]);
    if apparent {
        command.arg("--apparent-size");
    }
    let output = command.arg("--").arg(path).output()?;
    if !output.status.success() {
        bail!("could not calculate size for {}", path.display());
    }
    String::from_utf8(output.stdout)?
        .split_whitespace()
        .next()
        .context("du returned no size")?
        .parse()
        .context("du returned an invalid size")
}

pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

fn sha256(path: &Path) -> Result<String> {
    let mut file = fs::File::open(path)?;
    let mut digest = Sha256::new();
    let mut buffer = [0_u8; 1024 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        digest.update(&buffer[..read]);
    }
    Ok(format!("{:x}", digest.finalize()))
}

pub fn write_text_private(path: &Path, contents: &str) -> Result<()> {
    let mut file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(contents.as_bytes())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_sizes() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(1024), "1.0 KiB");
        assert_eq!(format_bytes(5 * 1024 * 1024 * 1024), "5.0 GiB");
    }

    #[test]
    fn known_hash_is_well_formed() {
        for hash in [VIRTIO_SHA256, WINFSP_SHA256] {
            assert_eq!(hash.len(), 64);
            assert!(hash.chars().all(|character| character.is_ascii_hexdigit()));
        }
        assert!(VIEWER_ARGS.contains(&"--zoom=150"));
        assert!(VIEWER_ARGS.contains(&"--auto-resize=always"));
    }
}
