use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use uuid::Uuid;

use crate::APP_ID;
use crate::model::{SharedFolder, State, Vm, is_normal_absolute, validate_name};

#[derive(Debug, Clone)]
pub struct Store {
    home: PathBuf,
    root: PathBuf,
    state_path: PathBuf,
}

impl Store {
    pub fn discover() -> Result<Self> {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .context("HOME is not set")?;
        Ok(Self::for_home(home))
    }

    pub fn for_home(home: PathBuf) -> Self {
        let root = home.join(".local/share").join(APP_ID);
        let state_path = root.join("state.json");
        Self {
            home,
            root,
            state_path,
        }
    }

    pub fn home(&self) -> &Path {
        &self.home
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn vms_root(&self) -> PathBuf {
        self.root.join("vms")
    }

    pub fn media_root(&self) -> PathBuf {
        self.root.join("media")
    }

    pub fn package_root(&self, id: Uuid) -> PathBuf {
        self.vms_root().join(id.to_string())
    }

    pub fn shared_folders_root(&self) -> PathBuf {
        self.home.join("Documents/QemuTui")
    }

    pub fn default_shared_folder(&self, name: &str) -> PathBuf {
        self.shared_folders_root().join(name)
    }

    pub fn ensure_default_shared_folder(&self, name: &str) -> Result<PathBuf> {
        validate_name(name).map_err(|error| anyhow!(error))?;
        let documents = self.home.join("Documents");
        ensure_user_directory(&documents, 0o755)?;
        ensure_user_directory(&self.shared_folders_root(), 0o700)?;
        let shared = self.default_shared_folder(name);
        ensure_user_directory(&shared, 0o700)?;
        Ok(shared)
    }

    pub fn load(&self) -> Result<State> {
        self.ensure_layout()?;
        if !self.state_path.exists() {
            let state = State::default();
            self.save(&state)?;
            return Ok(state);
        }
        let bytes = fs::read(&self.state_path)
            .with_context(|| format!("reading {}", self.state_path.display()))?;
        let mut value: serde_json::Value = serde_json::from_slice(&bytes)
            .with_context(|| format!("parsing {}", self.state_path.display()))?;
        let mut migrated = false;
        if let Some(vms) = value
            .get_mut("vms")
            .and_then(serde_json::Value::as_array_mut)
        {
            for vm in vms {
                let Some(object) = vm.as_object_mut() else {
                    continue;
                };
                if object.contains_key("shared_folder") {
                    continue;
                }
                let name = object
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .context("VM state has no name")?;
                let folder = SharedFolder {
                    path: self.ensure_default_shared_folder(name)?,
                    read_only: false,
                };
                object.insert("shared_folder".into(), serde_json::to_value(folder)?);
                migrated = true;
            }
        }
        let state: State = serde_json::from_value(value)
            .with_context(|| format!("parsing {}", self.state_path.display()))?;
        for vm in &state.vms {
            if vm
                .shared_folder
                .as_ref()
                .is_some_and(|folder| folder.path == self.default_shared_folder(&vm.name))
            {
                self.ensure_default_shared_folder(&vm.name)?;
            }
        }
        self.validate(&state)?;
        if migrated {
            self.save(&state)?;
        }
        Ok(state)
    }

    pub fn save(&self, state: &State) -> Result<()> {
        self.validate(state)?;
        self.ensure_layout()?;
        let temporary = self.state_path.with_extension("json.tmp");
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(&temporary)
            .with_context(|| format!("writing {}", temporary.display()))?;
        serde_json::to_writer_pretty(&mut file, state)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        fs::rename(&temporary, &self.state_path)?;
        Ok(())
    }

    fn ensure_layout(&self) -> Result<()> {
        fs::create_dir_all(
            self.root
                .parent()
                .context("invalid application data path")?,
        )?;
        ensure_private_directory(&self.root)?;
        ensure_private_directory(&self.vms_root())?;
        ensure_private_directory(&self.media_root())?;
        Ok(())
    }

    fn validate(&self, state: &State) -> Result<()> {
        if state.version != 1 {
            bail!("unsupported state version {}", state.version);
        }
        let mut ids = HashSet::new();
        let mut names = HashSet::new();
        for vm in &state.vms {
            if !ids.insert(vm.id) {
                bail!("duplicate VM identifier {}", vm.id);
            }
            let name = validate_name(&vm.name).map_err(|error| anyhow!(error))?;
            if !names.insert(name.to_lowercase()) {
                bail!("duplicate VM name {}", vm.name);
            }
            vm.validate_resources()?;
            if !is_normal_absolute(&vm.package_root) {
                bail!("VM {} has a non-normal storage path", vm.name);
            }
            if vm.filesystem_uuid.is_none() && vm.package_root != self.package_root(vm.id) {
                bail!(
                    "internal VM {} is outside the managed storage root",
                    vm.name
                );
            }
            if vm.filesystem_uuid.as_deref().is_some_and(|uuid| {
                uuid.is_empty()
                    || uuid.len() > 64
                    || !uuid
                        .chars()
                        .all(|character| character.is_ascii_hexdigit() || character == '-')
            }) {
                bail!("VM {} has an invalid filesystem UUID", vm.name);
            }
            if vm
                .install_iso
                .as_ref()
                .is_some_and(|path| !is_normal_absolute(path))
            {
                bail!("VM {} has an invalid installation ISO path", vm.name);
            }
            if vm
                .virtio_iso
                .as_ref()
                .is_some_and(|path| !is_normal_absolute(path))
            {
                bail!("VM {} has an invalid VirtIO ISO path", vm.name);
            }
            if let Some(folder) = &vm.shared_folder
                && (!is_normal_absolute(&folder.path)
                    || folder.path == self.home
                    || folder.path == Path::new("/")
                    || folder.path.starts_with(&self.root))
            {
                bail!("VM {} has an invalid shared-folder path", vm.name);
            }
            let mut snapshot_ids = HashSet::new();
            let mut snapshot_names = HashSet::new();
            for snapshot in &vm.snapshots {
                if !snapshot_ids.insert(snapshot.id) {
                    bail!("duplicate snapshot identifier {}", snapshot.id);
                }
                let snapshot_name =
                    validate_name(&snapshot.name).map_err(|error| anyhow!(error))?;
                if !snapshot_names.insert(snapshot_name.to_lowercase()) {
                    bail!("duplicate snapshot name {}", snapshot.name);
                }
            }
        }
        Ok(())
    }

    pub fn vm_name_available(&self, state: &State, name: &str, except: Option<Uuid>) -> bool {
        !state
            .vms
            .iter()
            .any(|vm| Some(vm.id) != except && vm.name.eq_ignore_ascii_case(name))
    }
}

fn ensure_private_directory(path: &Path) -> Result<()> {
    match path.symlink_metadata() {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => Ok(()),
        Ok(_) => bail!("{} is not a safe directory", path.display()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::DirBuilder::new().mode(0o700).create(path)?;
            Ok(())
        }
        Err(error) => Err(error.into()),
    }
}

fn ensure_user_directory(path: &Path, mode: u32) -> Result<()> {
    match path.symlink_metadata() {
        Ok(metadata)
            if metadata.is_dir()
                && !metadata.file_type().is_symlink()
                && metadata.uid() == unsafe { libc::geteuid() }
                && path.canonicalize()? == path =>
        {
            Ok(())
        }
        Ok(_) => bail!("{} is not a safe user-owned directory", path.display()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::DirBuilder::new().mode(mode).create(path)?;
            Ok(())
        }
        Err(error) => Err(error.into()),
    }
}

pub fn find_vm(state: &State, id: Uuid) -> Result<&Vm> {
    state
        .vms
        .iter()
        .find(|vm| vm.id == id)
        .with_context(|| format!("VM {id} no longer exists"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{DisplayProfile, NetworkProfile, VmPhase};
    use chrono::Utc;
    use std::os::unix::fs::PermissionsExt;

    fn vm(store: &Store) -> Vm {
        let id = Uuid::parse_str("79b08061-6317-4fa5-b748-80e5f7fe10c2").unwrap();
        Vm {
            id,
            name: "Work".into(),
            package_root: store.package_root(id),
            filesystem_uuid: None,
            ram_mib: 4096,
            cpus: 2,
            disk_gib: 64,
            network: NetworkProfile::HostRoute,
            display: DisplayProfile::SpiceAutoResize,
            shared_folder: Some(SharedFolder {
                path: store.default_shared_folder("Work"),
                read_only: false,
            }),
            phase: VmPhase::Installing,
            install_iso: Some("/tmp/windows.iso".into()),
            virtio_iso: Some("/tmp/virtio.iso".into()),
            created_at: Utc::now(),
            snapshots: vec![],
        }
    }

    #[test]
    fn state_round_trip_is_private() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::for_home(temp.path().to_path_buf());
        let state = State {
            version: 1,
            vms: vec![vm(&store)],
        };
        store.save(&state).unwrap();
        assert_eq!(store.load().unwrap(), state);
        let mode = fs::metadata(&store.state_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn old_state_defaults_to_compatible_vga() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::for_home(temp.path().to_path_buf());
        let mut value = serde_json::to_value(vm(&store)).unwrap();
        value.as_object_mut().unwrap().remove("display");
        let migrated: Vm = serde_json::from_value(value).unwrap();
        assert_eq!(migrated.display, DisplayProfile::CompatibleVga);
    }

    #[test]
    fn old_state_gains_a_default_shared_folder() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::for_home(temp.path().to_path_buf());
        let mut value = serde_json::to_value(State {
            version: 1,
            vms: vec![vm(&store)],
        })
        .unwrap();
        value["vms"][0]
            .as_object_mut()
            .unwrap()
            .remove("shared_folder");
        store.ensure_layout().unwrap();
        fs::write(
            &store.state_path,
            serde_json::to_vec_pretty(&value).unwrap(),
        )
        .unwrap();

        let state = store.load().unwrap();
        let folder = state.vms[0].shared_folder.as_ref().unwrap();
        assert_eq!(folder.path, store.default_shared_folder("Work"));
        assert!(folder.path.is_dir());
        let saved: serde_json::Value =
            serde_json::from_slice(&fs::read(&store.state_path).unwrap()).unwrap();
        assert!(saved["vms"][0].get("shared_folder").is_some());
    }

    #[test]
    fn rejects_internal_vm_outside_root() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::for_home(temp.path().to_path_buf());
        let mut candidate = vm(&store);
        candidate.package_root = temp.path().join("elsewhere");
        assert!(
            store
                .validate(&State {
                    version: 1,
                    vms: vec![candidate]
                })
                .is_err()
        );
    }

    #[test]
    fn preserves_runtime_acl_mask_on_existing_directories() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::for_home(temp.path().to_path_buf());
        let state = State::default();
        store.save(&state).unwrap();
        fs::set_permissions(&store.root, fs::Permissions::from_mode(0o710)).unwrap();

        store.save(&state).unwrap();

        let mode = fs::metadata(&store.root).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o710);
    }
}
