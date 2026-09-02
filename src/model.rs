use std::path::{Component, Path, PathBuf};

use anyhow::{Result, bail};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct State {
    pub version: u32,
    pub vms: Vec<Vm>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            version: 1,
            vms: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Vm {
    pub id: Uuid,
    pub name: String,
    pub package_root: PathBuf,
    #[serde(default)]
    pub filesystem_uuid: Option<String>,
    pub ram_mib: u32,
    pub cpus: u16,
    pub disk_gib: u32,
    pub network: NetworkProfile,
    #[serde(default)]
    pub display: DisplayProfile,
    #[serde(default)]
    pub shared_folder: Option<SharedFolder>,
    pub phase: VmPhase,
    #[serde(default)]
    pub install_iso: Option<PathBuf>,
    #[serde(default)]
    pub virtio_iso: Option<PathBuf>,
    pub created_at: DateTime<Utc>,
    #[serde(default)]
    pub snapshots: Vec<Snapshot>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SharedFolder {
    pub path: PathBuf,
    #[serde(default)]
    pub read_only: bool,
}

impl SharedFolder {
    pub fn mode_label(&self) -> &'static str {
        if self.read_only {
            "READ ONLY"
        } else {
            "READ / WRITE"
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum DisplayProfile {
    #[default]
    CompatibleVga,
    SpiceAutoResize,
}

impl DisplayProfile {
    pub fn label(self) -> &'static str {
        match self {
            Self::CompatibleVga => "COMPATIBLE VGA",
            Self::SpiceAutoResize => "SPICE AUTO RESIZE",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::CompatibleVga => Self::SpiceAutoResize,
            Self::SpiceAutoResize => Self::CompatibleVga,
        }
    }
}

impl Vm {
    pub fn domain_name(&self) -> String {
        format!("{}{}", crate::DOMAIN_PREFIX, self.id.simple())
    }

    pub fn active_root(&self) -> PathBuf {
        self.package_root.join("active")
    }

    pub fn snapshots_root(&self) -> PathBuf {
        self.package_root.join("snapshots")
    }

    pub fn snapshot_root(&self, id: Uuid) -> PathBuf {
        self.snapshots_root().join(id.to_string())
    }

    pub fn disk_path(&self) -> PathBuf {
        self.active_root().join("disk.raw")
    }

    pub fn manifest_path(&self) -> PathBuf {
        self.active_root().join("vm.toml")
    }

    pub fn validate_resources(&self) -> Result<()> {
        if !(1..=128).contains(&self.cpus) {
            bail!("CPU count must be between 1 and 128");
        }
        if !(1_024..=1_048_576).contains(&self.ram_mib) {
            bail!("RAM must be between 1 GiB and 1 TiB");
        }
        if !(16..=16_384).contains(&self.disk_gib) {
            bail!("disk must be between 16 GiB and 16 TiB");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Snapshot {
    pub id: Uuid,
    pub name: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum NetworkProfile {
    #[default]
    HostRoute,
    PhysicalEgress,
    Isolated,
}

impl NetworkProfile {
    pub fn label(self) -> &'static str {
        match self {
            Self::HostRoute => "HOST ROUTE",
            Self::PhysicalEgress => "PHYSICAL EGRESS",
            Self::Isolated => "ISOLATED",
        }
    }

    pub fn network_name(self) -> &'static str {
        match self {
            Self::HostRoute => "qemu-tui-host-route",
            Self::PhysicalEgress => "qemu-tui-physical",
            Self::Isolated => "qemu-tui-isolated",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::HostRoute => Self::PhysicalEgress,
            Self::PhysicalEgress => Self::Isolated,
            Self::Isolated => Self::HostRoute,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum VmPhase {
    #[default]
    Installing,
    Ready,
}

impl VmPhase {
    pub fn label(self) -> &'static str {
        match self {
            Self::Installing => "INSTALLING",
            Self::Ready => "READY",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PortableManifest {
    pub format_version: u32,
    pub original_id: Uuid,
    pub name: String,
    pub ram_mib: u32,
    pub cpus: u16,
    pub disk_gib: u32,
    pub network: NetworkProfile,
    #[serde(default)]
    pub display: DisplayProfile,
    pub phase: VmPhase,
    pub created_at: DateTime<Utc>,
}

impl From<&Vm> for PortableManifest {
    fn from(vm: &Vm) -> Self {
        Self {
            format_version: 1,
            original_id: vm.id,
            name: vm.name.clone(),
            ram_mib: vm.ram_mib,
            cpus: vm.cpus,
            disk_gib: vm.disk_gib,
            network: vm.network,
            display: vm.display,
            phase: vm.phase,
            created_at: vm.created_at,
        }
    }
}

pub fn validate_name(value: &str) -> Result<String, &'static str> {
    let name = value.trim();
    if name.is_empty() {
        return Err("name cannot be empty");
    }
    if name.chars().count() > 40 {
        return Err("name must be 40 characters or fewer");
    }
    if name.chars().any(char::is_control) {
        return Err("name cannot contain control characters");
    }
    if matches!(name, "." | "..") || name.contains(['/', '\\']) {
        return Err("name cannot contain path separators");
    }
    Ok(name.to_owned())
}

pub fn is_normal_absolute(path: &Path) -> bool {
    path.is_absolute()
        && path
            .components()
            .all(|component| !matches!(component, Component::ParentDir | Component::CurDir))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_names_and_paths() {
        assert_eq!(validate_name("  Work  ").unwrap(), "Work");
        assert!(validate_name("\n").is_err());
        assert!(validate_name("..").is_err());
        assert!(validate_name("Work/Test").is_err());
        assert!(is_normal_absolute(Path::new("/home/test/vm")));
        assert!(!is_normal_absolute(Path::new("/home/test/../vm")));
        assert!(!is_normal_absolute(Path::new("relative")));
    }

    #[test]
    fn cycles_network_profiles() {
        assert_eq!(
            NetworkProfile::HostRoute.next(),
            NetworkProfile::PhysicalEgress
        );
        assert_eq!(
            NetworkProfile::PhysicalEgress.next(),
            NetworkProfile::Isolated
        );
        assert_eq!(NetworkProfile::Isolated.next(), NetworkProfile::HostRoute);
    }

    #[test]
    fn display_profile_defaults_to_compatible_vga() {
        assert_eq!(DisplayProfile::default(), DisplayProfile::CompatibleVga);
        assert_eq!(
            DisplayProfile::CompatibleVga.next(),
            DisplayProfile::SpiceAutoResize
        );
        assert_eq!(
            DisplayProfile::SpiceAutoResize.next(),
            DisplayProfile::CompatibleVga
        );
    }
}
