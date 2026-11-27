use std::collections::{HashMap, VecDeque};
use std::io::{self, Stdout};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use chrono::Utc;
use crossterm::event::{
    self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::symbols;
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Borders, Clear, Gauge, List, ListItem, ListState, Paragraph, Sparkline, Wrap,
};
use uuid::Uuid;

use crate::helper::{HelperClient, Request, RuntimeMetrics, RuntimeStatus, RuntimeVm};
use crate::model::{
    DisplayProfile, NetworkProfile, SharedFolder, Snapshot, State, Vm, VmPhase, validate_name,
};
use crate::ops::{
    allocated_bytes, apparent_bytes, download_winfsp_msi, format_bytes, guest_support_iso_path,
    launch_viewer, virtio_iso_path,
};
use crate::store::Store;
use crate::theme::Theme;

const STATUS_REFRESH: Duration = Duration::from_secs(2);
const METRICS_REFRESH: Duration = Duration::from_secs(1);
const SIZE_REFRESH: Duration = Duration::from_secs(10);
const HISTORY_LEN: usize = 48;
const WINDOWS_DISABLE_HOTKEYS_COMMAND: &str = "reg.exe add \"HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Policies\\Explorer\" /v NoWinKeys /t REG_DWORD /d 1 /f";
const WINDOWS_RESTORE_HOTKEYS_COMMAND: &str = "reg.exe delete \"HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Policies\\Explorer\" /v NoWinKeys /f";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Focus {
    Vms,
    Snapshots,
}

#[derive(Debug, Clone)]
enum InputAction {
    Create(CreateDraft, CreateField),
    Clone(Uuid),
    Snapshot(Uuid),
    RenameVm(Uuid),
    RenameSnapshot(Uuid, Uuid),
    Export(Uuid),
    Move(Uuid),
    SharedFolder(Uuid),
}

#[derive(Debug, Clone, Copy)]
enum CreateField {
    Name,
    WindowsIso,
    Ram,
    Cpus,
    Disk,
}

#[derive(Debug, Clone, Default)]
struct CreateDraft {
    name: String,
    windows_iso: String,
    ram_mib: u32,
    cpus: u16,
}

#[derive(Debug, Clone)]
enum ConfirmAction {
    Restore { vm: Uuid, snapshot: Uuid },
    ForceOff(Uuid),
    Shutdown(Uuid),
    Finalize(Uuid),
    Display { vm: Uuid, profile: DisplayProfile },
}

#[derive(Debug, Clone)]
enum DeleteTarget {
    Vm { id: Uuid, name: String },
    Snapshot { vm: Uuid, id: Uuid, name: String },
}

#[derive(Debug, Clone)]
enum Modal {
    Input {
        title: String,
        prompt: String,
        value: String,
        action: InputAction,
    },
    Confirm {
        title: String,
        message: String,
        action: ConfirmAction,
    },
    Delete {
        target: DeleteTarget,
        expected: String,
        value: String,
    },
    Help,
    Info,
    ShareMenu {
        vm: Uuid,
        selected: usize,
    },
}

#[derive(Debug, Clone, Default)]
struct MetricHistory {
    cpu: VecDeque<u64>,
    memory: VecDeque<u64>,
    latest: Option<RuntimeMetrics>,
    read_rate: u64,
    write_rate: u64,
}

impl MetricHistory {
    fn ingest(&mut self, metrics: RuntimeMetrics) {
        if let Some(previous) = &self.latest {
            let elapsed = metrics.sampled_at_ms.saturating_sub(previous.sampled_at_ms);
            if elapsed > 0 {
                self.read_rate = rate(
                    metrics
                        .block_read_bytes
                        .saturating_sub(previous.block_read_bytes),
                    elapsed,
                );
                self.write_rate = rate(
                    metrics
                        .block_write_bytes
                        .saturating_sub(previous.block_write_bytes),
                    elapsed,
                );
            }
        }
        push(&mut self.cpu, (metrics.cpu_percent * 100.0) as u64);
        push(&mut self.memory, metrics.memory_used_bytes);
        self.latest = Some(metrics);
    }

    fn reset(&mut self) {
        *self = Self::default();
    }
}

fn push(history: &mut VecDeque<u64>, value: u64) {
    if history.len() == HISTORY_LEN {
        history.pop_front();
    }
    history.push_back(value);
}

fn rate(bytes: u64, milliseconds: u64) -> u64 {
    ((u128::from(bytes) * 1000) / u128::from(milliseconds)).min(u128::from(u64::MAX)) as u64
}

struct PendingStart {
    target: Uuid,
    waiting_for: Uuid,
    since: Instant,
}

pub struct App {
    store: Store,
    state: State,
    theme: Theme,
    helper: Option<HelperClient>,
    helper_error: Option<String>,
    statuses: HashMap<Uuid, RuntimeStatus>,
    sizes: HashMap<Uuid, (u64, u64)>,
    metrics: HashMap<Uuid, MetricHistory>,
    selected_vm: usize,
    selected_snapshot: usize,
    focus: Focus,
    modal: Option<Modal>,
    notice: String,
    last_status: Instant,
    last_metrics: Instant,
    last_size: Instant,
    pending_start: Option<PendingStart>,
    pending_viewer: Option<(Uuid, Instant)>,
    should_quit: bool,
}

impl App {
    fn new(store: Store, state: State, helper: Result<HelperClient>) -> Self {
        let (helper, helper_error) = match helper {
            Ok(helper) => (Some(helper), None),
            Err(error) => (None, Some(error.to_string())),
        };
        let notice = helper_error
            .as_ref()
            .map_or_else(|| "Ready".into(), |error| format!("Setup needed: {error}"));
        Self {
            store,
            state,
            theme: Theme::load(),
            helper,
            helper_error,
            statuses: HashMap::new(),
            sizes: HashMap::new(),
            metrics: HashMap::new(),
            selected_vm: 0,
            selected_snapshot: 0,
            focus: Focus::Vms,
            modal: None,
            notice,
            last_status: Instant::now() - STATUS_REFRESH,
            last_metrics: Instant::now() - METRICS_REFRESH,
            last_size: Instant::now() - SIZE_REFRESH,
            pending_start: None,
            pending_viewer: None,
            should_quit: false,
        }
    }

    fn selected_vm(&self) -> Option<&Vm> {
        self.state.vms.get(self.selected_vm)
    }

    fn selected_snapshot(&self) -> Option<&Snapshot> {
        self.selected_vm()
            .and_then(|vm| vm.snapshots.get(self.selected_snapshot))
    }

    fn status(&self, id: Uuid) -> RuntimeStatus {
        self.statuses.get(&id).copied().unwrap_or_default()
    }

    fn helper_request(&mut self, request: Request) -> Result<crate::helper::Response> {
        let helper = self.helper.as_mut().ok_or_else(|| {
            anyhow!(
                "{}",
                self.helper_error
                    .as_deref()
                    .unwrap_or("privileged helper is unavailable")
            )
        })?;
        helper.request(request).inspect_err(|error| {
            self.helper_error = Some(error.to_string());
        })
    }

    fn vm(&self, id: Uuid) -> Result<&Vm> {
        self.state
            .vms
            .iter()
            .find(|vm| vm.id == id)
            .with_context(|| format!("VM {id} no longer exists"))
    }

    fn vm_mut(&mut self, id: Uuid) -> Result<&mut Vm> {
        self.state
            .vms
            .iter_mut()
            .find(|vm| vm.id == id)
            .with_context(|| format!("VM {id} no longer exists"))
    }

    fn refresh(&mut self) {
        if self.modal.is_none() && self.last_status.elapsed() >= STATUS_REFRESH {
            self.last_status = Instant::now();
            let vms: Vec<_> = self
                .state
                .vms
                .iter()
                .map(|vm| (vm.id, RuntimeVm::from(vm)))
                .collect();
            for (id, vm) in vms {
                if let Ok(response) = self.helper_request(Request::Status { vm }) {
                    let status = response.status.unwrap_or_default();
                    if self.status(id) != status {
                        self.metrics.entry(id).or_default().reset();
                    }
                    self.statuses.insert(id, status);
                }
            }
        }
        if self.last_size.elapsed() >= SIZE_REFRESH {
            self.last_size = Instant::now();
            for vm in &self.state.vms {
                if let (Ok(used), Ok(apparent)) = (
                    allocated_bytes(&vm.disk_path()),
                    apparent_bytes(&vm.disk_path()),
                ) {
                    self.sizes.insert(vm.id, (used, apparent));
                }
            }
        }
        if self.modal.is_none() && self.last_metrics.elapsed() >= METRICS_REFRESH {
            self.last_metrics = Instant::now();
            if let Some(vm) = self.selected_vm().cloned()
                && self.status(vm.id) == RuntimeStatus::Running
                && let Ok(response) = self.helper_request(Request::Metrics {
                    vm: RuntimeVm::from(&vm),
                })
                && let Some(metrics) = response.metrics
            {
                self.metrics.entry(vm.id).or_default().ingest(metrics);
            }
        }
        self.tick_pending();
    }

    fn tick_pending(&mut self) {
        if let Some(pending) = self.pending_start.take() {
            if pending.since.elapsed() > Duration::from_secs(90) {
                self.notice = "Timed out waiting for the previous VM to stop".into();
            } else if self.status(pending.waiting_for).is_active() {
                self.pending_start = Some(pending);
            } else if let Err(error) = self.start_now(pending.target) {
                self.notice = format!("Start failed: {error:#}");
            }
        }
        if let Some((id, since)) = self.pending_viewer.take() {
            if since.elapsed() > Duration::from_secs(30) {
                self.notice = "VM started, but its console did not become ready".into();
            } else if self.status(id) != RuntimeStatus::Running {
                self.pending_viewer = Some((id, since));
            } else {
                let result = self
                    .vm(id)
                    .cloned()
                    .map(|vm| RuntimeVm::from(&vm))
                    .and_then(|vm| self.helper_request(Request::ConsoleUri { vm }))
                    .and_then(|response| {
                        launch_viewer(
                            response
                                .console_uri
                                .as_deref()
                                .context("helper returned no console address")?,
                        )
                    });
                match result {
                    Ok(()) => self.notice = "Opened the native SPICE console".into(),
                    Err(error) if error.to_string().starts_with("no graphical display") => {
                        self.notice = format!("Error: {error:#}");
                    }
                    Err(_) => self.pending_viewer = Some((id, since)),
                }
            }
        }
    }

    fn move_selection(&mut self, delta: isize) {
        match self.focus {
            Focus::Vms => {
                self.selected_vm = move_index(self.selected_vm, self.state.vms.len(), delta);
                self.selected_snapshot = 0;
            }
            Focus::Snapshots => {
                let len = self.selected_vm().map_or(0, |vm| vm.snapshots.len());
                self.selected_snapshot = move_index(self.selected_snapshot, len, delta);
            }
        }
    }

    fn handle_key(&mut self, key: KeyEvent) -> Result<()> {
        if key.kind != KeyEventKind::Press {
            return Ok(());
        }
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('c' | 'q'))
        {
            self.modal = None;
            self.should_quit = true;
            return Ok(());
        }
        if self.modal.is_some() {
            return self.handle_modal_key(key);
        }
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => self.should_quit = true,
            KeyCode::Char('?') => self.modal = Some(Modal::Help),
            KeyCode::Char('i') => self.modal = Some(Modal::Info),
            KeyCode::Tab | KeyCode::Char('h') | KeyCode::Char('l') => {
                self.focus = match self.focus {
                    Focus::Vms => Focus::Snapshots,
                    Focus::Snapshots => Focus::Vms,
                }
            }
            KeyCode::Down | KeyCode::Char('j') => self.move_selection(1),
            KeyCode::Up | KeyCode::Char('k') => self.move_selection(-1),
            KeyCode::Enter => self.open_or_start()?,
            KeyCode::Char('S') => self.confirm_force_off(),
            KeyCode::Char('s') => self.shutdown_selected()?,
            KeyCode::Char('a') => self.open_create(),
            KeyCode::Char('c') => self.open_clone(),
            KeyCode::Char('n') => self.open_snapshot(),
            KeyCode::Char('r') => self.open_rename(),
            KeyCode::Char('R') => self.open_restore(),
            KeyCode::Char('d') => self.open_delete(),
            KeyCode::Char('g') => self.cycle_network()?,
            KeyCode::Char('v') => self.open_display()?,
            KeyCode::Char('u') => self.open_share()?,
            KeyCode::Char('f') => self.open_finalize(),
            KeyCode::Char('e') => self.open_path_input(false),
            KeyCode::Char('M') => self.open_path_input(true),
            _ => {}
        }
        Ok(())
    }

    fn open_or_start(&mut self) -> Result<()> {
        let vm = self.selected_vm().context("no VM selected")?.clone();
        match self.status(vm.id) {
            RuntimeStatus::Running => {
                self.pending_viewer = Some((vm.id, Instant::now()));
                return Ok(());
            }
            RuntimeStatus::Paused | RuntimeStatus::Sleeping => {
                self.helper_request(Request::Wake {
                    vm: RuntimeVm::from(&vm),
                })?;
                self.pending_viewer = Some((vm.id, Instant::now()));
                self.notice = format!("Waking “{}”…", vm.name);
                return Ok(());
            }
            RuntimeStatus::Unknown => bail!("{} is in an unknown libvirt state", vm.name),
            RuntimeStatus::Stopped | RuntimeStatus::Missing => {}
        }
        if let Some(running) = self
            .state
            .vms
            .iter()
            .find(|other| self.status(other.id).is_active())
            .cloned()
        {
            self.helper_request(Request::Shutdown {
                vm: RuntimeVm::from(&running),
            })?;
            self.pending_start = Some(PendingStart {
                target: vm.id,
                waiting_for: running.id,
                since: Instant::now(),
            });
            self.notice = format!("Stopping “{}”, then starting “{}”…", running.name, vm.name);
        } else {
            self.start_now(vm.id)?;
        }
        Ok(())
    }

    fn start_now(&mut self, id: Uuid) -> Result<()> {
        let vm = self.vm(id)?.clone();
        self.helper_request(Request::Start {
            vm: RuntimeVm::from(&vm),
        })?;
        self.statuses.insert(id, RuntimeStatus::Running);
        self.pending_viewer = Some((id, Instant::now()));
        self.notice = format!("Starting “{}”…", vm.name);
        Ok(())
    }

    fn shutdown_selected(&mut self) -> Result<()> {
        let vm = self.selected_vm().context("no VM selected")?.clone();
        match self.status(vm.id) {
            RuntimeStatus::Running => {}
            RuntimeStatus::Paused | RuntimeStatus::Sleeping => {
                self.notice = format!(
                    "“{}” is paused; Enter wakes it, Shift+S force-powers it off",
                    vm.name
                );
                return Ok(());
            }
            RuntimeStatus::Stopped | RuntimeStatus::Missing => {
                self.notice = format!("“{}” is already stopped", vm.name);
                return Ok(());
            }
            RuntimeStatus::Unknown => bail!("{} is in an unknown libvirt state", vm.name),
        }
        self.helper_request(Request::Shutdown {
            vm: RuntimeVm::from(&vm),
        })?;
        self.notice = format!(
            "Asked Windows to shut down “{}”; Shift+S forces it off if Windows ignores this",
            vm.name
        );
        Ok(())
    }

    fn confirm_force_off(&mut self) {
        if let Some(vm) = self.selected_vm() {
            self.modal = Some(Modal::Confirm {
                title: " Force power off ".into(),
                message: format!(
                    "Cut power to “{}”? Unsaved guest data may be lost.",
                    vm.name
                ),
                action: ConfirmAction::ForceOff(vm.id),
            });
        }
    }

    fn open_create(&mut self) {
        self.modal = Some(Modal::Input {
            title: " New Windows VM · 1/5 ".into(),
            prompt: "Name".into(),
            value: String::new(),
            action: InputAction::Create(CreateDraft::default(), CreateField::Name),
        });
    }

    fn open_clone(&mut self) {
        if let Some(vm) = self.selected_vm() {
            self.modal = Some(Modal::Input {
                title: " Clone VM ".into(),
                prompt: "New VM name".into(),
                value: format!("{} copy", vm.name),
                action: InputAction::Clone(vm.id),
            });
        }
    }

    fn open_snapshot(&mut self) {
        if let Some(vm) = self.selected_vm() {
            self.modal = Some(Modal::Input {
                title: " Create snapshot ".into(),
                prompt: "Snapshot name (VM must be stopped)".into(),
                value: format!("Snapshot {}", Utc::now().format("%Y-%m-%d %H:%M")),
                action: InputAction::Snapshot(vm.id),
            });
        }
    }

    fn open_rename(&mut self) {
        match self.focus {
            Focus::Vms => {
                if let Some(vm) = self.selected_vm() {
                    self.modal = Some(Modal::Input {
                        title: " Rename VM ".into(),
                        prompt: "New name (VM must be stopped)".into(),
                        value: vm.name.clone(),
                        action: InputAction::RenameVm(vm.id),
                    });
                }
            }
            Focus::Snapshots => {
                if let (Some(vm), Some(snapshot)) = (self.selected_vm(), self.selected_snapshot()) {
                    self.modal = Some(Modal::Input {
                        title: " Rename snapshot ".into(),
                        prompt: "New name".into(),
                        value: snapshot.name.clone(),
                        action: InputAction::RenameSnapshot(vm.id, snapshot.id),
                    });
                }
            }
        }
    }

    fn open_restore(&mut self) {
        if let (Some(vm), Some(snapshot)) = (self.selected_vm(), self.selected_snapshot()) {
            self.modal = Some(Modal::Confirm {
                title: " Restore snapshot ".into(),
                message: format!(
                    "Restore “{}”? The current state is kept as a safety snapshot.",
                    snapshot.name
                ),
                action: ConfirmAction::Restore {
                    vm: vm.id,
                    snapshot: snapshot.id,
                },
            });
        }
    }

    fn open_delete(&mut self) {
        let target = match self.focus {
            Focus::Vms => self.selected_vm().map(|vm| DeleteTarget::Vm {
                id: vm.id,
                name: vm.name.clone(),
            }),
            Focus::Snapshots => self.selected_vm().and_then(|vm| {
                self.selected_snapshot()
                    .map(|snapshot| DeleteTarget::Snapshot {
                        vm: vm.id,
                        id: snapshot.id,
                        name: snapshot.name.clone(),
                    })
            }),
        };
        if let Some(target) = target {
            let expected = match &target {
                DeleteTarget::Vm { name, .. } | DeleteTarget::Snapshot { name, .. } => name.clone(),
            };
            self.modal = Some(Modal::Delete {
                target,
                expected,
                value: String::new(),
            });
        }
    }

    fn open_finalize(&mut self) {
        if let Some(vm) = self.selected_vm()
            && (vm.install_iso.is_some() || vm.virtio_iso.is_some())
        {
            let installing = vm.phase == VmPhase::Installing;
            self.modal = Some(Modal::Confirm {
                title: if installing {
                    " Finish Windows setup "
                } else if vm
                    .virtio_iso
                    .as_ref()
                    .is_some_and(|path| *path == guest_support_iso_path(&self.store))
                {
                    " Detach Windows integration CD "
                } else {
                    " Detach guest tools "
                }
                .into(),
                message: if installing {
                    "Detach installer media and boot from the VM disk?"
                } else if vm
                    .virtio_iso
                    .as_ref()
                    .is_some_and(|path| *path == guest_support_iso_path(&self.store))
                {
                    "Detach QEMU_TUI_TOOLS? The installed Windows components remain available."
                } else {
                    "Detach the VirtIO guest-tools media?"
                }
                .into(),
                action: ConfirmAction::Finalize(vm.id),
            });
        }
    }

    fn open_display(&mut self) -> Result<()> {
        let vm = self.selected_vm().context("no VM selected")?.clone();
        let profile = vm.display.next();
        if self.status(vm.id).is_active() {
            self.modal = Some(Modal::Confirm {
                title: " Change display integration ".into(),
                message: format!(
                    "“{}” is running. The display adapter ({} → {}) can only change while it is stopped. Ask Windows to shut down now? Press v again once it has stopped.",
                    vm.name,
                    vm.display.label(),
                    profile.label()
                ),
                action: ConfirmAction::Shutdown(vm.id),
            });
            return Ok(());
        }
        if profile == DisplayProfile::SpiceAutoResize {
            let drivers = virtio_iso_path(&self.store);
            if !drivers.is_file() {
                bail!("VirtIO guest tools are missing; run `qemu-tui download-drivers` first");
            }
        }
        self.modal = Some(Modal::Confirm {
            title: " Change display integration ".into(),
            message: match profile {
                DisplayProfile::SpiceAutoResize => "Enable QXL auto-resize and attach the guest-tools CD? In Windows, run virtio-win-guest-tools.exe as Administrator and reboot once.",
                DisplayProfile::CompatibleVga => "Switch back to compatible VGA? Use this recovery option if the QXL guest driver does not start correctly.",
            }
            .into(),
            action: ConfirmAction::Display { vm: vm.id, profile },
        });
        Ok(())
    }

    fn open_share(&mut self) -> Result<()> {
        let vm = self.selected_vm().context("no VM selected")?.clone();
        self.modal = Some(Modal::ShareMenu {
            vm: vm.id,
            selected: 0,
        });
        Ok(())
    }

    fn open_path_input(&mut self, moving: bool) {
        if let Some(vm) = self.selected_vm() {
            let action = if moving {
                InputAction::Move(vm.id)
            } else {
                InputAction::Export(vm.id)
            };
            self.modal = Some(Modal::Input {
                title: if moving {
                    " Move to external Btrfs "
                } else {
                    " Export portable bundle "
                }
                .into(),
                prompt: if moving {
                    "Existing user-owned Btrfs mount directory"
                } else {
                    "Existing destination directory"
                }
                .into(),
                value: String::new(),
                action,
            });
        }
    }

    fn cycle_network(&mut self) -> Result<()> {
        let vm = self.selected_vm().context("no VM selected")?.clone();
        if self.status(vm.id).is_active() {
            bail!("stop the VM before changing its network route");
        }
        let next = vm.network.next();
        self.vm_mut(vm.id)?.network = next;
        let updated = self.vm(vm.id)?.clone();
        if let Err(error) = self.helper_request(Request::SetNetwork {
            vm: RuntimeVm::from(&updated),
        }) {
            self.vm_mut(vm.id)?.network = vm.network;
            return Err(error);
        }
        self.store.save(&self.state)?;
        self.notice = format!("Network: {}", next.label());
        Ok(())
    }

    fn handle_modal_key(&mut self, key: KeyEvent) -> Result<()> {
        if let Some(Modal::ShareMenu { vm, selected }) = self.modal.as_mut() {
            match key.code {
                KeyCode::Esc => self.modal = None,
                KeyCode::Down | KeyCode::Char('j') => *selected = (*selected + 1) % 5,
                KeyCode::Up | KeyCode::Char('k') => *selected = (*selected + 4) % 5,
                KeyCode::Enter => {
                    let vm = *vm;
                    let selected = *selected;
                    self.modal = None;
                    self.execute_share_choice(vm, selected)?;
                }
                _ => {}
            }
            return Ok(());
        }
        match key.code {
            KeyCode::Esc => self.modal = None,
            KeyCode::Enter => {
                let modal = self.modal.take();
                let retry = modal.clone();
                let result = match modal {
                    Some(Modal::Input { value, action, .. }) => self.submit_input(action, value),
                    Some(Modal::Delete {
                        target,
                        expected,
                        value,
                    }) => {
                        if value == expected {
                            self.execute_delete(target)
                        } else {
                            self.notice = "Name did not match; nothing was deleted".into();
                            Ok(())
                        }
                    }
                    Some(Modal::Confirm { action, .. }) => self.execute_confirm(action),
                    Some(Modal::Help | Modal::Info | Modal::ShareMenu { .. }) | None => Ok(()),
                };
                if result.is_err() {
                    self.modal = retry;
                }
                result?;
            }
            KeyCode::Char('y') => {
                if let Some(Modal::Confirm { action, .. }) = self.modal.take() {
                    self.execute_confirm(action)?;
                }
            }
            KeyCode::Char('n') => {
                if matches!(self.modal, Some(Modal::Confirm { .. })) {
                    self.modal = None;
                } else {
                    self.edit_modal('n');
                }
            }
            KeyCode::Backspace => {
                if let Some(value) = modal_value_mut(&mut self.modal) {
                    value.pop();
                }
            }
            KeyCode::Char(character)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                self.edit_modal(character)
            }
            _ => {}
        }
        Ok(())
    }

    fn edit_modal(&mut self, character: char) {
        if let Some(value) = modal_value_mut(&mut self.modal)
            && value.chars().count() < 300
        {
            value.push(character);
        }
    }

    fn paste_modal(&mut self, pasted: &str) {
        let Some(value) = modal_value_mut(&mut self.modal) else {
            return;
        };
        let remaining = 300_usize.saturating_sub(value.chars().count());
        value.extend(
            pasted
                .chars()
                .filter(|character| !character.is_control())
                .take(remaining),
        );
        self.notice = "Pasted text — edit it if needed, then press Enter".into();
    }

    fn submit_input(&mut self, action: InputAction, value: String) -> Result<()> {
        match action {
            InputAction::Create(mut draft, field) => self.advance_create(&mut draft, field, value),
            InputAction::Clone(source) => self.clone_vm(source, &value),
            InputAction::Snapshot(vm) => self.create_snapshot(vm, &value),
            InputAction::RenameVm(vm) => self.rename_vm(vm, &value),
            InputAction::RenameSnapshot(vm, snapshot) => self.rename_snapshot(vm, snapshot, &value),
            InputAction::Export(vm) => self.export_vm(vm, value),
            InputAction::Move(vm) => self.move_vm(vm, value),
            InputAction::SharedFolder(vm) => self.set_custom_shared_folder(vm, value),
        }
    }

    fn execute_share_choice(&mut self, id: Uuid, selected: usize) -> Result<()> {
        match selected {
            0 => {
                let path = self
                    .store
                    .ensure_default_shared_folder(&self.vm(id)?.name)?;
                let read_only = self
                    .vm(id)?
                    .shared_folder
                    .as_ref()
                    .is_some_and(|folder| folder.read_only);
                self.apply_shared_folder(id, Some(SharedFolder { path, read_only }))
            }
            1 => {
                let value = self
                    .vm(id)?
                    .shared_folder
                    .as_ref()
                    .map_or_else(String::new, |folder| folder.path.display().to_string());
                self.modal = Some(Modal::Input {
                    title: " Choose shared folder ".into(),
                    prompt: "Existing user-owned host directory".into(),
                    value,
                    action: InputAction::SharedFolder(id),
                });
                Ok(())
            }
            2 => {
                let mut folder = self
                    .vm(id)?
                    .shared_folder
                    .clone()
                    .context("attach a shared folder before changing its access mode")?;
                folder.read_only = !folder.read_only;
                self.apply_shared_folder(id, Some(folder))
            }
            3 => self.apply_shared_folder(id, None),
            4 => self.attach_guest_support(id),
            _ => bail!("invalid shared-folder menu choice"),
        }
    }

    fn attach_guest_support(&mut self, id: Uuid) -> Result<()> {
        if self.vm(id)?.phase != VmPhase::Ready {
            bail!("finish Windows installation before attaching the integration CD");
        }
        let virtio_iso = virtio_iso_path(&self.store);
        if !virtio_iso.is_file() {
            bail!("VirtIO drivers are missing; run `qemu-tui download-drivers` first");
        }
        let winfsp_msi = download_winfsp_msi(&self.store)?;
        let support_iso = guest_support_iso_path(&self.store);
        let old_media = self.vm(id)?.virtio_iso.clone();
        self.vm_mut(id)?.virtio_iso = Some(support_iso);
        let updated = self.vm(id)?.clone();
        if let Err(error) = self.helper_request(Request::AttachGuestSupport {
            vm: RuntimeVm::from(&updated),
            winfsp_msi,
            virtio_iso,
        }) {
            self.vm_mut(id)?.virtio_iso = old_media;
            return Err(error);
        }
        self.store.save(&self.state)?;
        self.notice =
            "QEMU_TUI_TOOLS attached — in Windows run INSTALL-QEMU-TUI.cmd as Administrator".into();
        Ok(())
    }

    fn set_custom_shared_folder(&mut self, id: Uuid, value: String) -> Result<()> {
        let path = canonical_directory(&value, "shared folder")?;
        let read_only = self
            .vm(id)?
            .shared_folder
            .as_ref()
            .is_some_and(|folder| folder.read_only);
        self.apply_shared_folder(id, Some(SharedFolder { path, read_only }))
    }

    fn apply_shared_folder(&mut self, id: Uuid, folder: Option<SharedFolder>) -> Result<()> {
        if self.status(id).is_active() {
            bail!("stop the VM before changing its shared folder");
        }
        let old = self.vm(id)?.shared_folder.clone();
        self.vm_mut(id)?.shared_folder = folder;
        let updated = self.vm(id)?.clone();
        if let Err(error) = self.helper_request(Request::SetSharedFolder {
            vm: RuntimeVm::from(&updated),
        }) {
            self.vm_mut(id)?.shared_folder = old;
            return Err(error);
        }
        self.store.save(&self.state)?;
        self.notice = updated.shared_folder.as_ref().map_or_else(
            || "Shared folder detached; host files were kept".into(),
            |folder| {
                format!(
                    "Shared folder: {} ({})",
                    folder.path.display(),
                    folder.mode_label().to_ascii_lowercase()
                )
            },
        );
        Ok(())
    }

    fn advance_create(
        &mut self,
        draft: &mut CreateDraft,
        field: CreateField,
        value: String,
    ) -> Result<()> {
        let (next, title, prompt, default) = match field {
            CreateField::Name => {
                let name = validate_name(&value).map_err(|error| anyhow!(error))?;
                if !self.store.vm_name_available(&self.state, &name, None) {
                    bail!("a VM named “{name}” already exists");
                }
                draft.name = name;
                (
                    CreateField::WindowsIso,
                    " New Windows VM · 2/5 ",
                    "Absolute path to a Windows ISO",
                    String::new(),
                )
            }
            CreateField::WindowsIso => {
                let iso = canonical_file(&value, "Windows ISO")?;
                draft.windows_iso = iso.display().to_string();
                (
                    CreateField::Ram,
                    " New Windows VM · 3/5 ",
                    "RAM in MiB",
                    "8192".into(),
                )
            }
            CreateField::Ram => {
                draft.ram_mib = value
                    .trim()
                    .parse()
                    .context("RAM must be a number in MiB")?;
                if !(1024..=1_048_576).contains(&draft.ram_mib) {
                    bail!("RAM must be between 1024 and 1048576 MiB");
                }
                (
                    CreateField::Cpus,
                    " New Windows VM · 4/5 ",
                    "Virtual CPUs",
                    "4".into(),
                )
            }
            CreateField::Cpus => {
                draft.cpus = value.trim().parse().context("CPU count must be a number")?;
                if !(1..=128).contains(&draft.cpus) {
                    bail!("CPU count must be between 1 and 128");
                }
                (
                    CreateField::Disk,
                    " New Windows VM · 5/5 ",
                    "Virtual disk size in GiB",
                    "128".into(),
                )
            }
            CreateField::Disk => {
                let disk_gib: u32 = value.trim().parse().context("disk size must be a number")?;
                if !(16..=16_384).contains(&disk_gib) {
                    bail!("disk must be between 16 and 16384 GiB");
                }
                return self.create_vm(draft.clone(), disk_gib);
            }
        };
        self.modal = Some(Modal::Input {
            title: title.into(),
            prompt: prompt.into(),
            value: default,
            action: InputAction::Create(draft.clone(), next),
        });
        Ok(())
    }

    fn create_vm(&mut self, draft: CreateDraft, disk_gib: u32) -> Result<()> {
        let windows_iso = canonical_file(&draft.windows_iso, "Windows ISO")?;
        let drivers = virtio_iso_path(&self.store);
        if !drivers.is_file() {
            bail!("VirtIO drivers are missing; run `qemu-tui download-drivers` first");
        }
        let drivers = drivers.canonicalize()?;
        let id = Uuid::new_v4();
        let shared_folder = self.store.ensure_default_shared_folder(&draft.name)?;
        let vm = Vm {
            id,
            name: draft.name,
            package_root: self.store.package_root(id),
            filesystem_uuid: None,
            ram_mib: draft.ram_mib,
            cpus: draft.cpus,
            disk_gib,
            network: NetworkProfile::HostRoute,
            display: DisplayProfile::SpiceAutoResize,
            shared_folder: Some(SharedFolder {
                path: shared_folder,
                read_only: false,
            }),
            phase: VmPhase::Installing,
            install_iso: Some(windows_iso.clone()),
            virtio_iso: Some(drivers.clone()),
            created_at: Utc::now(),
            snapshots: Vec::new(),
        };
        self.helper_request(Request::Create {
            vm: RuntimeVm::from(&vm),
            windows_iso,
            virtio_iso: Some(drivers),
        })?;
        self.state.vms.push(vm);
        self.selected_vm = self.state.vms.len() - 1;
        self.store.save(&self.state)?;
        self.notice = "VM created. Press Enter to start Windows setup.".into();
        Ok(())
    }

    fn clone_vm(&mut self, source_id: Uuid, name: &str) -> Result<()> {
        let name = validate_name(name).map_err(|error| anyhow!(error))?;
        if !self.store.vm_name_available(&self.state, &name, None) {
            bail!("a VM named “{name}” already exists");
        }
        if self.status(source_id).is_active() {
            bail!("stop the source VM before cloning it");
        }
        let source = self.vm(source_id)?.clone();
        let id = Uuid::new_v4();
        let shared_folder = self.store.ensure_default_shared_folder(&name)?;
        let mut destination = source.clone();
        destination.id = id;
        destination.name = name;
        destination.package_root = self.store.package_root(id);
        destination.filesystem_uuid = None;
        destination.shared_folder = Some(SharedFolder {
            path: shared_folder,
            read_only: false,
        });
        destination.created_at = Utc::now();
        destination.snapshots.clear();
        self.helper_request(Request::Clone {
            source: RuntimeVm::from(&source),
            destination: RuntimeVm::from(&destination),
        })?;
        self.state.vms.push(destination);
        self.selected_vm = self.state.vms.len() - 1;
        self.store.save(&self.state)?;
        self.notice = "VM cloned using a Btrfs snapshot".into();
        Ok(())
    }

    fn create_snapshot(&mut self, vm_id: Uuid, name: &str) -> Result<()> {
        let name = validate_name(name).map_err(|error| anyhow!(error))?;
        if self.status(vm_id).is_active() {
            bail!("stop the VM before taking a crash-consistent snapshot");
        }
        if self
            .vm(vm_id)?
            .snapshots
            .iter()
            .any(|snapshot| snapshot.name.eq_ignore_ascii_case(&name))
        {
            bail!("that snapshot name is already in use");
        }
        let vm = self.vm(vm_id)?.clone();
        let snapshot = Snapshot {
            id: Uuid::new_v4(),
            name,
            created_at: Utc::now(),
        };
        self.helper_request(Request::CreateSnapshot {
            vm: RuntimeVm::from(&vm),
            snapshot: snapshot.clone(),
        })?;
        self.vm_mut(vm_id)?.snapshots.push(snapshot);
        self.store.save(&self.state)?;
        self.notice = "Read-only Btrfs snapshot created".into();
        Ok(())
    }

    fn rename_vm(&mut self, id: Uuid, name: &str) -> Result<()> {
        let name = validate_name(name).map_err(|error| anyhow!(error))?;
        if !self.store.vm_name_available(&self.state, &name, Some(id)) {
            bail!("a VM named “{name}” already exists");
        }
        if self.status(id).is_active() {
            bail!("stop the VM before renaming it");
        }
        let old_vm = self.vm(id)?.clone();
        let old_default = self.store.default_shared_folder(&old_vm.name);
        let new_default = self.store.default_shared_folder(&name);
        let move_default = old_vm
            .shared_folder
            .as_ref()
            .is_some_and(|folder| folder.path == old_default);
        if move_default && new_default.exists() {
            bail!(
                "default shared folder already exists: {}",
                new_default.display()
            );
        }
        if move_default {
            std::fs::rename(&old_default, &new_default)
                .context("moving the VM's default shared folder")?;
        }
        {
            let vm = self.vm_mut(id)?;
            vm.name = name.clone();
            if move_default {
                vm.shared_folder
                    .as_mut()
                    .context("shared folder disappeared")?
                    .path = new_default.clone();
            }
        }
        let vm = self.vm(id)?.clone();
        if let Err(error) = self.helper_request(Request::Define {
            vm: RuntimeVm::from(&vm),
        }) {
            *self.vm_mut(id)? = old_vm;
            if move_default {
                let _ = std::fs::rename(&new_default, &old_default);
            }
            return Err(error);
        }
        self.store.save(&self.state)?;
        self.notice = format!("Renamed VM to “{name}”");
        Ok(())
    }

    fn rename_snapshot(&mut self, vm_id: Uuid, snapshot_id: Uuid, name: &str) -> Result<()> {
        let name = validate_name(name).map_err(|error| anyhow!(error))?;
        let vm = self.vm_mut(vm_id)?;
        if vm
            .snapshots
            .iter()
            .any(|snapshot| snapshot.id != snapshot_id && snapshot.name.eq_ignore_ascii_case(&name))
        {
            bail!("that snapshot name is already in use");
        }
        vm.snapshots
            .iter_mut()
            .find(|snapshot| snapshot.id == snapshot_id)
            .context("snapshot no longer exists")?
            .name = name;
        self.store.save(&self.state)?;
        self.notice = "Snapshot renamed".into();
        Ok(())
    }

    fn export_vm(&mut self, id: Uuid, path: String) -> Result<()> {
        let destination = canonical_directory(&path, "export directory")?;
        let vm = self.vm(id)?.clone();
        self.helper_request(Request::Export {
            vm: RuntimeVm::from(&vm),
            destination,
            include_snapshots: true,
            snapshots: vm.snapshots.clone(),
        })?;
        self.notice = "Exported a compressed QCOW2 bundle with checksums".into();
        Ok(())
    }

    fn move_vm(&mut self, id: Uuid, path: String) -> Result<()> {
        let destination_directory = canonical_directory(&path, "Btrfs destination")?;
        let vm = self.vm(id)?.clone();
        let response = self.helper_request(Request::MoveToBtrfs {
            vm: RuntimeVm::from(&vm),
            destination_directory,
        })?;
        let moved = response.moved.context("helper returned no move result")?;
        let vm = self.vm_mut(id)?;
        vm.package_root = moved.package_root;
        vm.filesystem_uuid = Some(moved.filesystem_uuid);
        self.store.save(&self.state)?;
        self.notice = "VM moved; it now runs directly from external Btrfs storage".into();
        Ok(())
    }

    fn execute_confirm(&mut self, action: ConfirmAction) -> Result<()> {
        match action {
            ConfirmAction::ForceOff(id) => {
                let vm = self.vm(id)?.clone();
                self.helper_request(Request::ForceOff {
                    vm: RuntimeVm::from(&vm),
                })?;
                self.statuses.insert(id, RuntimeStatus::Stopped);
                self.notice = format!("Powered off “{}”", vm.name);
            }
            ConfirmAction::Shutdown(id) => {
                let vm = self.vm(id)?.clone();
                self.helper_request(Request::Shutdown {
                    vm: RuntimeVm::from(&vm),
                })?;
                self.notice = format!(
                    "Asked Windows to shut down “{}”; press v once it has stopped (Shift+S forces it off)",
                    vm.name
                );
            }
            ConfirmAction::Finalize(id) => {
                if self.status(id).is_active() {
                    bail!("stop the VM before detaching media");
                }
                let old = self.vm(id)?.clone();
                let detached_media = [&old.install_iso, &old.virtio_iso]
                    .into_iter()
                    .flatten()
                    .cloned()
                    .collect();
                {
                    let vm = self.vm_mut(id)?;
                    if vm.phase == VmPhase::Installing {
                        vm.phase = VmPhase::Ready;
                    }
                    vm.install_iso = None;
                    vm.virtio_iso = None;
                }
                let vm = self.vm(id)?.clone();
                if let Err(error) = self.helper_request(Request::FinalizeInstall {
                    vm: RuntimeVm::from(&vm),
                    detached_media,
                }) {
                    *self.vm_mut(id)? = old;
                    return Err(error);
                }
                self.store.save(&self.state)?;
                self.notice = if old.phase == VmPhase::Installing {
                    "Installer media detached; VM is ready"
                } else {
                    "Guest-tools media detached"
                }
                .into();
            }
            ConfirmAction::Display { vm: id, profile } => {
                if self.status(id).is_active() {
                    bail!("stop the VM before changing its display adapter");
                }
                let old = self.vm(id)?.clone();
                let guest_tools = (profile == DisplayProfile::SpiceAutoResize)
                    .then(|| virtio_iso_path(&self.store).canonicalize())
                    .transpose()?;
                {
                    let vm = self.vm_mut(id)?;
                    vm.display = profile;
                    if let Some(guest_tools) = guest_tools {
                        vm.virtio_iso = Some(guest_tools);
                    }
                }
                let vm = self.vm(id)?.clone();
                if let Err(error) = self.helper_request(Request::SetDisplay {
                    vm: RuntimeVm::from(&vm),
                }) {
                    *self.vm_mut(id)? = old;
                    return Err(error);
                }
                self.store.save(&self.state)?;
                self.notice = match profile {
                    DisplayProfile::SpiceAutoResize => "Adaptive display enabled. Boot Windows, run virtio-win-guest-tools.exe from the attached CD as Administrator, then reboot Windows once.",
                    DisplayProfile::CompatibleVga => "Compatible VGA display restored",
                }
                .into();
            }
            ConfirmAction::Restore { vm: id, snapshot } => {
                if self.status(id).is_active() {
                    bail!("stop the VM before restoring a snapshot");
                }
                let vm = self.vm(id)?.clone();
                let snapshot = vm
                    .snapshots
                    .iter()
                    .find(|item| item.id == snapshot)
                    .cloned()
                    .context("snapshot no longer exists")?;
                let safety = Snapshot {
                    id: Uuid::new_v4(),
                    name: format!("Before restore {}", Utc::now().format("%Y-%m-%d %H:%M")),
                    created_at: Utc::now(),
                };
                self.helper_request(Request::RestoreSnapshot {
                    vm: RuntimeVm::from(&vm),
                    snapshot,
                    safety: safety.clone(),
                })?;
                self.vm_mut(id)?.snapshots.push(safety);
                self.store.save(&self.state)?;
                self.notice = "Snapshot restored; previous state kept as a safety snapshot".into();
            }
        }
        Ok(())
    }

    fn execute_delete(&mut self, target: DeleteTarget) -> Result<()> {
        match target {
            DeleteTarget::Vm { id, name } => {
                if self.status(id).is_active() {
                    bail!("stop the VM before deleting it");
                }
                let vm = self.vm(id)?.clone();
                self.helper_request(Request::Remove {
                    vm: RuntimeVm::from(&vm),
                })?;
                self.state.vms.retain(|vm| vm.id != id);
                self.statuses.remove(&id);
                self.metrics.remove(&id);
                self.sizes.remove(&id);
                self.selected_vm = self.selected_vm.min(self.state.vms.len().saturating_sub(1));
                self.selected_snapshot = 0;
                self.store.save(&self.state)?;
                self.notice = vm.shared_folder.as_ref().map_or_else(
                    || format!("Permanently deleted “{name}”"),
                    |folder| {
                        format!(
                            "Permanently deleted “{name}”; shared files kept at {}",
                            folder.path.display()
                        )
                    },
                );
            }
            DeleteTarget::Snapshot {
                vm: vm_id,
                id,
                name,
            } => {
                if self.status(vm_id).is_active() {
                    bail!("stop the VM before deleting a snapshot");
                }
                let vm = self.vm(vm_id)?.clone();
                let snapshot = vm
                    .snapshots
                    .iter()
                    .find(|snapshot| snapshot.id == id)
                    .cloned()
                    .context("snapshot no longer exists")?;
                self.helper_request(Request::DeleteSnapshot {
                    vm: RuntimeVm::from(&vm),
                    snapshot,
                })?;
                self.vm_mut(vm_id)?
                    .snapshots
                    .retain(|snapshot| snapshot.id != id);
                self.selected_snapshot = self
                    .selected_snapshot
                    .min(self.vm(vm_id)?.snapshots.len().saturating_sub(1));
                self.store.save(&self.state)?;
                self.notice = format!("Permanently deleted snapshot “{name}”");
            }
        }
        Ok(())
    }
}

fn modal_value_mut(modal: &mut Option<Modal>) -> Option<&mut String> {
    match modal.as_mut()? {
        Modal::Input { value, .. } | Modal::Delete { value, .. } => Some(value),
        _ => None,
    }
}

fn canonical_file(value: &str, label: &str) -> Result<PathBuf> {
    let path = PathBuf::from(value.trim());
    let canonical = path
        .canonicalize()
        .with_context(|| format!("{label} does not exist"))?;
    if !canonical.is_file() {
        bail!("{label} must be a regular file");
    }
    Ok(canonical)
}

fn canonical_directory(value: &str, label: &str) -> Result<PathBuf> {
    let path = PathBuf::from(value.trim());
    let canonical = path
        .canonicalize()
        .with_context(|| format!("{label} does not exist"))?;
    if !canonical.is_dir() {
        bail!("{label} must be a directory");
    }
    Ok(canonical)
}

pub fn run() -> Result<()> {
    let store = Store::discover()?;
    let state = store.load()?;
    eprintln!("Authorizing VM management…");
    let helper = HelperClient::connect();
    let mut app = App::new(store, state, helper);
    let mut terminal = setup_terminal()?;
    let result = run_loop(&mut terminal, &mut app);
    restore_terminal(&mut terminal)?;
    result
}

fn setup_terminal() -> Result<Terminal<CrosstermBackend<Stdout>>> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableBracketedPaste)?;
    let mut terminal = Terminal::new(CrosstermBackend::new(stdout))?;
    terminal.clear()?;
    Ok(terminal)
}

fn restore_terminal(terminal: &mut Terminal<CrosstermBackend<Stdout>>) -> Result<()> {
    disable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        DisableBracketedPaste,
        LeaveAlternateScreen
    )?;
    terminal.show_cursor()?;
    Ok(())
}

fn run_loop(terminal: &mut Terminal<CrosstermBackend<Stdout>>, app: &mut App) -> Result<()> {
    while !app.should_quit {
        app.refresh();
        terminal.draw(|frame| draw(frame, app))?;
        if event::poll(Duration::from_millis(100))? {
            match event::read()? {
                Event::Key(key) => {
                    if let Err(error) = app.handle_key(key) {
                        app.notice = format!("Error: {error:#}");
                    }
                }
                Event::Paste(pasted) => app.paste_modal(&pasted),
                _ => {}
            }
        }
    }
    Ok(())
}

fn draw(frame: &mut ratatui::Frame, app: &mut App) {
    let area = frame.area();
    frame.render_widget(
        Block::default().style(Style::default().bg(app.theme.background)),
        area,
    );
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(12),
            Constraint::Length(3),
        ])
        .split(area);
    draw_header(frame, app, rows[0]);
    draw_main(frame, app, rows[1]);
    draw_footer(frame, app, rows[2]);
    if let Some(modal) = &app.modal {
        draw_modal(frame, app, modal);
    }
}

fn draw_header(frame: &mut ratatui::Frame, app: &App, area: Rect) {
    let title = Line::from(vec![
        Span::styled(
            " QEMU WINDOWS ",
            Style::default()
                .fg(app.theme.background)
                .bg(app.theme.accent)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            "  Omarchy · libvirt · Btrfs",
            Style::default().fg(app.theme.foreground),
        ),
    ]);
    frame.render_widget(
        Paragraph::new(title).block(panel(app, false).borders(Borders::BOTTOM)),
        area,
    );
}

fn draw_main(frame: &mut ratatui::Frame, app: &mut App, area: Rect) {
    let columns = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(38), Constraint::Percentage(62)])
        .split(area);
    draw_vms(frame, app, columns[0]);
    let right = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Percentage(45), Constraint::Percentage(55)])
        .split(columns[1]);
    draw_snapshots(frame, app, right[0]);
    draw_resources(frame, app, right[1]);
}

fn draw_vms(frame: &mut ratatui::Frame, app: &App, area: Rect) {
    let items: Vec<_> = app
        .state
        .vms
        .iter()
        .map(|vm| {
            let (symbol, color) = match app.status(vm.id) {
                RuntimeStatus::Running => ("●", app.theme.green),
                RuntimeStatus::Paused => ("Ⅱ", app.theme.yellow),
                RuntimeStatus::Sleeping => ("☾", app.theme.yellow),
                RuntimeStatus::Stopped | RuntimeStatus::Missing => ("■", app.theme.muted),
                RuntimeStatus::Unknown => ("?", app.theme.red),
            };
            ListItem::new(Line::from(vec![
                Span::styled(format!(" {symbol} "), Style::default().fg(color)),
                Span::styled(&vm.name, Style::default().fg(app.theme.foreground)),
                Span::styled(
                    if vm.phase == VmPhase::Installing {
                        "  setup · media attached"
                    } else if vm
                        .virtio_iso
                        .as_ref()
                        .is_some_and(|path| *path == guest_support_iso_path(&app.store))
                    {
                        "  integration CD attached"
                    } else if vm.virtio_iso.is_some() {
                        "  drivers attached"
                    } else {
                        ""
                    },
                    Style::default().fg(app.theme.yellow),
                ),
                Span::styled(
                    vm.shared_folder.as_ref().map_or("", |folder| {
                        if folder.read_only {
                            "  share ro"
                        } else {
                            "  share rw"
                        }
                    }),
                    Style::default().fg(app.theme.cyan),
                ),
            ]))
        })
        .collect();
    let mut state =
        ListState::default().with_selected((!items.is_empty()).then_some(app.selected_vm));
    frame.render_stateful_widget(
        List::new(items)
            .block(panel(app, app.focus == Focus::Vms).title(" Virtual machines "))
            .highlight_symbol("›")
            .highlight_style(
                Style::default()
                    .bg(app.theme.selection)
                    .add_modifier(Modifier::BOLD),
            ),
        area,
        &mut state,
    );
}

fn draw_snapshots(frame: &mut ratatui::Frame, app: &App, area: Rect) {
    let items: Vec<_> = app
        .selected_vm()
        .map(|vm| {
            vm.snapshots
                .iter()
                .map(|snapshot| {
                    ListItem::new(Line::from(vec![
                        Span::styled(" ◇ ", Style::default().fg(app.theme.cyan)),
                        Span::styled(&snapshot.name, Style::default().fg(app.theme.foreground)),
                        Span::styled(
                            format!("  {}", snapshot.created_at.format("%Y-%m-%d %H:%M")),
                            Style::default().fg(app.theme.muted),
                        ),
                    ]))
                })
                .collect()
        })
        .unwrap_or_default();
    let mut state =
        ListState::default().with_selected((!items.is_empty()).then_some(app.selected_snapshot));
    frame.render_stateful_widget(
        List::new(items)
            .block(panel(app, app.focus == Focus::Snapshots).title(" Snapshots "))
            .highlight_symbol("›")
            .highlight_style(
                Style::default()
                    .bg(app.theme.selection)
                    .add_modifier(Modifier::BOLD),
            ),
        area,
        &mut state,
    );
}

fn draw_resources(frame: &mut ratatui::Frame, app: &App, area: Rect) {
    let block = panel(app, false).title(" Resources ");
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let Some(vm) = app.selected_vm() else {
        frame.render_widget(
            Paragraph::new("No VM yet. Press a to create one.")
                .style(Style::default().fg(app.theme.muted)),
            inner,
        );
        return;
    };
    let status = app.status(vm.id);
    let history = app.metrics.get(&vm.id);
    let latest = history.and_then(|history| history.latest.as_ref());
    if inner.height < 7 || inner.width < 44 {
        let text = resource_lines(app, vm, status, history, latest);
        frame.render_widget(Paragraph::new(text).wrap(Wrap { trim: true }), inner);
        return;
    }
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(1),
        ])
        .split(inner);
    let charts = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
        .split(rows[0]);
    let cpu: Vec<u64> = history
        .map(|history| history.cpu.iter().copied().collect())
        .filter(|data: &Vec<_>| !data.is_empty())
        .unwrap_or_else(|| vec![0]);
    let memory: Vec<u64> = history
        .map(|history| history.memory.iter().copied().collect())
        .filter(|data: &Vec<_>| !data.is_empty())
        .unwrap_or_else(|| vec![0]);
    frame.render_widget(
        Sparkline::default()
            .block(Block::default().title(format!(
                " CPU · {} ",
                latest.map_or_else(
                    || status.label().into(),
                    |m| format!("{:.1}%", m.cpu_percent)
                )
            )))
            .data(&cpu)
            .max(u64::from(vm.cpus) * 10_000)
            .bar_set(symbols::bar::NINE_LEVELS)
            .style(Style::default().fg(app.theme.cyan)),
        charts[0],
    );
    frame.render_widget(
        Sparkline::default()
            .block(Block::default().title(format!(
                " RAM · {} ",
                latest.map_or_else(
                    || status.label().into(),
                    |m| format_bytes(m.memory_used_bytes)
                )
            )))
            .data(&memory)
            .max(u64::from(vm.ram_mib) * 1024 * 1024)
            .bar_set(symbols::bar::NINE_LEVELS)
            .style(Style::default().fg(app.theme.green)),
        charts[1],
    );
    let gauges = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
        .split(rows[1]);
    let cpu_value = latest.map_or(0.0, |metrics| metrics.cpu_percent);
    let memory_value = latest.map_or(0, |metrics| metrics.memory_used_bytes);
    render_gauge(
        frame,
        gauges[0],
        cpu_value / (f64::from(vm.cpus) * 100.0),
        format!("{cpu_value:.1}% / {}%", u32::from(vm.cpus) * 100),
        app.theme.cyan,
        app,
    );
    render_gauge(
        frame,
        gauges[1],
        memory_value as f64 / (u64::from(vm.ram_mib) * 1024 * 1024) as f64,
        format!(
            "{} / {}",
            format_bytes(memory_value),
            format_bytes(u64::from(vm.ram_mib) * 1024 * 1024)
        ),
        app.theme.green,
        app,
    );
    let virtual_bytes = u64::from(vm.disk_gib) * 1024 * 1024 * 1024;
    let disk_used = app.sizes.get(&vm.id).map_or(0, |(used, _)| *used);
    render_gauge(
        frame,
        rows[2],
        disk_used as f64 / virtual_bytes as f64,
        format!(
            "Disk {} allocated / {} virtual",
            format_bytes(disk_used),
            format_bytes(virtual_bytes)
        ),
        app.theme.yellow,
        app,
    );
    let io = history.map_or_else(
        || "Block I/O —".into(),
        |history| {
            format!(
                "Block I/O   R {}/s · W {}/s",
                format_bytes(history.read_rate),
                format_bytes(history.write_rate)
            )
        },
    );
    frame.render_widget(
        Paragraph::new(io).style(Style::default().fg(app.theme.muted)),
        rows[3],
    );
}

fn resource_lines(
    app: &App,
    vm: &Vm,
    status: RuntimeStatus,
    history: Option<&MetricHistory>,
    latest: Option<&RuntimeMetrics>,
) -> Vec<Line<'static>> {
    let cpu = latest.map_or_else(
        || status.label().into(),
        |m| format!("{:.1}%", m.cpu_percent),
    );
    let memory = latest.map_or_else(
        || status.label().into(),
        |m| format!("{} / {} MiB", format_bytes(m.memory_used_bytes), vm.ram_mib),
    );
    let disk = app.sizes.get(&vm.id).map_or_else(
        || "calculating…".into(),
        |(used, _)| format!("{} / {} GiB", format_bytes(*used), vm.disk_gib),
    );
    let io = history.map_or_else(
        || "—".into(),
        |h| {
            format!(
                "R {}/s · W {}/s",
                format_bytes(h.read_rate),
                format_bytes(h.write_rate)
            )
        },
    );
    vec![
        Line::styled(format!("CPU  {cpu}"), Style::default().fg(app.theme.cyan)),
        Line::styled(
            format!("RAM  {memory}"),
            Style::default().fg(app.theme.green),
        ),
        Line::styled(
            format!("Disk {disk}"),
            Style::default().fg(app.theme.yellow),
        ),
        Line::styled(format!("I/O  {io}"), Style::default().fg(app.theme.muted)),
    ]
}

fn render_gauge(
    frame: &mut ratatui::Frame,
    area: Rect,
    ratio: f64,
    label: String,
    color: ratatui::style::Color,
    app: &App,
) {
    frame.render_widget(
        Gauge::default()
            .ratio(ratio.clamp(0.0, 1.0))
            .label(label)
            .gauge_style(Style::default().fg(color).bg(app.theme.selection)),
        area,
    );
}

fn draw_footer(frame: &mut ratatui::Frame, app: &App, area: Rect) {
    let media = app
        .selected_vm()
        .is_some_and(|vm| vm.install_iso.is_some() || vm.virtio_iso.is_some());
    let keys = if media {
        " Enter start/open  s stop  S force off  f detach media  v display  u share  a add  c clone  n snapshot  R restore  g network  d delete  ? help "
    } else {
        " Enter start/open  s stop  S force off  v display  u share  a add  c clone  n snapshot  R restore  g network  d delete  ? help "
    };
    let notice_color = if app.notice.starts_with("Error:") {
        app.theme.red
    } else {
        app.theme.muted
    };
    frame.render_widget(
        Paragraph::new(vec![
            Line::styled(keys, Style::default().fg(app.theme.foreground)),
            Line::styled(
                format!(" {}", app.notice),
                Style::default().fg(notice_color),
            ),
        ])
        .block(panel(app, false).borders(Borders::TOP)),
        area,
    );
}

fn draw_modal(frame: &mut ratatui::Frame, app: &App, modal: &Modal) {
    let height = match modal {
        Modal::Info => 16,
        Modal::Help => 20,
        Modal::ShareMenu { .. } => 17,
        _ => 11,
    };
    let area = centered(70, height, frame.area());
    frame.render_widget(Clear, area);
    let (title, lines): (&str, Vec<Line>) = match modal {
        Modal::Input {
            title,
            prompt,
            value,
            ..
        } => (
            title,
            vec![
                Line::styled(prompt, Style::default().fg(app.theme.muted)),
                Line::from(""),
                Line::styled(
                    format!("> {value}_"),
                    Style::default().fg(app.theme.foreground),
                ),
                Line::from(""),
                Line::styled(
                    "Enter confirm · Esc cancel",
                    Style::default().fg(app.theme.muted),
                ),
            ],
        ),
        Modal::Confirm { title, message, .. } => (
            title,
            vec![
                Line::styled(message, Style::default().fg(app.theme.foreground)),
                Line::from(""),
                Line::styled(
                    "y / Enter confirm · n / Esc cancel",
                    Style::default().fg(app.theme.yellow),
                ),
            ],
        ),
        Modal::Delete {
            expected, value, ..
        } => (
            " Permanent deletion ",
            vec![
                Line::styled(
                    format!("Type exactly: {expected}"),
                    Style::default().fg(app.theme.red),
                ),
                Line::from(""),
                Line::styled(
                    format!("> {value}_"),
                    Style::default().fg(app.theme.foreground),
                ),
                Line::from(""),
                Line::styled(
                    "Enter delete · Esc cancel",
                    Style::default().fg(app.theme.muted),
                ),
            ],
        ),
        Modal::ShareMenu { vm, selected } => {
            let selected_vm = app.vm(*vm).ok();
            let folder = selected_vm.and_then(|vm| vm.shared_folder.as_ref());
            let support_attached = selected_vm
                .and_then(|vm| vm.virtio_iso.as_ref())
                .is_some_and(|path| *path == guest_support_iso_path(&app.store));
            let toggle = folder.map_or("Toggle read-only / read-write", |folder| {
                if folder.read_only {
                    "Switch to read / write"
                } else {
                    "Switch to read only"
                }
            });
            let options = [
                "Use default ~/Documents/QemuTui/<vm-name>",
                "Choose another existing host folder",
                toggle,
                "Detach share (keep host files)",
                if support_attached {
                    "Rebuild / reattach Windows integration CD"
                } else {
                    "Attach Windows integration CD"
                },
            ];
            let mut lines = vec![Line::styled(
                folder.map_or_else(
                    || "Current: detached".into(),
                    |folder| {
                        format!(
                            "Current: {} · {}",
                            folder.path.display(),
                            folder.mode_label()
                        )
                    },
                ),
                Style::default().fg(app.theme.muted),
            )];
            lines.push(Line::styled(
                format!(
                    "Windows support CD: {}",
                    if support_attached {
                        "ATTACHED"
                    } else {
                        "detached"
                    }
                ),
                Style::default().fg(app.theme.muted),
            ));
            lines.push(Line::from(""));
            lines.extend(options.into_iter().enumerate().map(|(index, option)| {
                Line::styled(
                    format!("{} {option}", if index == *selected { "›" } else { " " }),
                    Style::default()
                        .fg(if index == *selected {
                            app.theme.accent
                        } else {
                            app.theme.foreground
                        })
                        .add_modifier(if index == *selected {
                            Modifier::BOLD
                        } else {
                            Modifier::empty()
                        }),
                )
            }));
            lines.push(Line::from(""));
            lines.push(Line::styled(
                "Then in Windows: open QEMU_TUI_TOOLS and run INSTALL-QEMU-TUI.cmd",
                Style::default().fg(app.theme.muted),
            ));
            lines.push(Line::styled(
                "j/k select · Enter apply · Esc cancel",
                Style::default().fg(app.theme.muted),
            ));
            (" Shared folder ", lines)
        }
        Modal::Help => (
            " Help ",
            vec![
                Line::from("Enter start/open console · s graceful stop · Shift+S force off"),
                Line::from("a create · c clone · n snapshot · R restore · r rename"),
                Line::from(
                    "g cycle network · v display · u sharing / Windows setup · f detach media",
                ),
                Line::from("e export · M move"),
                Line::from("Tab/h/l switch pane · j/k move · d delete · i info · q quit"),
                Line::from("Ctrl+C / Ctrl+Q quit cleanly from anywhere"),
                Line::from(""),
                Line::styled(
                    "Windows guest · avoid Omarchy Win-key conflicts (PowerShell/CMD):",
                    Style::default().fg(app.theme.yellow),
                ),
                Line::styled(
                    WINDOWS_DISABLE_HOTKEYS_COMMAND,
                    Style::default().fg(app.theme.cyan),
                ),
                Line::from("Sign out or reboot Windows. Restore with:"),
                Line::styled(
                    WINDOWS_RESTORE_HOTKEYS_COMMAND,
                    Style::default().fg(app.theme.cyan),
                ),
                Line::from(""),
                Line::styled(
                    "Esc closes this window",
                    Style::default().fg(app.theme.muted),
                ),
            ],
        ),
        Modal::Info => {
            let details = app.selected_vm().map_or_else(
                || vec![Line::from("No VM selected")],
                |vm| {
                    vec![
                        Line::from(format!(
                            "{} · {} · {}",
                            vm.name,
                            vm.phase.label(),
                            app.status(vm.id).label()
                        )),
                        Line::from(format!(
                            "{} vCPU · {} MiB RAM · {} GiB disk",
                            vm.cpus, vm.ram_mib, vm.disk_gib
                        )),
                        Line::from(format!("Network: {}", vm.network.label())),
                        Line::from(format!("Display: {}", vm.display.label())),
                        Line::from(vm.shared_folder.as_ref().map_or_else(
                            || "Shared folder: detached".into(),
                            |folder| {
                                format!(
                                    "Shared folder: {} · {}",
                                    folder.path.display(),
                                    folder.mode_label()
                                )
                            },
                        )),
                        Line::from(format!(
                            "Media: Windows {} · tools {}",
                            if vm.install_iso.is_some() {
                                "attached"
                            } else {
                                "detached"
                            },
                            if vm
                                .virtio_iso
                                .as_ref()
                                .is_some_and(|path| *path == guest_support_iso_path(&app.store))
                            {
                                "integration CD"
                            } else if vm.virtio_iso.is_some() {
                                "drivers attached"
                            } else {
                                "detached"
                            }
                        )),
                        Line::from(format!("Snapshots: {}", vm.snapshots.len())),
                        Line::from(format!("Storage: {}", vm.package_root.display())),
                        Line::from(format!("Domain: {}", vm.domain_name())),
                    ]
                },
            );
            (" VM details ", details)
        }
    };
    frame.render_widget(
        Paragraph::new(lines).wrap(Wrap { trim: true }).block(
            panel(app, true)
                .title(title)
                .padding(ratatui::widgets::Padding::uniform(1)),
        ),
        area,
    );
}

fn panel(app: &App, focused: bool) -> Block<'_> {
    Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(if focused {
            app.theme.accent
        } else {
            app.theme.muted
        }))
        .style(
            Style::default()
                .bg(app.theme.background)
                .fg(app.theme.foreground),
        )
}

fn centered(percent_x: u16, height: u16, area: Rect) -> Rect {
    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_x.min(100)) / 2),
            Constraint::Length(height.min(area.height)),
            Constraint::Min(0),
        ])
        .split(area);
    let horizontal = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x.min(100)) / 2),
            Constraint::Percentage(percent_x.min(100)),
            Constraint::Percentage((100 - percent_x.min(100)) / 2),
        ])
        .split(vertical[1]);
    horizontal[1]
}

fn move_index(current: usize, len: usize, delta: isize) -> usize {
    if len == 0 {
        return 0;
    }
    (current as isize + delta).rem_euclid(len as isize) as usize
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;

    fn vm(store: &Store, display: DisplayProfile) -> Vm {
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
            display,
            shared_folder: Some(SharedFolder {
                path: store.default_shared_folder("Work"),
                read_only: false,
            }),
            phase: VmPhase::Ready,
            install_iso: None,
            virtio_iso: None,
            created_at: Utc::now(),
            snapshots: vec![],
        }
    }

    #[test]
    fn navigation_wraps() {
        assert_eq!(move_index(0, 3, -1), 2);
        assert_eq!(move_index(2, 3, 1), 0);
        assert_eq!(move_index(0, 0, 1), 0);
    }

    #[test]
    fn computes_io_rates() {
        assert_eq!(rate(1024, 500), 2048);
    }

    #[test]
    fn windows_hotkey_help_is_reversible_and_current_user_only() {
        assert!(WINDOWS_DISABLE_HOTKEYS_COMMAND.contains("HKCU\\"));
        assert!(WINDOWS_DISABLE_HOTKEYS_COMMAND.contains("NoWinKeys"));
        assert!(WINDOWS_DISABLE_HOTKEYS_COMMAND.contains("REG_DWORD /d 1"));
        assert!(WINDOWS_RESTORE_HOTKEYS_COMMAND.contains("reg.exe delete"));
        assert!(WINDOWS_RESTORE_HOTKEYS_COMMAND.contains("NoWinKeys"));
    }

    #[test]
    fn display_key_offers_vga_fallback_for_an_adaptive_vm() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::for_home(temp.path().to_path_buf());
        let state = State {
            version: 1,
            vms: vec![vm(&store, DisplayProfile::SpiceAutoResize)],
        };
        let mut app = App::new(store, state, Err(anyhow!("helper is not installed")));
        app.handle_key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::NONE))
            .unwrap();
        assert!(matches!(
            app.modal,
            Some(Modal::Confirm {
                action: ConfirmAction::Display {
                    profile: DisplayProfile::CompatibleVga,
                    ..
                },
                ..
            })
        ));
    }

    #[test]
    fn shared_folder_key_opens_management_menu() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::for_home(temp.path().to_path_buf());
        let state = State {
            version: 1,
            vms: vec![vm(&store, DisplayProfile::SpiceAutoResize)],
        };
        let expected = state.vms[0].id;
        let mut app = App::new(store, state, Err(anyhow!("helper is not installed")));
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::NONE))
            .unwrap();
        assert!(matches!(
            app.modal.as_ref(),
            Some(Modal::ShareMenu {
                vm,
                selected: 0
            }) if *vm == expected
        ));
        app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE))
            .unwrap();
        assert!(matches!(
            app.modal.as_ref(),
            Some(Modal::ShareMenu { selected: 4, .. })
        ));
    }

    #[test]
    fn renders_empty_and_compact_layouts() {
        for (width, height) in [(100, 30), (30, 10)] {
            let temp = tempfile::tempdir().unwrap();
            let store = Store::for_home(temp.path().to_path_buf());
            let mut app = App::new(
                store,
                State::default(),
                Err(anyhow!("helper is not installed")),
            );
            app.modal = Some(Modal::Help);
            let backend = TestBackend::new(width, height);
            let mut terminal = Terminal::new(backend).unwrap();
            terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        }
    }

    #[test]
    fn pasted_path_is_inserted_without_submitting() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::for_home(temp.path().to_path_buf());
        let mut app = App::new(
            store,
            State::default(),
            Err(anyhow!("helper is not installed")),
        );
        app.modal = Some(Modal::Input {
            title: " ISO ".into(),
            prompt: "Path".into(),
            value: String::new(),
            action: InputAction::Create(CreateDraft::default(), CreateField::WindowsIso),
        });

        app.paste_modal("/run/media/ziggy/kingluks/ISO\n");
        app.paste_modal("/Windows 11.iso\r\n");

        match app.modal.as_ref().unwrap() {
            Modal::Input { value, action, .. } => {
                assert_eq!(value, "/run/media/ziggy/kingluks/ISO/Windows 11.iso");
                assert!(matches!(
                    action,
                    InputAction::Create(_, CreateField::WindowsIso)
                ));
            }
            _ => panic!("paste submitted or replaced the input modal"),
        }
    }

    #[test]
    fn quit_keys_work_with_and_without_a_modal() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::for_home(temp.path().to_path_buf());
        let mut app = App::new(
            store,
            State::default(),
            Err(anyhow!("helper is not installed")),
        );
        app.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE))
            .unwrap();
        assert!(app.should_quit);

        app.should_quit = false;
        app.open_create();
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL))
            .unwrap();
        assert!(app.should_quit);
        assert!(app.modal.is_none());
    }
}
