use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::Instant;

use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::model::{
    DisplayProfile, NetworkProfile, PortableManifest, SharedFolder, Snapshot, Vm, VmPhase,
    is_normal_absolute,
};
use crate::ops::{VIRTIO_SHA256, VIRTIO_VERSION, WINFSP_SHA256, WINFSP_VERSION};
use crate::{APP_ID, DOMAIN_PREFIX, PROTOCOL_VERSION};

pub const INSTALLED_HELPER: &str = "/usr/local/libexec/qemu-tui-helper";
const PKEXEC: &str = "/usr/bin/pkexec";
const PKTTYAGENT: &str = "/usr/bin/pkttyagent";
const VIRSH: &str = "/usr/bin/virsh";
const BTRFS: &str = "/usr/bin/btrfs";
const QEMU_IMG: &str = "/usr/bin/qemu-img";
const IPTABLES: &str = "/usr/bin/iptables";
const QXL_MODULE: &str = "/usr/lib/qemu/hw-display-qxl.so";
const VIRTIOFSD: &str = "/usr/lib/virtiofsd";
const XORRISO: &str = "/usr/bin/xorriso";
const BSDTAR: &str = "/usr/bin/bsdtar";
const CONNECTION: &str = "qemu:///system";
const WINDOWS_SETUP_CMD: &str = "@echo off\r\n\
setlocal\r\n\
fltmc >nul 2>&1\r\n\
if errorlevel 1 (\r\n\
  powershell.exe -NoProfile -ExecutionPolicy Bypass -Command \"Start-Process -FilePath '%~f0' -Verb RunAs\"\r\n\
  exit /b\r\n\
)\r\n\
title QEMU TUI Windows integration\r\n\
echo Installing WinFsp Core...\r\n\
start \"\" /wait msiexec.exe /i \"%~dp0winfsp.msi\" /passive /norestart\r\n\
set WINFSP_RESULT=%ERRORLEVEL%\r\n\
if not \"%WINFSP_RESULT%\"==\"0\" if not \"%WINFSP_RESULT%\"==\"3010\" goto install_failed\r\n\
echo Installing VirtIO Windows drivers and VirtioFS service...\r\n\
start \"\" /wait msiexec.exe /i \"%~dp0virtio-win-gt-x64.msi\" /passive /norestart\r\n\
set VIRTIO_RESULT=%ERRORLEVEL%\r\n\
if not \"%VIRTIO_RESULT%\"==\"0\" if not \"%VIRTIO_RESULT%\"==\"3010\" goto install_failed\r\n\
sc.exe config VirtioFsSvc start= auto >nul 2>&1\r\n\
sc.exe start VirtioFsSvc >nul 2>&1\r\n\
echo.\r\n\
echo Installation finished. The shared folder normally appears as drive Z: after reboot.\r\n\
choice /C YN /M \"Reboot Windows now\"\r\n\
if errorlevel 2 exit /b 0\r\n\
shutdown.exe /r /t 5 /c \"Finishing QEMU TUI shared-folder setup\"\r\n\
exit /b 0\r\n\
:install_failed\r\n\
echo.\r\n\
echo Installation failed. Leave this window open and note the error code.\r\n\
echo WinFsp result: %WINFSP_RESULT%  VirtIO result: %VIRTIO_RESULT%\r\n\
pause\r\n\
exit /b 1\r\n";
const WINDOWS_SETUP_README: &str = "QEMU TUI Windows integration\r\n\r\n\
Double-click the QEMU_TUI_TOOLS drive or run QEMU-TUI-TOOLS.cmd to open the menu.\r\n\
Choose installation from that menu and approve the Windows administrator prompt.\r\n\
It installs WinFsp Core first, then the VirtIO drivers and VirtioFS service.\r\n\
Run DISABLE-WINDOWS-HOTKEYS.cmd to disable Win+1 and other Windows-key shortcuts\r\n\
for the current account, avoiding conflicts with Omarchy.\r\n\
Run RESTORE-WINDOWS-HOTKEYS.cmd to undo that policy.\r\n\
Sign out or reboot Windows after either change.\r\n\
After reboot, the per-VM shared folder normally appears as drive Z:.\r\n";
const WINDOWS_DISABLE_HOTKEYS_FILE: &str = "DISABLE-WINDOWS-HOTKEYS.cmd";
const WINDOWS_RESTORE_HOTKEYS_FILE: &str = "RESTORE-WINDOWS-HOTKEYS.cmd";
const WINDOWS_TOOLS_MENU_FILE: &str = "QEMU-TUI-TOOLS.cmd";
const WINDOWS_DISABLE_HOTKEYS_CMD: &str = "@echo off\r\n\
setlocal\r\n\
set \"POLICY_KEY=HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Policies\\Explorer\"\r\n\
if /I \"%~1\"==\"/elevated\" set \"POLICY_KEY=HKEY_USERS\\%~2\\Software\\Microsoft\\Windows\\CurrentVersion\\Policies\\Explorer\"\r\n\
reg.exe query \"%POLICY_KEY%\" /v NoWinKeys 2>nul | findstr /R /C:\"NoWinKeys.*0x1\" >nul\r\n\
if not errorlevel 1 goto already_disabled\r\n\
reg.exe add \"%POLICY_KEY%\" /v NoWinKeys /t REG_DWORD /d 1 /f >nul 2>&1\r\n\
if not errorlevel 1 goto changed\r\n\
if /I \"%~1\"==\"/elevated\" goto failed\r\n\
for /f \"tokens=2 delims=,\" %%S in ('whoami.exe /user /fo csv /nh') do set \"USER_SID=%%~S\"\r\n\
if not defined USER_SID goto failed\r\n\
powershell.exe -NoProfile -ExecutionPolicy Bypass -Command \"$p = Start-Process -FilePath '%~f0' -Verb RunAs -ArgumentList '/elevated','%USER_SID%' -PassThru -Wait; exit $p.ExitCode\"\r\n\
exit /b %ERRORLEVEL%\r\n\
:already_disabled\r\n\
echo Windows-key shortcuts are already disabled for this Windows account.\r\n\
pause\r\n\
exit /b 0\r\n\
:changed\r\n\
echo Windows-key shortcuts are disabled for this Windows account.\r\n\
echo Sign out or reboot Windows for the policy to take effect.\r\n\
pause\r\n\
exit /b 0\r\n\
:failed\r\n\
echo Could not update the Windows hotkey policy.\r\n\
pause\r\n\
exit /b 1\r\n";
const WINDOWS_RESTORE_HOTKEYS_CMD: &str = "@echo off\r\n\
setlocal\r\n\
set \"POLICY_KEY=HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Policies\\Explorer\"\r\n\
if /I \"%~1\"==\"/elevated\" set \"POLICY_KEY=HKEY_USERS\\%~2\\Software\\Microsoft\\Windows\\CurrentVersion\\Policies\\Explorer\"\r\n\
reg.exe query \"%POLICY_KEY%\" /v NoWinKeys >nul 2>&1\r\n\
if errorlevel 1 goto already_enabled\r\n\
reg.exe delete \"%POLICY_KEY%\" /v NoWinKeys /f >nul 2>&1\r\n\
if not errorlevel 1 goto changed\r\n\
if /I \"%~1\"==\"/elevated\" goto failed\r\n\
for /f \"tokens=2 delims=,\" %%S in ('whoami.exe /user /fo csv /nh') do set \"USER_SID=%%~S\"\r\n\
if not defined USER_SID goto failed\r\n\
powershell.exe -NoProfile -ExecutionPolicy Bypass -Command \"$p = Start-Process -FilePath '%~f0' -Verb RunAs -ArgumentList '/elevated','%USER_SID%' -PassThru -Wait; exit $p.ExitCode\"\r\n\
exit /b %ERRORLEVEL%\r\n\
:already_enabled\r\n\
echo Windows-key shortcuts are already enabled for this Windows account.\r\n\
pause\r\n\
exit /b 0\r\n\
:changed\r\n\
echo Windows-key shortcuts are enabled for this Windows account.\r\n\
echo Sign out or reboot Windows for the change to take effect.\r\n\
pause\r\n\
exit /b 0\r\n\
:failed\r\n\
echo Could not restore the Windows hotkey policy.\r\n\
pause\r\n\
exit /b 1\r\n";
const WINDOWS_TOOLS_MENU_CMD: &str = "@echo off\r\n\
setlocal\r\n\
title QEMU TUI Tools\r\n\
:menu\r\n\
set \"HOTKEY_STATUS=ENABLED\"\r\n\
reg.exe query \"HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Policies\\Explorer\" /v NoWinKeys 2>nul | findstr /R /C:\"NoWinKeys.*0x1\" >nul\r\n\
if not errorlevel 1 set \"HOTKEY_STATUS=DISABLED\"\r\n\
set \"INTEGRATION_STATUS=NOT INSTALLED\"\r\n\
sc.exe query VirtioFsSvc >nul 2>&1\r\n\
if not errorlevel 1 set \"INTEGRATION_STATUS=INSTALLED\"\r\n\
cls\r\n\
echo ================================================================\r\n\
echo                         QEMU TUI TOOLS\r\n\
echo ================================================================\r\n\
echo.\r\n\
echo   Windows integration:  %INTEGRATION_STATUS%\r\n\
echo   Windows-key shortcuts: %HOTKEY_STATUS%\r\n\
echo.\r\n\
echo   [1] Install or update Windows integration\r\n\
echo   [2] Disable Windows-key shortcuts for this account\r\n\
echo   [3] Restore Windows-key shortcuts for this account\r\n\
echo   [4] Open README\r\n\
echo   [5] Open this CD in File Explorer\r\n\
echo   [Q] Exit\r\n\
echo.\r\n\
choice /C 12345Q /N /M \"Select an option: \"\r\n\
if errorlevel 6 goto quit\r\n\
if errorlevel 5 goto open_folder\r\n\
if errorlevel 4 goto open_readme\r\n\
if errorlevel 3 goto restore_hotkeys\r\n\
if errorlevel 2 goto disable_hotkeys\r\n\
if errorlevel 1 goto install_integration\r\n\
goto menu\r\n\
:open_folder\r\n\
start \"\" explorer.exe \"%~dp0\"\r\n\
goto menu\r\n\
:open_readme\r\n\
start \"\" notepad.exe \"%~dp0README.txt\"\r\n\
goto menu\r\n\
:restore_hotkeys\r\n\
call \"%~dp0RESTORE-WINDOWS-HOTKEYS.cmd\"\r\n\
goto menu\r\n\
:disable_hotkeys\r\n\
call \"%~dp0DISABLE-WINDOWS-HOTKEYS.cmd\"\r\n\
goto menu\r\n\
:install_integration\r\n\
call \"%~dp0INSTALL-QEMU-TUI.cmd\"\r\n\
goto menu\r\n\
:quit\r\n\
exit /b 0\r\n";
const WINDOWS_AUTORUN: &str = "[autorun]\r\n\
label=QEMU TUI Tools\r\n\
open=QEMU-TUI-TOOLS.cmd\r\n\
action=Open QEMU TUI Tools menu\r\n";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeVm {
    pub id: Uuid,
    pub name: String,
    pub package_root: PathBuf,
    pub filesystem_uuid: Option<String>,
    pub ram_mib: u32,
    pub cpus: u16,
    pub disk_gib: u32,
    pub network: NetworkProfile,
    pub display: DisplayProfile,
    pub shared_folder: Option<SharedFolder>,
    pub phase: VmPhase,
    pub install_iso: Option<PathBuf>,
    pub virtio_iso: Option<PathBuf>,
    pub created_at: DateTime<Utc>,
}

impl RuntimeVm {
    pub fn domain_name(&self) -> String {
        format!("{DOMAIN_PREFIX}{}", self.id.simple())
    }

    pub fn active_root(&self) -> PathBuf {
        self.package_root.join("active")
    }

    pub fn snapshots_root(&self) -> PathBuf {
        self.package_root.join("snapshots")
    }

    pub fn disk_path(&self) -> PathBuf {
        self.active_root().join("disk.raw")
    }

    pub fn nvram_path(&self) -> PathBuf {
        self.active_root().join("nvram.fd")
    }

    pub fn tpm_path(&self) -> PathBuf {
        self.active_root().join("tpm")
    }
}

impl From<&Vm> for RuntimeVm {
    fn from(vm: &Vm) -> Self {
        Self {
            id: vm.id,
            name: vm.name.clone(),
            package_root: vm.package_root.clone(),
            filesystem_uuid: vm.filesystem_uuid.clone(),
            ram_mib: vm.ram_mib,
            cpus: vm.cpus,
            disk_gib: vm.disk_gib,
            network: vm.network,
            display: vm.display,
            shared_folder: vm.shared_folder.clone(),
            phase: vm.phase,
            install_iso: vm.install_iso.clone(),
            virtio_iso: vm.virtio_iso.clone(),
            created_at: vm.created_at,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeStatus {
    Running,
    Paused,
    Sleeping,
    Stopped,
    Missing,
    #[default]
    Unknown,
}

impl RuntimeStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Running => "RUNNING",
            Self::Paused => "PAUSED",
            Self::Sleeping => "SLEEPING",
            Self::Stopped | Self::Missing => "STOPPED",
            Self::Unknown => "UNKNOWN",
        }
    }

    pub fn is_active(self) -> bool {
        matches!(self, Self::Running | Self::Paused | Self::Sleeping)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RuntimeMetrics {
    pub cpu_percent: f64,
    pub memory_used_bytes: u64,
    pub block_read_bytes: u64,
    pub block_write_bytes: u64,
    pub sampled_at_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProbeResult {
    pub missing_commands: Vec<String>,
    pub libvirt_ready: bool,
    pub storage_is_btrfs: bool,
    pub kvm_available: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MoveResult {
    pub package_root: PathBuf,
    pub filesystem_uuid: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct Envelope<T> {
    version: u32,
    body: T,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    Probe,
    Status {
        vm: RuntimeVm,
    },
    Metrics {
        vm: RuntimeVm,
    },
    ConsoleUri {
        vm: RuntimeVm,
    },
    Create {
        vm: RuntimeVm,
        windows_iso: PathBuf,
        virtio_iso: Option<PathBuf>,
    },
    Define {
        vm: RuntimeVm,
    },
    Start {
        vm: RuntimeVm,
    },
    Wake {
        vm: RuntimeVm,
    },
    Shutdown {
        vm: RuntimeVm,
    },
    ForceOff {
        vm: RuntimeVm,
    },
    FinalizeInstall {
        vm: RuntimeVm,
        #[serde(default)]
        detached_media: Vec<PathBuf>,
    },
    SetNetwork {
        vm: RuntimeVm,
    },
    SetDisplay {
        vm: RuntimeVm,
    },
    SetSharedFolder {
        vm: RuntimeVm,
    },
    AttachGuestSupport {
        vm: RuntimeVm,
        winfsp_msi: PathBuf,
        virtio_iso: PathBuf,
    },
    CreateSnapshot {
        vm: RuntimeVm,
        snapshot: Snapshot,
    },
    DeleteSnapshot {
        vm: RuntimeVm,
        snapshot: Snapshot,
    },
    RestoreSnapshot {
        vm: RuntimeVm,
        snapshot: Snapshot,
        safety: Snapshot,
    },
    Clone {
        source: RuntimeVm,
        destination: RuntimeVm,
    },
    Remove {
        vm: RuntimeVm,
    },
    Export {
        vm: RuntimeVm,
        destination: PathBuf,
        include_snapshots: bool,
        snapshots: Vec<Snapshot>,
    },
    MoveToBtrfs {
        vm: RuntimeVm,
        destination_directory: PathBuf,
    },
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Response {
    pub ok: bool,
    pub message: String,
    pub status: Option<RuntimeStatus>,
    pub metrics: Option<RuntimeMetrics>,
    pub probe: Option<ProbeResult>,
    pub moved: Option<MoveResult>,
    pub console_uri: Option<String>,
}

impl Response {
    fn ok(message: impl Into<String>) -> Self {
        Self {
            ok: true,
            message: message.into(),
            status: None,
            metrics: None,
            probe: None,
            moved: None,
            console_uri: None,
        }
    }

    fn status(status: RuntimeStatus) -> Self {
        Self {
            status: Some(status),
            ..Self::ok(status.label())
        }
    }

    fn metrics(metrics: RuntimeMetrics) -> Self {
        Self {
            metrics: Some(metrics),
            status: Some(RuntimeStatus::Running),
            ..Self::ok("metrics sampled")
        }
    }

    fn probe(probe: ProbeResult) -> Self {
        Self {
            probe: Some(probe),
            ..Self::ok("host probed")
        }
    }

    fn moved(result: MoveResult) -> Self {
        Self {
            moved: Some(result),
            ..Self::ok("VM moved")
        }
    }

    fn console_uri(uri: String) -> Self {
        Self {
            console_uri: Some(uri),
            ..Self::ok("console ready")
        }
    }

    fn error(error: impl std::fmt::Display) -> Self {
        Self {
            ok: false,
            message: error.to_string(),
            status: None,
            metrics: None,
            probe: None,
            moved: None,
            console_uri: None,
        }
    }
}

pub struct HelperClient {
    child: Child,
    input: Option<BufWriter<ChildStdin>>,
    output: BufReader<ChildStdout>,
}

impl HelperClient {
    pub fn connect() -> Result<Self> {
        if !Path::new(INSTALLED_HELPER).is_file() {
            bail!("trusted helper is not installed; run `qemu-tui install`");
        }
        let _auth_agent = AuthAgent::start()?;
        let mut child = Command::new(PKEXEC)
            .arg(INSTALLED_HELPER)
            .arg("__helper-session")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("starting the privileged helper")?;
        let mut client = Self {
            input: Some(BufWriter::new(
                child.stdin.take().context("opening helper stdin")?,
            )),
            output: BufReader::new(child.stdout.take().context("opening helper stdout")?),
            child,
        };
        if let Err(error) = client.request(Request::Probe) {
            if error.to_string().contains("privileged helper disconnected") {
                bail!("privileged helper authorization was cancelled or failed");
            }
            return Err(error).context("authorizing the privileged helper");
        }
        Ok(client)
    }

    pub fn request(&mut self, body: Request) -> Result<Response> {
        let input = self
            .input
            .as_mut()
            .context("privileged helper input is closed")?;
        let send = (|| -> Result<()> {
            serde_json::to_writer(
                &mut *input,
                &Envelope {
                    version: PROTOCOL_VERSION,
                    body,
                },
            )?;
            input.write_all(b"\n")?;
            input.flush()?;
            Ok(())
        })();
        if send.is_err() {
            bail!("privileged helper disconnected; restart qemu-tui");
        }
        let mut line = String::new();
        let read = self
            .output
            .read_line(&mut line)
            .map_err(|_| anyhow!("privileged helper disconnected; restart qemu-tui"))?;
        if read == 0 {
            bail!("privileged helper disconnected; restart qemu-tui");
        }
        let envelope: Envelope<Response> = serde_json::from_str(&line)?;
        if envelope.version != PROTOCOL_VERSION {
            bail!("helper protocol version mismatch; run `qemu-tui install`");
        }
        if !envelope.body.ok {
            bail!(envelope.body.message.clone());
        }
        Ok(envelope.body)
    }
}

struct AuthAgent(Child);

impl AuthAgent {
    fn start() -> Result<Self> {
        let (read_fd, write_fd) = notify_pipe()?;
        let notify_fd = write_fd.as_raw_fd();
        let mut child = Command::new(PKTTYAGENT)
            .arg("--process")
            .arg(std::process::id().to_string())
            .arg(format!("--notify-fd={notify_fd}"))
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .spawn()
            .context("starting terminal authorization agent")?;
        drop(write_fd);

        let mut registered = std::fs::File::from(read_fd);
        registered
            .read_to_end(&mut Vec::new())
            .context("waiting for terminal authorization agent")?;
        if let Some(status) = child
            .try_wait()
            .context("checking terminal authorization agent")?
        {
            bail!("terminal authorization agent exited with {status}");
        }
        Ok(Self(child))
    }
}

impl Drop for AuthAgent {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn notify_pipe() -> Result<(OwnedFd, OwnedFd)> {
    let mut file_descriptors = [-1; 2];
    if unsafe { libc::pipe2(file_descriptors.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(std::io::Error::last_os_error()).context("creating authorization notify pipe");
    }
    let read_fd = unsafe { OwnedFd::from_raw_fd(file_descriptors[0]) };
    let write_fd = unsafe { OwnedFd::from_raw_fd(file_descriptors[1]) };
    if unsafe { libc::fcntl(write_fd.as_raw_fd(), libc::F_SETFD, 0) } != 0 {
        return Err(std::io::Error::last_os_error())
            .context("configuring authorization notify pipe");
    }
    Ok((read_fd, write_fd))
}

impl Drop for HelperClient {
    fn drop(&mut self) {
        if let Some(mut input) = self.input.take() {
            let _ = input.flush();
            drop(input);
        }
        let _ = self.child.wait();
    }
}

pub fn serve() -> Result<()> {
    if unsafe { libc::geteuid() } != 0 {
        bail!("helper session must run as root");
    }
    let uid: u32 = std::env::var("PKEXEC_UID")
        .context("PKEXEC_UID is missing")?
        .parse()
        .context("PKEXEC_UID is invalid")?;
    if uid == 0 {
        bail!("refusing a root desktop session");
    }
    let context = HelperContext {
        uid,
        home: home_for_uid(uid)?,
    };
    let mut samples = MetricSampler::default();
    let stdin = std::io::stdin();
    let mut stdout = BufWriter::new(std::io::stdout().lock());
    for line in stdin.lock().lines() {
        let response = match line {
            Ok(line) => handle_line(&context, &mut samples, &line),
            Err(error) => Response::error(error),
        };
        serde_json::to_writer(
            &mut stdout,
            &Envelope {
                version: PROTOCOL_VERSION,
                body: response,
            },
        )?;
        stdout.write_all(b"\n")?;
        stdout.flush()?;
    }
    Ok(())
}

#[derive(Debug)]
struct HelperContext {
    uid: u32,
    home: PathBuf,
}

#[derive(Debug, Default)]
struct MetricSampler {
    previous: HashMap<String, (u64, Instant)>,
}

fn handle_line(context: &HelperContext, samples: &mut MetricSampler, line: &str) -> Response {
    let result = (|| -> Result<Response> {
        let envelope: Envelope<Request> = serde_json::from_str(line)?;
        if envelope.version != PROTOCOL_VERSION {
            bail!("unsupported protocol version {}", envelope.version);
        }
        match envelope.body {
            Request::Probe => Ok(Response::probe(context.probe())),
            Request::Status { vm } => {
                context.validate_vm(&vm, false)?;
                Ok(Response::status(domain_status(&vm.domain_name())?))
            }
            Request::Metrics { vm } => {
                context.validate_vm(&vm, false)?;
                let status = domain_status(&vm.domain_name())?;
                if status != RuntimeStatus::Running {
                    samples.previous.remove(&vm.domain_name());
                    return Ok(Response::status(status));
                }
                Ok(Response::metrics(samples.sample(&vm)?))
            }
            Request::ConsoleUri { vm } => {
                context.validate_vm(&vm, true)?;
                if domain_status(&vm.domain_name())? != RuntimeStatus::Running {
                    bail!("{} is not running", vm.name);
                }
                let uri = virsh_output(&["domdisplay", &vm.domain_name(), "--type", "spice"])?
                    .trim()
                    .to_owned();
                if !uri.starts_with("spice://127.0.0.1:") {
                    bail!("libvirt returned an unsafe console address");
                }
                Ok(Response::console_uri(uri))
            }
            Request::Create {
                vm,
                windows_iso,
                virtio_iso,
            } => {
                context.create(&vm, &windows_iso, virtio_iso.as_deref())?;
                Ok(Response::ok("VM created; Windows setup is ready"))
            }
            Request::Define { vm } => {
                context.validate_vm(&vm, true)?;
                context.prepare_runtime(&vm)?;
                context.ensure_vm_network(&vm)?;
                context.write_manifest(&vm)?;
                define_domain(&vm)?;
                Ok(Response::ok("VM definition refreshed"))
            }
            Request::Start { vm } => {
                context.validate_vm(&vm, true)?;
                reject_other_running(&vm.domain_name())?;
                context.prepare_runtime(&vm)?;
                context.ensure_vm_network(&vm)?;
                define_domain(&vm)?;
                virsh_checked(&["start", &vm.domain_name()])?;
                Ok(Response::ok("VM started"))
            }
            Request::Wake { vm } => {
                context.validate_vm(&vm, true)?;
                wake_domain(&vm)?;
                Ok(Response::ok("VM wake requested"))
            }
            Request::Shutdown { vm } => {
                context.validate_vm(&vm, false)?;
                if domain_status(&vm.domain_name())? == RuntimeStatus::Running {
                    virsh_checked(&["shutdown", &vm.domain_name()])?;
                }
                Ok(Response::ok("shutdown requested"))
            }
            Request::ForceOff { vm } => {
                context.validate_vm(&vm, false)?;
                if matches!(
                    domain_status(&vm.domain_name())?,
                    RuntimeStatus::Running | RuntimeStatus::Paused | RuntimeStatus::Sleeping
                ) {
                    virsh_checked(&["destroy", &vm.domain_name()])?;
                }
                samples.previous.remove(&vm.domain_name());
                Ok(Response::ok("VM powered off"))
            }
            Request::FinalizeInstall { vm, detached_media } => {
                context.validate_vm(&vm, true)?;
                require_stopped(&vm)?;
                context.ensure_vm_network(&vm)?;
                context.write_manifest(&vm)?;
                define_domain(&vm)?;
                for media in detached_media {
                    context.reclaim_managed_media(&media)?;
                }
                Ok(Response::ok("VM configuration updated"))
            }
            Request::SetNetwork { vm } => {
                context.validate_vm(&vm, true)?;
                require_stopped(&vm)?;
                context.ensure_vm_network(&vm)?;
                context.write_manifest(&vm)?;
                define_domain(&vm)?;
                Ok(Response::ok("VM configuration updated"))
            }
            Request::SetDisplay { vm } => {
                context.validate_vm(&vm, true)?;
                require_stopped(&vm)?;
                context.prepare_runtime(&vm)?;
                context.ensure_vm_network(&vm)?;
                context.write_manifest(&vm)?;
                define_domain(&vm)?;
                Ok(Response::ok("VM display configuration updated"))
            }
            Request::SetSharedFolder { vm } => {
                context.validate_vm(&vm, true)?;
                require_stopped(&vm)?;
                context.prepare_shared_folder(&vm)?;
                context.write_manifest(&vm)?;
                define_domain(&vm)?;
                Ok(Response::ok("VM shared-folder configuration updated"))
            }
            Request::AttachGuestSupport {
                vm,
                winfsp_msi,
                virtio_iso,
            } => {
                context.attach_guest_support(&vm, &winfsp_msi, &virtio_iso)?;
                Ok(Response::ok("Windows integration CD attached"))
            }
            Request::CreateSnapshot { vm, snapshot } => {
                context.create_snapshot(&vm, &snapshot)?;
                Ok(Response::ok("snapshot created"))
            }
            Request::DeleteSnapshot { vm, snapshot } => {
                context.delete_snapshot(&vm, &snapshot)?;
                Ok(Response::ok("snapshot deleted"))
            }
            Request::RestoreSnapshot {
                vm,
                snapshot,
                safety,
            } => {
                context.restore_snapshot(&vm, &snapshot, &safety)?;
                Ok(Response::ok("snapshot restored; safety snapshot created"))
            }
            Request::Clone {
                source,
                destination,
            } => {
                context.clone_vm(&source, &destination)?;
                Ok(Response::ok("VM cloned"))
            }
            Request::Remove { vm } => {
                context.remove_vm(&vm)?;
                samples.previous.remove(&vm.domain_name());
                Ok(Response::ok("VM data removed"))
            }
            Request::Export {
                vm,
                destination,
                include_snapshots,
                snapshots,
            } => {
                context.export_vm(&vm, &destination, include_snapshots, &snapshots)?;
                Ok(Response::ok("portable VM bundle exported"))
            }
            Request::MoveToBtrfs {
                vm,
                destination_directory,
            } => Ok(Response::moved(
                context.move_to_btrfs(&vm, &destination_directory)?,
            )),
        }
    })();
    result.unwrap_or_else(Response::error)
}

impl HelperContext {
    fn data_root(&self) -> PathBuf {
        self.home.join(".local/share").join(APP_ID)
    }

    fn vms_root(&self) -> PathBuf {
        self.data_root().join("vms")
    }

    fn media_root(&self) -> PathBuf {
        self.data_root().join("media")
    }

    fn expected_virtio_iso(&self) -> PathBuf {
        self.media_root()
            .join(format!("virtio-win-{VIRTIO_VERSION}.iso"))
    }

    fn expected_winfsp_msi(&self) -> PathBuf {
        self.media_root()
            .join(format!("winfsp-{WINFSP_VERSION}.msi"))
    }

    fn expected_guest_support_iso(&self) -> PathBuf {
        self.media_root().join("qemu-tui-windows-tools.iso")
    }

    fn expected_package(&self, id: Uuid) -> PathBuf {
        self.vms_root().join(id.to_string())
    }

    fn validate_internal_layout(&self) -> Result<()> {
        for path in [
            self.home.clone(),
            self.home.join(".local"),
            self.home.join(".local/share"),
            self.data_root(),
            self.vms_root(),
        ] {
            validate_real_directory(&path, self.uid)?;
        }
        Ok(())
    }

    fn probe(&self) -> ProbeResult {
        let required = [
            VIRSH,
            BTRFS,
            QEMU_IMG,
            IPTABLES,
            "/usr/bin/virt-viewer",
            QXL_MODULE,
            VIRTIOFSD,
            XORRISO,
            BSDTAR,
        ];
        let missing_commands = required
            .iter()
            .filter(|path| !Path::new(path).is_file())
            .map(|path| (*path).to_owned())
            .collect();
        ProbeResult {
            missing_commands,
            libvirt_ready: virsh_output(&["list", "--all", "--name"]).is_ok(),
            storage_is_btrfs: filesystem_type(&self.vms_root()).is_ok_and(|kind| kind == "btrfs"),
            kvm_available: Path::new("/dev/kvm").exists(),
        }
    }

    fn validate_vm(&self, vm: &RuntimeVm, require_storage: bool) -> Result<()> {
        if !vm.domain_name().starts_with(DOMAIN_PREFIX)
            || !vm.name.chars().all(|character| !character.is_control())
            || vm.name.is_empty()
            || vm.name.chars().count() > 40
        {
            bail!("invalid VM identity");
        }
        if !(1..=128).contains(&vm.cpus)
            || !(1_024..=1_048_576).contains(&vm.ram_mib)
            || !(16..=16_384).contains(&vm.disk_gib)
        {
            bail!("invalid VM resource allocation");
        }
        if vm.display == DisplayProfile::SpiceAutoResize && !Path::new(QXL_MODULE).is_file() {
            bail!("QXL display support is missing; rerun `qemu-tui install`");
        }
        if !is_normal_absolute(&vm.package_root) {
            bail!("invalid VM storage path");
        }
        if vm.filesystem_uuid.is_none() {
            if vm.package_root != self.expected_package(vm.id) {
                bail!("internal VM path is outside managed storage");
            }
        } else {
            validate_filesystem_uuid(vm.filesystem_uuid.as_deref().unwrap_or_default())?;
        }
        if let Some(iso) = &vm.install_iso
            && !is_normal_absolute(iso)
        {
            bail!("invalid installation ISO path");
        }
        if let Some(iso) = &vm.virtio_iso
            && !is_normal_absolute(iso)
        {
            bail!("invalid VirtIO ISO path");
        }
        if let Some(folder) = &vm.shared_folder {
            if !is_normal_absolute(&folder.path)
                || folder.path == self.home
                || folder.path == Path::new("/")
                || folder.path.starts_with(self.data_root())
            {
                bail!("invalid shared-folder path");
            }
            if require_storage {
                validate_real_directory(&folder.path, self.uid)?;
            }
        }
        if require_storage {
            validate_real_directory(&vm.package_root, self.uid)?;
            validate_real_directory(&vm.active_root(), self.uid)?;
            if !vm.disk_path().is_file()
                || vm.disk_path().symlink_metadata()?.file_type().is_symlink()
            {
                bail!("VM disk is missing or unsafe");
            }
            if filesystem_type(&vm.package_root)? != "btrfs" {
                bail!("direct-run VM storage must be Btrfs");
            }
            if let Some(expected_uuid) = &vm.filesystem_uuid {
                let actual = filesystem_uuid_for(&vm.package_root)?;
                if &actual != expected_uuid {
                    bail!("external VM filesystem UUID does not match");
                }
            }
        }
        Ok(())
    }

    fn create(&self, vm: &RuntimeVm, windows_iso: &Path, virtio_iso: Option<&Path>) -> Result<()> {
        self.validate_vm(vm, false)?;
        if vm.filesystem_uuid.is_some() {
            bail!("new VMs must be created in internal storage before moving them");
        }
        self.validate_internal_layout()?;
        validate_iso(windows_iso, self.uid)?;
        if let Some(path) = virtio_iso {
            self.prepare_virtio_media(path)?;
        }
        if vm.package_root.exists() {
            bail!("VM storage already exists");
        }
        if filesystem_type(&self.vms_root())? != "btrfs" {
            bail!("qemu-tui storage must be on Btrfs");
        }

        fs::create_dir(&vm.package_root)?;
        fs::create_dir(vm.snapshots_root())?;
        let result = (|| -> Result<()> {
            run_checked(
                Command::new(BTRFS)
                    .args(["subvolume", "create"])
                    .arg(vm.active_root()),
                "creating VM subvolume",
            )?;
            self.ensure_tpm_storage(vm)?;
            let disk = OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o660)
                .open(vm.disk_path())?;
            run_checked(
                Command::new("/usr/bin/chattr")
                    .arg("+C")
                    .arg(vm.disk_path()),
                "setting NOCOW on the VM disk",
            )?;
            disk.set_len(u64::from(vm.disk_gib) * 1_073_741_824)?;
            fs::copy(ovmf_vars_template()?, vm.nvram_path())?;
            self.write_manifest(vm)?;
            self.grant_runtime_access(&vm.package_root)?;
            self.prepare_shared_folder(vm)?;
            self.grant_media_access(windows_iso)?;
            self.ensure_vm_network(vm)?;
            define_domain_with_media(vm, windows_iso, virtio_iso)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = remove_package(&vm.package_root);
        }
        result
    }

    fn write_manifest(&self, vm: &RuntimeVm) -> Result<()> {
        let manifest = PortableManifest {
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
        };
        let path = vm.active_root().join("vm.toml");
        let temporary = vm.active_root().join(".vm.toml.tmp");
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(&temporary)?;
        file.write_all(toml::to_string_pretty(&manifest)?.as_bytes())?;
        file.sync_all()?;
        fs::rename(temporary, path)?;
        set_owner(&vm.package_root, self.uid)?;
        set_owner(&vm.snapshots_root(), self.uid)?;
        set_owner_recursive(&vm.active_root(), self.uid)?;
        Ok(())
    }

    fn runtime_traversal(&self, package: &Path) -> Result<Vec<PathBuf>> {
        let mut traversal = vec![
            self.home.clone(),
            self.home.join(".local"),
            self.home.join(".local/share"),
            self.data_root(),
            self.vms_root(),
            package.to_path_buf(),
            package.join("active"),
        ];
        if !package.starts_with(self.vms_root()) {
            let mount = mount_target_for(package)?;
            let mut current = package.parent();
            while let Some(path) = current {
                traversal.push(path.to_path_buf());
                if path == mount {
                    break;
                }
                current = path.parent();
            }
        }
        traversal.sort();
        traversal.dedup();
        Ok(traversal)
    }

    fn grant_traversal(&self, package: &Path, user: &str) -> Result<()> {
        for path in self.runtime_traversal(package)? {
            if path.exists() {
                run_checked(
                    Command::new("/usr/bin/setfacl")
                        .args(["-m", &format!("u:{user}:--x")])
                        .arg(&path),
                    "granting virtual-machine path traversal",
                )?;
            }
        }
        Ok(())
    }

    fn grant_runtime_access(&self, package: &Path) -> Result<()> {
        if user_exists("libvirt-qemu") {
            self.grant_traversal(package, "libvirt-qemu")?;
            run_checked(
                Command::new("/usr/bin/setfacl")
                    .args(["-R", "-m", "u:libvirt-qemu:rwX"])
                    .arg(package.join("active")),
                "granting libvirt VM access",
            )?;
            run_checked(
                Command::new("/usr/bin/setfacl")
                    .args(["-R", "-m", "d:u:libvirt-qemu:rwX"])
                    .arg(package.join("active")),
                "granting inherited libvirt VM access",
            )?;
        }
        if user_exists("tss") {
            self.grant_traversal(package, "tss")?;
            let tpm = package.join("active/tpm");
            run_checked(
                Command::new("/usr/bin/setfacl")
                    .args(["-R", "-m", "u:tss:rwX"])
                    .arg(&tpm),
                "granting software TPM state access",
            )?;
            run_checked(
                Command::new("/usr/bin/setfacl")
                    .args(["-R", "-m", "d:u:tss:rwX"])
                    .arg(&tpm),
                "granting inherited software TPM state access",
            )?;
        }
        Ok(())
    }

    fn ensure_tpm_storage(&self, vm: &RuntimeVm) -> Result<()> {
        let path = vm.tpm_path();
        match path.symlink_metadata() {
            Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
                if path.canonicalize()? != path {
                    bail!("software TPM state path contains a symbolic link");
                }
            }
            Ok(_) => bail!("software TPM state path is unsafe"),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir(&path)?;
                set_owner(&path, self.uid)?;
            }
            Err(error) => return Err(error.into()),
        }
        Ok(())
    }

    fn prepare_runtime(&self, vm: &RuntimeVm) -> Result<()> {
        self.ensure_tpm_storage(vm)?;
        self.grant_runtime_access(&vm.package_root)?;
        if let Some(media) = &vm.install_iso {
            validate_runtime_iso(media, self.uid)?;
            if media.symlink_metadata()?.uid() != self.uid {
                set_owner(media, self.uid)?;
            }
            self.grant_media_access(media)?;
        }
        if let Some(media) = &vm.virtio_iso {
            self.prepare_virtio_media(media)?;
        }
        self.prepare_shared_folder(vm)?;
        Ok(())
    }

    fn prepare_shared_folder(&self, vm: &RuntimeVm) -> Result<()> {
        let Some(folder) = &vm.shared_folder else {
            return Ok(());
        };
        if !Path::new(VIRTIOFSD).is_file() {
            bail!("VirtioFS host support is missing; rerun `qemu-tui install`");
        }
        validate_real_directory(&folder.path, self.uid)?;
        if !user_exists("libvirt-qemu") {
            return Ok(());
        }

        let stop = if folder.path.starts_with(&self.home) {
            self.home.clone()
        } else {
            external_media_acl_stop(&mount_target_for(&folder.path)?)
        };
        let mut current = folder.path.parent();
        while let Some(path) = current {
            run_checked(
                Command::new("/usr/bin/setfacl")
                    .args(["-m", "u:libvirt-qemu:--x"])
                    .arg(path),
                "granting VirtioFS path traversal",
            )?;
            if path == stop {
                break;
            }
            current = path.parent();
        }

        let guest_permissions = if folder.read_only { "r-X" } else { "rwX" };
        run_checked(
            Command::new("/usr/bin/setfacl")
                .args([
                    "-R",
                    "-m",
                    &format!("u:libvirt-qemu:{guest_permissions},u:{}:rwX", self.uid),
                ])
                .arg(&folder.path),
            "granting VirtioFS directory access",
        )?;
        run_checked(
            Command::new("/usr/bin/setfacl")
                .args([
                    "-R",
                    "-m",
                    &format!("d:u:libvirt-qemu:{guest_permissions},d:u:{}:rwX", self.uid),
                ])
                .arg(&folder.path),
            "granting inherited VirtioFS directory access",
        )
    }

    fn prepare_virtio_media(&self, media: &Path) -> Result<()> {
        if media == self.expected_guest_support_iso() {
            self.build_guest_support_iso()?;
        } else if media != self.expected_virtio_iso() {
            bail!("VirtIO media path is outside the managed media directory");
        }
        validate_runtime_iso(media, self.uid)?;
        if media == self.expected_virtio_iso() {
            let actual = sha256(media)?;
            if actual != VIRTIO_SHA256 {
                bail!("VirtIO ISO checksum mismatch: expected {VIRTIO_SHA256}, got {actual}");
            }
        }
        if media.symlink_metadata()?.uid() != self.uid {
            set_owner(media, self.uid)?;
        }
        self.grant_media_access(media)
    }

    fn build_guest_support_iso(&self) -> Result<PathBuf> {
        if !Path::new(XORRISO).is_file() || !Path::new(BSDTAR).is_file() {
            bail!("Windows integration media tools are missing; rerun `qemu-tui install`");
        }
        validate_real_directory(&self.media_root(), self.uid)?;
        let virtio = self.expected_virtio_iso();
        let winfsp = self.expected_winfsp_msi();
        validate_runtime_iso(&virtio, self.uid)?;
        validate_runtime_iso(&winfsp, self.uid)?;
        let virtio_hash = sha256(&virtio)?;
        if virtio_hash != VIRTIO_SHA256 {
            bail!("VirtIO ISO checksum mismatch: expected {VIRTIO_SHA256}, got {virtio_hash}");
        }
        let winfsp_hash = sha256(&winfsp)?;
        if winfsp_hash != WINFSP_SHA256 {
            bail!(
                "WinFsp installer checksum mismatch: expected {WINFSP_SHA256}, got {winfsp_hash}"
            );
        }

        let token = Uuid::new_v4();
        let staging = self.media_root().join(format!(".windows-tools-{token}"));
        let temporary = self
            .media_root()
            .join(format!(".qemu-tui-windows-tools-{token}.iso"));
        fs::create_dir(&staging)?;
        let result = (|| -> Result<PathBuf> {
            run_checked(
                Command::new(BSDTAR)
                    .arg("-xf")
                    .arg(&virtio)
                    .arg("-C")
                    .arg(&staging)
                    .arg("virtio-win-gt-x64.msi"),
                "extracting the VirtIO Windows installer",
            )?;
            let extracted = staging.join("virtio-win-gt-x64.msi");
            if !extracted.is_file() || extracted.symlink_metadata()?.file_type().is_symlink() {
                bail!("the pinned VirtIO ISO has no safe x64 guest-tools installer");
            }
            fs::copy(&winfsp, staging.join("winfsp.msi"))?;
            fs::write(staging.join("INSTALL-QEMU-TUI.cmd"), WINDOWS_SETUP_CMD)?;
            fs::write(
                staging.join(WINDOWS_TOOLS_MENU_FILE),
                WINDOWS_TOOLS_MENU_CMD,
            )?;
            fs::write(
                staging.join(WINDOWS_DISABLE_HOTKEYS_FILE),
                WINDOWS_DISABLE_HOTKEYS_CMD,
            )?;
            fs::write(
                staging.join(WINDOWS_RESTORE_HOTKEYS_FILE),
                WINDOWS_RESTORE_HOTKEYS_CMD,
            )?;
            fs::write(staging.join("README.txt"), WINDOWS_SETUP_README)?;
            fs::write(staging.join("autorun.inf"), WINDOWS_AUTORUN)?;
            run_checked(
                Command::new(XORRISO)
                    .args([
                        "-as",
                        "mkisofs",
                        "-quiet",
                        "-V",
                        "QEMU_TUI_TOOLS",
                        "-J",
                        "-joliet-long",
                        "-R",
                        "-o",
                    ])
                    .arg(&temporary)
                    .arg(&staging),
                "building the Windows integration CD",
            )?;
            let metadata = temporary.symlink_metadata()?;
            if !metadata.is_file() || metadata.file_type().is_symlink() {
                bail!("the Windows integration CD builder returned an unsafe file");
            }
            fs::set_permissions(&temporary, fs::Permissions::from_mode(0o640))?;
            set_owner(&temporary, self.uid)?;
            let destination = self.expected_guest_support_iso();
            validate_real_directory(&self.media_root(), self.uid)?;
            if let Ok(metadata) = destination.symlink_metadata()
                && (!metadata.is_file() || metadata.file_type().is_symlink())
            {
                bail!("the managed Windows integration CD path is unsafe");
            }
            fs::rename(&temporary, &destination)?;
            self.grant_media_access(&destination)?;
            Ok(destination)
        })();
        let _ = fs::remove_dir_all(&staging);
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        result
    }

    fn attach_guest_support(
        &self,
        vm: &RuntimeVm,
        winfsp_msi: &Path,
        virtio_iso: &Path,
    ) -> Result<()> {
        self.validate_vm(vm, true)?;
        if vm.phase != VmPhase::Ready {
            bail!("finish Windows installation before attaching the integration CD");
        }
        if winfsp_msi != self.expected_winfsp_msi()
            || virtio_iso != self.expected_virtio_iso()
            || vm.virtio_iso.as_deref() != Some(self.expected_guest_support_iso().as_path())
        {
            bail!("Windows integration media paths are outside managed storage");
        }
        let media = self.build_guest_support_iso()?;
        self.write_manifest(vm)?;
        match domain_status(&vm.domain_name())? {
            RuntimeStatus::Running | RuntimeStatus::Paused | RuntimeStatus::Sleeping => {
                let live_xml = virsh_output(&["dumpxml", &vm.domain_name()])?;
                let domain = vm.domain_name();
                if live_xml.contains("<target dev='sdb' bus='sata'/>") {
                    let media_path = media
                        .to_str()
                        .context("Windows integration media path is not UTF-8")?;
                    define_domain(vm)?;
                    virsh_checked(&[
                        "change-media",
                        &domain,
                        "sdb",
                        "--eject",
                        "--live",
                        "--force",
                    ])?;
                    virsh_checked(&[
                        "change-media",
                        &domain,
                        "sdb",
                        media_path,
                        "--insert",
                        "--live",
                        "--force",
                    ])?;
                } else {
                    let media_xml = optical_disk_xml(&media, "sdb");
                    virsh_with_input(
                        &[
                            "attach-device",
                            domain.as_str(),
                            "/dev/stdin",
                            "--persistent",
                        ],
                        &media_xml,
                    )?;
                }
            }
            RuntimeStatus::Stopped | RuntimeStatus::Missing | RuntimeStatus::Unknown => {
                define_domain(vm)?;
            }
        }
        Ok(())
    }

    fn reclaim_managed_media(&self, media: &Path) -> Result<()> {
        if media.starts_with(self.media_root()) {
            validate_runtime_iso(media, self.uid)?;
            if media.symlink_metadata()?.uid() != self.uid {
                set_owner(media, self.uid)?;
            }
        }
        Ok(())
    }

    fn grant_media_access(&self, media: &Path) -> Result<()> {
        if !user_exists("libvirt-qemu") {
            return Ok(());
        }
        let stop = if media.starts_with(&self.home) {
            self.home.clone()
        } else {
            let mount = mount_target_for(media)?;
            external_media_acl_stop(&mount)
        };
        let mut current = media.parent();
        while let Some(path) = current {
            run_checked(
                Command::new("/usr/bin/setfacl")
                    .args(["-m", "u:libvirt-qemu:--x"])
                    .arg(path),
                "granting libvirt media traversal",
            )?;
            if path == stop {
                break;
            }
            current = path.parent();
        }
        run_checked(
            Command::new("/usr/bin/setfacl")
                .args(["-m", &format!("u:libvirt-qemu:r--,u:{}:rw-", self.uid)])
                .arg(media),
            "granting libvirt media access",
        )
    }

    fn create_snapshot(&self, vm: &RuntimeVm, snapshot: &Snapshot) -> Result<()> {
        self.validate_vm(vm, true)?;
        validate_snapshot(snapshot)?;
        require_stopped(vm)?;
        let destination = vm.snapshots_root().join(snapshot.id.to_string());
        if destination.exists() {
            bail!("snapshot storage already exists");
        }
        run_checked(
            Command::new(BTRFS)
                .args(["subvolume", "snapshot", "-r"])
                .arg(vm.active_root())
                .arg(&destination),
            "creating Btrfs snapshot",
        )?;
        Ok(())
    }

    fn delete_snapshot(&self, vm: &RuntimeVm, snapshot: &Snapshot) -> Result<()> {
        self.validate_vm(vm, true)?;
        validate_snapshot(snapshot)?;
        require_stopped(vm)?;
        let path = vm.snapshots_root().join(snapshot.id.to_string());
        validate_real_directory(&path, self.uid)?;
        delete_subvolume(&path)
    }

    fn restore_snapshot(
        &self,
        vm: &RuntimeVm,
        snapshot: &Snapshot,
        safety: &Snapshot,
    ) -> Result<()> {
        self.validate_vm(vm, true)?;
        validate_snapshot(snapshot)?;
        validate_snapshot(safety)?;
        require_stopped(vm)?;
        let source = vm.snapshots_root().join(snapshot.id.to_string());
        validate_real_directory(&source, self.uid)?;
        let safety_path = vm.snapshots_root().join(safety.id.to_string());
        let staging = vm.package_root.join(format!(".restore-{}", Uuid::new_v4()));
        let old = vm.package_root.join(format!(".old-{}", Uuid::new_v4()));

        run_checked(
            Command::new(BTRFS)
                .args(["subvolume", "snapshot", "-r"])
                .arg(vm.active_root())
                .arg(&safety_path),
            "creating restore safety snapshot",
        )?;
        if let Err(error) = run_checked(
            Command::new(BTRFS)
                .args(["subvolume", "snapshot"])
                .arg(&source)
                .arg(&staging),
            "staging snapshot restore",
        ) {
            let _ = delete_subvolume(&safety_path);
            return Err(error);
        }
        fs::rename(vm.active_root(), &old)?;
        if let Err(error) = fs::rename(&staging, vm.active_root()) {
            let _ = fs::rename(&old, vm.active_root());
            let _ = delete_subvolume(&staging);
            let _ = delete_subvolume(&safety_path);
            return Err(error.into());
        }
        if let Err(error) = delete_subvolume(&old) {
            return Err(error).context("restored VM but could not remove displaced subvolume");
        }
        self.write_manifest(vm)?;
        self.grant_runtime_access(&vm.package_root)?;
        define_domain(vm)?;
        Ok(())
    }

    fn clone_vm(&self, source: &RuntimeVm, destination: &RuntimeVm) -> Result<()> {
        self.validate_vm(source, true)?;
        self.validate_vm(destination, false)?;
        require_stopped(source)?;
        if destination.filesystem_uuid.is_some()
            || destination.package_root != self.expected_package(destination.id)
        {
            bail!("clones must initially use internal storage");
        }
        self.validate_internal_layout()?;
        if destination.package_root.exists() {
            bail!("clone destination already exists");
        }
        fs::create_dir(&destination.package_root)?;
        fs::create_dir(destination.snapshots_root())?;
        let result = (|| -> Result<()> {
            if filesystem_uuid_for(&source.active_root())?
                == filesystem_uuid_for(&destination.package_root)?
            {
                run_checked(
                    Command::new(BTRFS)
                        .args(["subvolume", "snapshot"])
                        .arg(source.active_root())
                        .arg(destination.active_root()),
                    "cloning VM subvolume",
                )?;
            } else {
                let transfer = source
                    .package_root
                    .join(format!(".clone-{}", Uuid::new_v4()));
                run_checked(
                    Command::new(BTRFS)
                        .args(["subvolume", "snapshot", "-r"])
                        .arg(source.active_root())
                        .arg(&transfer),
                    "freezing VM clone",
                )?;
                let sent = send_receive_subvolume(&transfer, &destination.package_root, "active");
                let _ = delete_subvolume(&transfer);
                sent?;
            }
            self.write_manifest(destination)?;
            self.grant_runtime_access(&destination.package_root)?;
            self.prepare_shared_folder(destination)?;
            define_domain(destination)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = remove_package(&destination.package_root);
        }
        result
    }

    fn remove_vm(&self, vm: &RuntimeVm) -> Result<()> {
        self.validate_vm(vm, true)?;
        require_stopped(vm)?;
        undefine_if_present(&vm.domain_name())?;
        remove_package(&vm.package_root)
    }

    fn export_vm(
        &self,
        vm: &RuntimeVm,
        destination: &Path,
        include_snapshots: bool,
        snapshot_metadata: &[Snapshot],
    ) -> Result<()> {
        self.validate_vm(vm, true)?;
        require_stopped(vm)?;
        validate_real_directory(destination, self.uid)?;
        if destination == self.home || destination == Path::new("/") {
            bail!("choose a dedicated export directory");
        }
        let bundle = destination.join(format!("qemu-tui-{}", vm.id));
        if bundle.exists() {
            bail!("export destination already exists: {}", bundle.display());
        }
        fs::create_dir(&bundle)?;
        let result = (|| -> Result<()> {
            qemu_img_convert(&vm.disk_path(), &bundle.join("disk.qcow2"))?;
            fs::copy(vm.nvram_path(), bundle.join("nvram.fd"))?;
            copy_directory_if_present(&vm.tpm_path(), &bundle.join("tpm"))?;
            fs::copy(vm.active_root().join("vm.toml"), bundle.join("vm.toml"))?;

            if include_snapshots {
                for snapshot in snapshot_metadata {
                    validate_snapshot(snapshot)?;
                }
                let snapshot_directories = read_snapshot_directories(&vm.snapshots_root())?;
                let expected: HashSet<_> = snapshot_metadata.iter().map(|item| item.id).collect();
                let actual: Result<HashSet<_>> = snapshot_directories
                    .iter()
                    .map(|path| {
                        Uuid::parse_str(
                            path.file_name()
                                .and_then(|name| name.to_str())
                                .context("invalid snapshot directory name")?,
                        )
                        .context("invalid snapshot directory identifier")
                    })
                    .collect();
                if expected != actual? {
                    bail!("snapshot registry does not match snapshot storage");
                }
                let exported_snapshots = bundle.join("snapshots");
                fs::create_dir(&exported_snapshots)?;
                for snapshot in snapshot_directories {
                    let target = exported_snapshots
                        .join(snapshot.file_name().context("snapshot path has no name")?);
                    fs::create_dir(&target)?;
                    qemu_img_convert(&snapshot.join("disk.raw"), &target.join("disk.qcow2"))?;
                    fs::copy(snapshot.join("nvram.fd"), target.join("nvram.fd"))?;
                    copy_directory_if_present(&snapshot.join("tpm"), &target.join("tpm"))?;
                }
                let metadata = serde_json::to_vec_pretty(snapshot_metadata)?;
                let mut file = OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .mode(0o600)
                    .open(bundle.join("snapshots.json"))?;
                file.write_all(&metadata)?;
                file.write_all(b"\n")?;
            }
            let checksums = checksums_for_tree(&bundle)?;
            let mut checksum_file = OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(bundle.join("SHA256SUMS"))?;
            for (path, sum) in checksums {
                writeln!(checksum_file, "{sum}  {path}")?;
            }
            set_owner_recursive(&bundle, self.uid)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_dir_all(&bundle);
        }
        result
    }

    fn move_to_btrfs(&self, vm: &RuntimeVm, destination_directory: &Path) -> Result<MoveResult> {
        self.validate_vm(vm, true)?;
        require_stopped(vm)?;
        validate_real_directory(destination_directory, self.uid)?;
        if filesystem_type(destination_directory)? != "btrfs" {
            bail!("direct-run external storage must be Btrfs");
        }
        let filesystem_uuid = filesystem_uuid_for(destination_directory)?;
        let destination = destination_directory
            .join("qemu-tui-vms")
            .join(vm.id.to_string());
        if destination.exists() {
            bail!("destination VM directory already exists");
        }
        let external_root = destination.parent().context("invalid move destination")?;
        fs::create_dir_all(external_root)?;
        set_owner(external_root, self.uid)?;
        fs::create_dir(&destination)?;
        fs::create_dir(destination.join("snapshots"))?;

        let temporary_snapshot = vm.package_root.join(format!(".move-{}", Uuid::new_v4()));
        let result = (|| -> Result<()> {
            run_checked(
                Command::new(BTRFS)
                    .args(["subvolume", "snapshot", "-r"])
                    .arg(vm.active_root())
                    .arg(&temporary_snapshot),
                "freezing VM for transfer",
            )?;
            send_receive_subvolume(&temporary_snapshot, &destination, "active")?;
            for snapshot in read_snapshot_directories(&vm.snapshots_root())? {
                let name = snapshot
                    .file_name()
                    .context("snapshot path has no name")?
                    .to_string_lossy()
                    .into_owned();
                send_receive_subvolume(&snapshot, &destination.join("snapshots"), &name)?;
            }
            let mut moved_vm = vm.clone();
            moved_vm.package_root = destination.clone();
            moved_vm.filesystem_uuid = Some(filesystem_uuid.clone());
            self.write_manifest(&moved_vm)?;
            self.grant_runtime_access(&destination)?;
            undefine_if_present(&vm.domain_name())?;
            define_domain(&moved_vm)?;
            remove_package(&vm.package_root)?;
            Ok(())
        })();
        let _ = delete_subvolume(&temporary_snapshot);
        if let Err(error) = result {
            let _ = remove_package(&destination);
            let _ = define_domain(vm);
            return Err(error);
        }
        Ok(MoveResult {
            package_root: destination,
            filesystem_uuid,
        })
    }

    fn ensure_networks(&self) -> Result<()> {
        ensure_network(
            NetworkProfile::HostRoute.network_name(),
            &network_xml(NetworkProfile::HostRoute, None),
        )?;
        ensure_network(
            NetworkProfile::Isolated.network_name(),
            &network_xml(NetworkProfile::Isolated, None),
        )?;
        if let Some(physical) = connected_physical_interface() {
            ensure_physical_network(&physical)?;
        }
        Ok(())
    }

    fn ensure_vm_network(&self, vm: &RuntimeVm) -> Result<()> {
        if vm.network == NetworkProfile::PhysicalEgress && connected_physical_interface().is_none()
        {
            bail!("physical-egress networking needs a connected Wi-Fi or Ethernet interface");
        }
        self.ensure_networks()?;
        ensure_network_host_services(vm.network)?;
        ensure_network_filter(vm.network)
    }
}

impl MetricSampler {
    fn sample(&mut self, vm: &RuntimeVm) -> Result<RuntimeMetrics> {
        let output = virsh_output(&[
            "domstats",
            &vm.domain_name(),
            "--raw",
            "--cpu-total",
            "--balloon",
            "--block",
        ])?;
        let values = parse_domstats(&output);
        let cpu_time = parse_stat(&values, "cpu.time").unwrap_or(0);
        let now = Instant::now();
        let cpu_percent = self
            .previous
            .insert(vm.domain_name(), (cpu_time, now))
            .and_then(|(previous, sampled)| {
                let elapsed = now.duration_since(sampled).as_nanos();
                (elapsed > 0)
                    .then(|| (cpu_time.saturating_sub(previous) as f64 / elapsed as f64) * 100.0)
            })
            .unwrap_or(0.0);
        let memory_kib = parse_stat(&values, "balloon.rss")
            .or_else(|| parse_stat(&values, "balloon.current"))
            .unwrap_or(0);
        let (read, write) = values
            .iter()
            .fold((0_u64, 0_u64), |mut totals, (key, value)| {
                if key.starts_with("block.") && key.ends_with(".rd.bytes") {
                    totals.0 = totals.0.saturating_add(value.parse::<u64>().unwrap_or(0));
                } else if key.starts_with("block.") && key.ends_with(".wr.bytes") {
                    totals.1 = totals.1.saturating_add(value.parse::<u64>().unwrap_or(0));
                }
                totals
            });
        Ok(RuntimeMetrics {
            cpu_percent: cpu_percent.clamp(0.0, f64::from(vm.cpus) * 100.0),
            memory_used_bytes: memory_kib.saturating_mul(1024),
            block_read_bytes: read,
            block_write_bytes: write,
            sampled_at_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis()
                .min(u128::from(u64::MAX)) as u64,
        })
    }
}

fn parse_domstats(output: &str) -> HashMap<String, String> {
    output
        .lines()
        .filter_map(|line| line.split_once('='))
        .map(|(key, value)| (key.trim().to_owned(), value.trim().to_owned()))
        .collect()
}

fn parse_stat(values: &HashMap<String, String>, key: &str) -> Option<u64> {
    values.get(key)?.parse().ok()
}

fn domain_xml(
    vm: &RuntimeVm,
    windows_iso: Option<&Path>,
    virtio_iso: Option<&Path>,
) -> Result<String> {
    let code = ovmf_code()?;
    domain_xml_with_code(vm, windows_iso, virtio_iso, &code)
}

fn domain_xml_with_code(
    vm: &RuntimeVm,
    windows_iso: Option<&Path>,
    virtio_iso: Option<&Path>,
    code: &Path,
) -> Result<String> {
    let mac = mac_address(vm.id);
    let network_filter = network_filter_name(vm.network)
        .map_or_else(String::new, |name| format!("<filterref filter='{name}'/>"));
    let windows_media = if vm.phase == VmPhase::Installing {
        let windows = windows_iso
            .or(vm.install_iso.as_deref())
            .context("installing VM has no Windows ISO")?;
        format!(
            "<disk type='file' device='cdrom'><driver name='qemu' type='raw'/><source file='{}'><seclabel relabel='no'/></source><target dev='sda' bus='sata'/><readonly/></disk>",
            xml_escape(&windows.display().to_string())
        )
    } else {
        String::new()
    };
    let virtio_media = virtio_iso.map_or_else(
        || empty_optical_disk_xml("sdb"),
        |virtio| optical_disk_xml(virtio, "sdb"),
    );
    let (video, spice_agent) = match vm.display {
        DisplayProfile::CompatibleVga => (
            "<video><model type='vga' vram='16384' heads='1' primary='yes'/></video>",
            "",
        ),
        DisplayProfile::SpiceAutoResize => (
            "<video><model type='qxl' ram='65536' vram='65536' vgamem='16384' heads='1' primary='yes'/></video>",
            "<channel type='spicevmc'><target type='virtio' name='com.redhat.spice.0'/></channel>",
        ),
    };
    let (memory_backing, shared_filesystem) = vm.shared_folder.as_ref().map_or_else(
        || (String::new(), String::new()),
        |folder| {
            let readonly = if folder.read_only { "<readonly/>" } else { "" };
            (
                "<memoryBacking><source type='memfd'/><access mode='shared'/></memoryBacking>"
                    .to_owned(),
                format!(
                    "<filesystem type='mount' accessmode='passthrough'><driver type='virtiofs' queue='1024'/><source dir='{}'/><target dir='qemu-tui'/>{readonly}</filesystem>",
                    xml_escape(&folder.path.display().to_string())
                ),
            )
        },
    );
    let boot_order = if vm.phase == VmPhase::Installing {
        "<boot dev='cdrom'/><boot dev='hd'/>"
    } else {
        "<boot dev='hd'/>"
    };
    Ok(format!(
        "<domain type='kvm'>
  <name>{name}</name>
  <uuid>{uuid}</uuid>
  <metadata><qemu-tui xmlns='https://qemu-tui.local/schema/1'><display-name>{display}</display-name></qemu-tui></metadata>
  <memory unit='MiB'>{memory}</memory>
  <currentMemory unit='MiB'>{memory}</currentMemory>
  {memory_backing}
  <vcpu placement='static'>{cpus}</vcpu>
  <os firmware='efi'>
    <type arch='x86_64' machine='q35'>hvm</type>
    <loader readonly='yes' secure='yes' type='pflash'>{code}</loader>
    <nvram>{nvram}</nvram>
    {boot_order}
  </os>
  <features><acpi/><apic/><smm state='on'/><hyperv mode='custom'><relaxed state='on'/><vapic state='on'/><spinlocks state='on' retries='8191'/></hyperv></features>
  <cpu mode='host-passthrough' check='none' migratable='on'/>
  <clock offset='localtime'><timer name='rtc' tickpolicy='catchup'/><timer name='pit' tickpolicy='delay'/><timer name='hpet' present='no'/><timer name='hypervclock' present='yes'/></clock>
  <pm><suspend-to-mem enabled='no'/><suspend-to-disk enabled='no'/></pm>
  <on_poweroff>destroy</on_poweroff><on_reboot>restart</on_reboot><on_crash>destroy</on_crash>
  <devices>
    <emulator>/usr/bin/qemu-system-x86_64</emulator>
    <disk type='file' device='disk'><driver name='qemu' type='raw' cache='none' io='native' discard='unmap'/><source file='{disk}'/><target dev='sdc' bus='sata'/></disk>
    {windows_media}
    {virtio_media}
    <controller type='sata' index='0'/><controller type='virtio-serial' index='0'/>
    {spice_agent}
    {shared_filesystem}
    <interface type='network'><mac address='{mac}'/><source network='{network}'/><model type='e1000e'/>{network_filter}</interface>
    <graphics type='spice' autoport='yes' listen='127.0.0.1'><listen type='address' address='127.0.0.1'/><image compression='off'/></graphics>
    <audio id='1' type='none'/>
    {video}
    <input type='tablet' bus='usb'/><input type='keyboard' bus='usb'/>
    <tpm model='tpm-crb'><backend type='emulator' version='2.0' persistent_state='yes'><source type='dir' path='{tpm}'/></backend></tpm>
    <rng model='virtio'><backend model='random'>/dev/urandom</backend></rng>
  </devices>
</domain>",
        name = vm.domain_name(),
        uuid = vm.id,
        display = xml_escape(&vm.name),
        memory = vm.ram_mib,
        cpus = vm.cpus,
        code = xml_escape(&code.display().to_string()),
        nvram = xml_escape(&vm.nvram_path().display().to_string()),
        disk = xml_escape(&vm.disk_path().display().to_string()),
        windows_media = windows_media,
        virtio_media = virtio_media,
        spice_agent = spice_agent,
        memory_backing = memory_backing,
        shared_filesystem = shared_filesystem,
        video = video,
        network = vm.network.network_name(),
        network_filter = network_filter,
        tpm = xml_escape(&vm.tpm_path().display().to_string()),
    ))
}

fn optical_disk_xml(media: &Path, target: &str) -> String {
    format!(
        "<disk type='file' device='cdrom'><driver name='qemu' type='raw'/><source file='{}'><seclabel relabel='no'/></source><target dev='{}' bus='sata'/><readonly/></disk>",
        xml_escape(&media.display().to_string()),
        xml_escape(target)
    )
}

fn empty_optical_disk_xml(target: &str) -> String {
    format!(
        "<disk type='file' device='cdrom'><driver name='qemu' type='raw'/><target dev='{}' bus='sata'/><readonly/></disk>",
        xml_escape(target)
    )
}

fn define_domain(vm: &RuntimeVm) -> Result<()> {
    let virtio = vm.virtio_iso.as_deref().filter(|path| path.is_file());
    let xml = domain_xml(vm, vm.install_iso.as_deref(), virtio)?;
    virsh_with_input(&["define", "/dev/stdin"], &xml).map(|_| ())
}

fn define_domain_with_media(
    vm: &RuntimeVm,
    windows_iso: &Path,
    virtio_iso: Option<&Path>,
) -> Result<()> {
    let xml = domain_xml(vm, Some(windows_iso), virtio_iso)?;
    virsh_with_input(&["define", "/dev/stdin"], &xml).map(|_| ())
}

fn network_xml(profile: NetworkProfile, physical: Option<&str>) -> String {
    let (bridge, subnet) = match profile {
        NetworkProfile::HostRoute => ("virbr77", "10.77.0"),
        NetworkProfile::PhysicalEgress => ("virbr78", "10.78.0"),
        NetworkProfile::Isolated => ("virbr79", "10.79.0"),
    };
    let forward = match profile {
        NetworkProfile::HostRoute => "<forward mode='nat'/>".to_owned(),
        NetworkProfile::PhysicalEgress => physical.map_or_else(
            || "<forward mode='nat'/>".to_owned(),
            |device| format!("<forward mode='nat' dev='{}'/>", xml_escape(device)),
        ),
        NetworkProfile::Isolated => String::new(),
    };
    let public_dns = match profile {
        NetworkProfile::PhysicalEgress => {
            "<dnsmasq:options><dnsmasq:option value='dhcp-option=option:dns-server,8.8.8.8,8.8.4.4'/></dnsmasq:options>"
        }
        NetworkProfile::HostRoute | NetworkProfile::Isolated => "",
    };
    format!(
        "<network xmlns:dnsmasq='http://libvirt.org/schemas/network/dnsmasq/1.0'><name>{}</name><bridge name='{bridge}' stp='on' delay='0'/>{forward}<ip address='{subnet}.1' netmask='255.255.255.0'><dhcp><range start='{subnet}.10' end='{subnet}.250'/></dhcp></ip>{public_dns}</network>",
        profile.network_name(),
    )
}

const PUBLIC_DNS_OPTION: &str = "dhcp-option=option:dns-server,8.8.8.8,8.8.4.4";

fn network_dns_changed(current: &str, desired: &str) -> bool {
    current.contains(PUBLIC_DNS_OPTION) != desired.contains(PUBLIC_DNS_OPTION)
}

fn network_filter_name(profile: NetworkProfile) -> Option<&'static str> {
    match profile {
        NetworkProfile::HostRoute => Some("qemu-tui-public-only-host-route"),
        NetworkProfile::PhysicalEgress => Some("qemu-tui-public-only-physical"),
        NetworkProfile::Isolated => None,
    }
}

fn network_filter_xml(profile: NetworkProfile) -> Option<String> {
    let name = network_filter_name(profile)?;
    let gateway = match profile {
        NetworkProfile::HostRoute => "10.77.0.1",
        NetworkProfile::PhysicalEgress => "10.78.0.1",
        NetworkProfile::Isolated => return None,
    };
    Some(format!(
        "<filter name='{name}' chain='root'>
  <rule action='accept' direction='out' priority='100'><ip srcipaddr='0.0.0.0' dstipaddr='255.255.255.255' protocol='udp' srcportstart='68' dstportstart='67'/></rule>
  <rule action='accept' direction='in' priority='100'><ip srcipaddr='{gateway}' protocol='udp' srcportstart='67' dstportstart='68'/></rule>
  <rule action='accept' direction='out' priority='110'><udp dstipaddr='{gateway}' dstportstart='53'/></rule>
  <rule action='accept' direction='in' priority='110'><udp srcipaddr='{gateway}' srcportstart='53'/></rule>
  <rule action='accept' direction='out' priority='111'><tcp dstipaddr='{gateway}' dstportstart='53'/></rule>
  <rule action='accept' direction='in' priority='111'><tcp srcipaddr='{gateway}' srcportstart='53'/></rule>
  <rule action='accept' direction='inout' priority='120'><arp/></rule>
  <rule action='drop' direction='out' priority='300'><ip dstipaddr='10.0.0.0' dstipmask='8'/></rule>
  <rule action='drop' direction='out' priority='301'><ip dstipaddr='100.64.0.0' dstipmask='10'/></rule>
  <rule action='drop' direction='out' priority='302'><ip dstipaddr='127.0.0.0' dstipmask='8'/></rule>
  <rule action='drop' direction='out' priority='303'><ip dstipaddr='169.254.0.0' dstipmask='16'/></rule>
  <rule action='drop' direction='out' priority='304'><ip dstipaddr='172.16.0.0' dstipmask='12'/></rule>
  <rule action='drop' direction='out' priority='305'><ip dstipaddr='192.168.0.0' dstipmask='16'/></rule>
  <rule action='drop' direction='out' priority='306'><ip dstipaddr='224.0.0.0' dstipmask='4'/></rule>
  <rule action='accept' direction='out' priority='900'><ip/></rule>
  <rule action='drop' direction='inout' priority='910'><ipv6/></rule>
  <rule action='drop' direction='out' priority='1000'/>
</filter>"
    ))
}

fn ensure_network_filter(profile: NetworkProfile) -> Result<()> {
    if let Some(mut xml) = network_filter_xml(profile) {
        if let Ok(current) = virsh_output(&[
            "nwfilter-dumpxml",
            network_filter_name(profile).context("network filter name is missing")?,
        ]) {
            let uuid = network_filter_uuid(&current)?;
            xml = network_filter_with_uuid(&xml, uuid)?;
        }
        virsh_with_input(&["nwfilter-define", "/dev/stdin", "--validate"], &xml)?;
    }
    Ok(())
}

fn network_host_input_rules(profile: NetworkProfile) -> Vec<Vec<String>> {
    let (bridge, subnet) = match profile {
        NetworkProfile::HostRoute => ("virbr77", "10.77.0.0/24"),
        NetworkProfile::PhysicalEgress => ("virbr78", "10.78.0.0/24"),
        NetworkProfile::Isolated => ("virbr79", "10.79.0.0/24"),
    };
    [
        vec!["-i", bridge, "-p", "udp", "--dport", "67", "-j", "ACCEPT"],
        vec![
            "-i", bridge, "-s", subnet, "-p", "udp", "--dport", "53", "-j", "ACCEPT",
        ],
        vec![
            "-i", bridge, "-s", subnet, "-p", "tcp", "--dport", "53", "-j", "ACCEPT",
        ],
    ]
    .into_iter()
    .map(|rule| rule.into_iter().map(str::to_owned).collect())
    .collect()
}

fn ensure_network_host_services(profile: NetworkProfile) -> Result<()> {
    for rule in network_host_input_rules(profile) {
        let present = Command::new(IPTABLES)
            .args(["-w", "5", "-C", "INPUT"])
            .args(&rule)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .context("checking the VM host-service firewall rule")?;
        if !present.success() {
            run_checked(
                Command::new(IPTABLES)
                    .args(["-w", "5", "-I", "INPUT", "1"])
                    .args(&rule),
                "allowing VM DHCP/DNS through the host firewall",
            )?;
        }
    }
    Ok(())
}

fn network_filter_uuid(xml: &str) -> Result<Uuid> {
    let value = xml
        .split_once("<uuid>")
        .and_then(|(_, rest)| rest.split_once("</uuid>"))
        .map(|(value, _)| value)
        .context("existing network filter has no UUID")?;
    Uuid::parse_str(value.trim()).context("existing network filter UUID is invalid")
}

fn network_filter_with_uuid(xml: &str, uuid: Uuid) -> Result<String> {
    let root_end = xml
        .find('>')
        .context("network filter XML has no root element")?
        + 1;
    let mut updated = String::with_capacity(xml.len() + 50);
    updated.push_str(&xml[..root_end]);
    updated.push_str(&format!("<uuid>{uuid}</uuid>"));
    updated.push_str(&xml[root_end..]);
    Ok(updated)
}

fn ensure_network(name: &str, xml: &str) -> Result<()> {
    let exists = virsh_output(&["net-info", name]).is_ok();
    if !exists {
        virsh_with_input(&["net-define", "/dev/stdin"], xml)?;
        virsh_checked(&["net-autostart", name])?;
    } else {
        let persistent = virsh_output(&["net-dumpxml", name, "--inactive"])?;
        if network_dns_changed(&persistent, xml) {
            let uuid = network_uuid(&persistent)?;
            let updated = network_with_uuid(xml, uuid)?;
            virsh_with_input(&["net-define", "/dev/stdin"], &updated)?;
            virsh_checked(&["net-autostart", name])?;
        }
    }
    let mut active = virsh_output(&["net-info", name])?
        .lines()
        .any(|line| line.trim_start().starts_with("Active:") && line.ends_with("yes"));
    if active {
        let live = virsh_output(&["net-dumpxml", name])?;
        if network_dns_changed(&live, xml) && network_connections(&live)? == 0 {
            virsh_checked(&["net-destroy", name])?;
            active = false;
        }
    }
    if !active {
        virsh_checked(&["net-start", name])?;
    }
    Ok(())
}

fn network_uuid(xml: &str) -> Result<Uuid> {
    let value = xml
        .split_once("<uuid>")
        .and_then(|(_, rest)| rest.split_once("</uuid>"))
        .map(|(value, _)| value)
        .context("existing network has no UUID")?;
    Uuid::parse_str(value.trim()).context("existing network UUID is invalid")
}

fn network_with_uuid(xml: &str, uuid: Uuid) -> Result<String> {
    let name_end = xml
        .find("</name>")
        .context("network XML has no name element")?
        + "</name>".len();
    let mut updated = String::with_capacity(xml.len() + 50);
    updated.push_str(&xml[..name_end]);
    updated.push_str(&format!("<uuid>{uuid}</uuid>"));
    updated.push_str(&xml[name_end..]);
    Ok(updated)
}

fn network_connections(xml: &str) -> Result<u32> {
    let root_end = xml.find('>').context("network XML has no root element")?;
    let root = &xml[..root_end];
    let Some((_, remainder)) = root.split_once("connections='") else {
        return Ok(0);
    };
    let value = remainder
        .split_once('\'')
        .map(|(value, _)| value)
        .context("network connection count is malformed")?;
    value
        .parse()
        .context("network connection count is not a number")
}

fn ensure_physical_network(device: &str) -> Result<()> {
    let name = NetworkProfile::PhysicalEgress.network_name();
    if let Ok(current) = virsh_output(&["net-dumpxml", name]) {
        let single = format!("dev='{}'", xml_escape(device));
        let double = format!("dev=\"{}\"", xml_escape(device));
        if !current.contains(&single) && !current.contains(&double) {
            let active = virsh_output(&["net-info", name])?
                .lines()
                .any(|line| line.trim_start().starts_with("Active:") && line.ends_with("yes"));
            if active {
                virsh_checked(&["net-destroy", name])?;
            }
            virsh_checked(&["net-undefine", name])?;
        }
    }
    ensure_network(
        name,
        &network_xml(NetworkProfile::PhysicalEgress, Some(device)),
    )
}

fn connected_physical_interface() -> Option<String> {
    let output = Command::new("/usr/bin/nmcli")
        .args(["-t", "-f", "DEVICE,TYPE,STATE", "device", "status"])
        .output()
        .ok()?;
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split(':');
            Some((fields.next()?, fields.next()?, fields.next()?))
        })
        .find(|(_, kind, state)| {
            matches!(*kind, "wifi" | "ethernet") && state.starts_with("connected")
        })
        .map(|(device, _, _)| device.to_owned())
}

fn mac_address(id: Uuid) -> String {
    let bytes = id.as_bytes();
    format!(
        "52:54:{:02x}:{:02x}:{:02x}:{:02x}",
        bytes[0], bytes[1], bytes[2], bytes[3]
    )
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('\'', "&apos;")
        .replace('"', "&quot;")
}

fn domain_status(name: &str) -> Result<RuntimeStatus> {
    let output = Command::new(VIRSH)
        .args(["--connect", CONNECTION, "domstate", name])
        .output()
        .context("querying libvirt domain state")?;
    if !output.status.success() {
        return Ok(RuntimeStatus::Missing);
    }
    Ok(parse_domain_status(&String::from_utf8_lossy(
        &output.stdout,
    )))
}

fn parse_domain_status(state: &str) -> RuntimeStatus {
    let state = state.to_ascii_lowercase();
    if state.contains("running") || state.contains("idle") {
        RuntimeStatus::Running
    } else if state.contains("pmsuspended") {
        RuntimeStatus::Sleeping
    } else if state.contains("paused") {
        RuntimeStatus::Paused
    } else {
        RuntimeStatus::Stopped
    }
}

fn require_stopped(vm: &RuntimeVm) -> Result<()> {
    match domain_status(&vm.domain_name())? {
        RuntimeStatus::Stopped | RuntimeStatus::Missing => Ok(()),
        RuntimeStatus::Running
        | RuntimeStatus::Paused
        | RuntimeStatus::Sleeping
        | RuntimeStatus::Unknown => bail!("{} must be stopped first", vm.name),
    }
}

fn reject_other_running(requested: &str) -> Result<()> {
    if let Some(other) = virsh_output(&["list", "--name"])?
        .lines()
        .find(|name| name.starts_with(DOMAIN_PREFIX) && *name != requested)
    {
        bail!("{other} is already active; only one Windows VM may run at a time");
    }
    Ok(())
}

fn wake_domain(vm: &RuntimeVm) -> Result<()> {
    let domain = vm.domain_name();
    match domain_status(&domain)? {
        RuntimeStatus::Running => return Ok(()),
        RuntimeStatus::Sleeping => virsh_checked(&["dompmwakeup", &domain])?,
        RuntimeStatus::Paused => virsh_checked(&["resume", &domain])?,
        RuntimeStatus::Stopped | RuntimeStatus::Missing => {
            bail!("{} is stopped; start it instead", vm.name)
        }
        RuntimeStatus::Unknown => bail!("{} is in an unknown libvirt state", vm.name),
    }
    Ok(())
}

fn undefine_if_present(name: &str) -> Result<()> {
    if domain_status(name)? != RuntimeStatus::Missing {
        let output = Command::new(VIRSH)
            .args([
                "--connect",
                CONNECTION,
                "undefine",
                name,
                "--keep-nvram",
                "--keep-tpm",
            ])
            .output()?;
        if !output.status.success() {
            bail!(
                "could not undefine {name}: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
    }
    Ok(())
}

fn virsh_output(arguments: &[&str]) -> Result<String> {
    let output = Command::new(VIRSH)
        .args(["--connect", CONNECTION])
        .args(arguments)
        .output()
        .context("running virsh")?;
    if !output.status.success() {
        bail!(
            "libvirt: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    String::from_utf8(output.stdout).context("libvirt returned invalid text")
}

fn virsh_checked(arguments: &[&str]) -> Result<()> {
    virsh_output(arguments).map(|_| ())
}

fn virsh_with_input(arguments: &[&str], input: &str) -> Result<String> {
    let mut child = Command::new(VIRSH)
        .args(["--connect", CONNECTION])
        .args(arguments)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .context("opening virsh input")?
        .write_all(input.as_bytes())?;
    let output = child.wait_with_output()?;
    if !output.status.success() {
        bail!(
            "libvirt: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    String::from_utf8(output.stdout).context("libvirt returned invalid text")
}

fn home_for_uid(uid: u32) -> Result<PathBuf> {
    let passwd = fs::read_to_string("/etc/passwd").context("reading /etc/passwd")?;
    let home = passwd
        .lines()
        .filter_map(|line| {
            let fields: Vec<_> = line.split(':').collect();
            (fields.len() >= 7 && fields[2].parse::<u32>().ok() == Some(uid))
                .then(|| PathBuf::from(fields[5]))
        })
        .next()
        .context("authenticated desktop user is missing from /etc/passwd")?;
    if !is_normal_absolute(&home) {
        bail!("desktop user has an invalid home directory");
    }
    let canonical = home.canonicalize().context("resolving desktop home")?;
    if canonical != home || canonical.metadata()?.uid() != uid {
        bail!("desktop home is not a safe user-owned directory");
    }
    Ok(home)
}

fn validate_filesystem_uuid(value: &str) -> Result<()> {
    if value.is_empty()
        || value.len() > 64
        || !value
            .chars()
            .all(|character| character.is_ascii_hexdigit() || character == '-')
    {
        bail!("invalid filesystem UUID");
    }
    Ok(())
}

fn validate_real_directory(path: &Path, uid: u32) -> Result<()> {
    if !is_normal_absolute(path) {
        bail!("path must be absolute and cannot contain . or ..");
    }
    let metadata = path
        .symlink_metadata()
        .with_context(|| format!("inspecting {}", path.display()))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        bail!("{} is not a safe directory", path.display());
    }
    if path.canonicalize()? != path {
        bail!("{} contains a symbolic link", path.display());
    }
    if metadata.uid() != uid {
        bail!("{} must be owned by the desktop user", path.display());
    }
    Ok(())
}

fn validate_iso(path: &Path, uid: u32) -> Result<()> {
    validate_iso_for_owners(path, &[uid], "desktop user")
}

fn validate_runtime_iso(path: &Path, uid: u32) -> Result<()> {
    let mut owners = vec![uid];
    if let Some(libvirt_uid) = user_uid("libvirt-qemu") {
        owners.push(libvirt_uid);
    }
    validate_iso_for_owners(path, &owners, "desktop or libvirt user")
}

fn validate_iso_for_owners(path: &Path, owners: &[u32], owner_description: &str) -> Result<()> {
    if !is_normal_absolute(path) {
        bail!("ISO path must be absolute and cannot contain . or ..");
    }
    let metadata = path
        .symlink_metadata()
        .with_context(|| format!("opening ISO {}", path.display()))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() || !owners.contains(&metadata.uid())
    {
        bail!("ISO must be a regular file owned by the {owner_description}");
    }
    if !(1_048_576..=34_359_738_368).contains(&metadata.len()) {
        bail!("ISO size is outside the supported 1 MiB to 32 GiB range");
    }
    if path.canonicalize()? != path {
        bail!("ISO path contains a symbolic link");
    }
    Ok(())
}

fn findmnt_value(path: &Path, field: &str) -> Result<String> {
    let output = Command::new("/usr/bin/findmnt")
        .args(["--raw", "--noheadings", "--output", field, "--target"])
        .arg(path)
        .output()
        .with_context(|| format!("finding mount for {}", path.display()))?;
    if !output.status.success() {
        bail!("cannot identify filesystem for {}", path.display());
    }
    let value = String::from_utf8(output.stdout)?.trim().to_owned();
    if value.is_empty() {
        bail!("filesystem has no {field}");
    }
    Ok(value)
}

fn filesystem_type(path: &Path) -> Result<String> {
    findmnt_value(path, "FSTYPE")
}

fn filesystem_uuid_for(path: &Path) -> Result<String> {
    let value = findmnt_value(path, "UUID")?;
    validate_filesystem_uuid(&value)?;
    Ok(value)
}

fn mount_target_for(path: &Path) -> Result<PathBuf> {
    let target = PathBuf::from(findmnt_value(path, "TARGET")?);
    if !is_normal_absolute(&target) {
        bail!("filesystem mount target is unsafe");
    }
    Ok(target)
}

fn external_media_acl_stop(mount: &Path) -> PathBuf {
    mount
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| mount.to_path_buf())
}

fn first_existing(candidates: &[&str], description: &str) -> Result<PathBuf> {
    candidates
        .iter()
        .map(PathBuf::from)
        .find(|path| path.is_file())
        .with_context(|| format!("{description} is missing; install edk2-ovmf"))
}

fn ovmf_code() -> Result<PathBuf> {
    first_existing(
        &[
            "/usr/share/edk2/x64/OVMF_CODE.secboot.4m.fd",
            "/usr/share/edk2/x64/OVMF_CODE.secboot.fd",
            "/usr/share/OVMF/OVMF_CODE.secboot.fd",
        ],
        "secure-boot OVMF firmware",
    )
}

fn ovmf_vars_template() -> Result<PathBuf> {
    first_existing(
        &[
            "/usr/share/edk2/x64/OVMF_VARS.4m.fd",
            "/usr/share/edk2/x64/OVMF_VARS.fd",
            "/usr/share/OVMF/OVMF_VARS.fd",
        ],
        "OVMF variable template",
    )
}

fn user_uid(name: &str) -> Option<u32> {
    fs::read_to_string("/etc/passwd")
        .ok()?
        .lines()
        .find_map(|line| {
            let mut fields = line.split(':');
            let candidate = fields.next()?;
            let _password = fields.next()?;
            let uid = fields.next()?.parse().ok()?;
            (candidate == name).then_some(uid)
        })
}

fn user_exists(name: &str) -> bool {
    user_uid(name).is_some()
}

fn run_checked(command: &mut Command, action: &str) -> Result<()> {
    let output = command
        .output()
        .with_context(|| format!("{action}: could not start command"))?;
    if !output.status.success() {
        let error = String::from_utf8_lossy(&output.stderr);
        let error = error.trim();
        if error.is_empty() {
            bail!("{action} failed with {}", output.status);
        }
        bail!("{action}: {error}");
    }
    Ok(())
}

fn set_owner_recursive(path: &Path, uid: u32) -> Result<()> {
    run_checked(
        Command::new("/usr/bin/chown")
            .args(["--recursive", "--no-dereference", &format!("{uid}:{uid}")])
            .arg(path),
        "setting VM ownership",
    )
}

fn set_owner(path: &Path, uid: u32) -> Result<()> {
    run_checked(
        Command::new("/usr/bin/chown")
            .args(["--no-dereference", &format!("{uid}:{uid}")])
            .arg(path),
        "setting directory ownership",
    )
}

fn validate_snapshot(snapshot: &Snapshot) -> Result<()> {
    crate::model::validate_name(&snapshot.name).map_err(|error| anyhow!(error))?;
    Ok(())
}

fn delete_subvolume(path: &Path) -> Result<()> {
    if !path.exists() {
        return Ok(());
    }
    run_checked(
        Command::new(BTRFS).args(["subvolume", "delete"]).arg(path),
        "deleting Btrfs subvolume",
    )
}

fn is_subvolume(path: &Path) -> bool {
    Command::new(BTRFS)
        .args(["subvolume", "show"])
        .arg(path)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn remove_package(package: &Path) -> Result<()> {
    if !package.exists() {
        return Ok(());
    }
    let snapshots = package.join("snapshots");
    if snapshots.is_dir() {
        for entry in fs::read_dir(&snapshots)? {
            let path = entry?.path();
            if is_subvolume(&path) {
                delete_subvolume(&path)?;
            } else if path.is_dir() {
                fs::remove_dir_all(path)?;
            } else {
                fs::remove_file(path)?;
            }
        }
    }
    for entry in fs::read_dir(package)? {
        let path = entry?.path();
        if is_subvolume(&path) {
            delete_subvolume(&path)?;
        }
    }
    fs::remove_dir_all(package).context("removing VM package")
}

fn read_snapshot_directories(root: &Path) -> Result<Vec<PathBuf>> {
    if !root.exists() {
        return Ok(Vec::new());
    }
    let mut snapshots = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let path = entry.path();
        let metadata = path.symlink_metadata()?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            bail!("unsafe entry in snapshot directory: {}", path.display());
        }
        snapshots.push(path);
    }
    snapshots.sort();
    Ok(snapshots)
}

fn qemu_img_convert(source: &Path, destination: &Path) -> Result<()> {
    let temporary = destination.with_extension("qcow2.partial");
    run_checked(
        Command::new(QEMU_IMG)
            .args(["convert", "-p", "-f", "raw", "-O", "qcow2", "-c"])
            .arg(source)
            .arg(&temporary),
        "converting VM disk",
    )?;
    fs::rename(temporary, destination)?;
    Ok(())
}

fn copy_directory_if_present(source: &Path, destination: &Path) -> Result<()> {
    if !source.exists() {
        return Ok(());
    }
    let metadata = source.symlink_metadata()?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        bail!("{} is not a safe directory", source.display());
    }
    fs::create_dir(destination)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let from = entry.path();
        let to = destination.join(entry.file_name());
        let metadata = from.symlink_metadata()?;
        if metadata.file_type().is_symlink() {
            bail!("refusing to export symbolic link {}", from.display());
        } else if metadata.is_dir() {
            copy_directory_if_present(&from, &to)?;
        } else if metadata.is_file() {
            fs::copy(from, to)?;
        } else {
            bail!("refusing to export special file {}", from.display());
        }
    }
    Ok(())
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

fn checksums_for_tree(root: &Path) -> Result<Vec<(String, String)>> {
    fn visit(directory: &Path, files: &mut Vec<PathBuf>) -> Result<()> {
        for entry in fs::read_dir(directory)? {
            let path = entry?.path();
            let metadata = path.symlink_metadata()?;
            if metadata.file_type().is_symlink() {
                bail!("refusing symbolic link in export: {}", path.display());
            } else if metadata.is_dir() {
                visit(&path, files)?;
            } else if metadata.is_file() {
                if path.file_name().and_then(|name| name.to_str()) != Some("SHA256SUMS") {
                    files.push(path);
                }
            } else {
                bail!("refusing special file in export: {}", path.display());
            }
        }
        Ok(())
    }

    let mut files = Vec::new();
    visit(root, &mut files)?;
    files.sort();
    files
        .into_iter()
        .map(|path| {
            let relative = path.strip_prefix(root)?.to_string_lossy().into_owned();
            Ok((relative, sha256(&path)?))
        })
        .collect()
}

fn send_receive_subvolume(source: &Path, destination: &Path, received_name: &str) -> Result<()> {
    let source_name = source
        .file_name()
        .context("transfer subvolume has no name")?
        .to_owned();
    let mut sender = Command::new(BTRFS)
        .args(["send"])
        .arg(source)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("starting Btrfs send")?;
    let send_output = sender.stdout.take().context("opening Btrfs send output")?;
    let receiver_output = Command::new(BTRFS)
        .args(["receive"])
        .arg(destination)
        .stdin(Stdio::from(send_output))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .context("starting Btrfs receive")?;
    let sender_output = sender.wait_with_output()?;
    if !sender_output.status.success() {
        bail!(
            "Btrfs send failed: {}",
            String::from_utf8_lossy(&sender_output.stderr).trim()
        );
    }
    if !receiver_output.status.success() {
        bail!(
            "Btrfs receive failed: {}",
            String::from_utf8_lossy(&receiver_output.stderr).trim()
        );
    }
    let received = destination.join(source_name);
    let target = destination.join(received_name);
    if target.exists() {
        bail!("transfer target already exists: {}", target.display());
    }
    fs::rename(&received, &target)?;
    if received_name == "active" {
        run_checked(
            Command::new(BTRFS)
                .args(["property", "set", "-ts"])
                .arg(&target)
                .args(["ro", "false"]),
            "making transferred VM writable",
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_vm() -> RuntimeVm {
        RuntimeVm {
            id: Uuid::parse_str("79b08061-6317-4fa5-b748-80e5f7fe10c2").unwrap(),
            name: "Work & <Lab>".into(),
            package_root:
                "/home/test/.local/share/qemu-tui/vms/79b08061-6317-4fa5-b748-80e5f7fe10c2".into(),
            filesystem_uuid: None,
            ram_mib: 4096,
            cpus: 4,
            disk_gib: 80,
            network: NetworkProfile::HostRoute,
            display: DisplayProfile::CompatibleVga,
            shared_folder: None,
            phase: VmPhase::Installing,
            install_iso: Some("/home/test/Windows & 11.iso".into()),
            virtio_iso: Some("/home/test/virtio.iso".into()),
            created_at: Utc::now(),
        }
    }

    #[test]
    fn parses_domain_statistics() {
        let values =
            parse_domstats("Domain: 'vm'\ncpu.time=500\nballoon.rss=1024\nblock.0.rd.bytes=10\n");
        assert_eq!(parse_stat(&values, "cpu.time"), Some(500));
        assert_eq!(parse_stat(&values, "balloon.rss"), Some(1024));
    }

    #[test]
    fn recognizes_guest_sleep_as_active() {
        assert_eq!(
            parse_domain_status("pmsuspended\n"),
            RuntimeStatus::Sleeping
        );
        assert!(RuntimeStatus::Sleeping.is_active());
        assert!(RuntimeStatus::Paused.is_active());
        assert!(!RuntimeStatus::Stopped.is_active());
    }

    #[test]
    fn network_profiles_have_distinct_semantics() {
        let host = network_xml(NetworkProfile::HostRoute, None);
        let physical = network_xml(NetworkProfile::PhysicalEgress, Some("wlp0s20f3"));
        let isolated = network_xml(NetworkProfile::Isolated, None);
        assert!(host.contains("mode='nat'"));
        assert!(physical.contains("dev='wlp0s20f3'"));
        assert!(!isolated.contains("<forward"));
        assert!(!host.contains(PUBLIC_DNS_OPTION));
        assert!(physical.contains(PUBLIC_DNS_OPTION));
        assert!(!isolated.contains(PUBLIC_DNS_OPTION));
    }

    #[test]
    fn detects_public_dns_migration_in_both_directions() {
        let host = network_xml(NetworkProfile::HostRoute, None);
        let physical = network_xml(NetworkProfile::PhysicalEgress, Some("wlp0s20f3"));
        assert!(network_dns_changed(&physical, &host));
        assert!(network_dns_changed(&host, &physical));
        assert!(!network_dns_changed(&host, &host));
        assert!(!network_dns_changed(&physical, &physical));
    }

    #[test]
    fn preserves_network_identity_and_reads_live_connection_count() {
        let uuid = Uuid::parse_str("51f33d3f-264c-453b-a09e-3ff9f38476a1").unwrap();
        let current =
            format!("<network connections='1'><name>test</name><uuid>{uuid}</uuid></network>");
        assert_eq!(network_uuid(&current).unwrap(), uuid);
        assert_eq!(network_connections(&current).unwrap(), 1);
        assert_eq!(
            network_connections("<network><name>test</name></network>").unwrap(),
            0
        );
        let updated = network_with_uuid(
            "<network><name>test</name><bridge name='virbr99'/></network>",
            uuid,
        )
        .unwrap();
        assert!(updated.contains(&format!("<name>test</name><uuid>{uuid}</uuid>")));
    }

    #[test]
    fn escapes_untrusted_xml_values() {
        assert_eq!(xml_escape("<&'\""), "&lt;&amp;&apos;&quot;");
        let vm = sample_vm();
        let media = format!(
            "{}{}",
            xml_escape(&vm.name),
            xml_escape(vm.install_iso.as_ref().unwrap().to_str().unwrap())
        );
        assert!(!media.contains("Work & <Lab>"));
        assert!(media.contains("&amp;"));
    }

    #[test]
    fn generated_domain_is_local_and_has_no_audio_hardware() {
        let vm = sample_vm();
        let xml = domain_xml_with_code(
            &vm,
            None,
            vm.virtio_iso.as_deref(),
            Path::new("/firmware/OVMF & secure.fd"),
        )
        .unwrap();
        assert!(xml.contains("listen='127.0.0.1'"));
        assert!(xml.contains("OVMF &amp; secure.fd"));
        assert!(xml.contains("Windows &amp; 11.iso"));
        assert!(!xml.contains("<sound"));
        assert!(xml.contains("<audio id='1' type='none'/>"));
        assert!(xml.contains("<model type='vga'"));
        assert!(xml.contains("<target dev='sdc' bus='sata'/>"));
        assert!(!xml.contains("bus='virtio'/></disk>"));
        assert!(xml.contains("<model type='e1000e'/>"));
        assert!(xml.contains("<filterref filter='qemu-tui-public-only-host-route'/>"));
        assert!(
            xml.contains("<pm><suspend-to-mem enabled='no'/><suspend-to-disk enabled='no'/></pm>")
        );
        assert!(xml.find("<boot dev='cdrom'/>").unwrap() < xml.find("<boot dev='hd'/>").unwrap());
    }

    #[test]
    fn shared_folder_uses_virtiofs_and_shared_memory() {
        let mut vm = sample_vm();
        vm.shared_folder = Some(SharedFolder {
            path: "/home/test/Documents/QemuTui/Work & <Lab>".into(),
            read_only: true,
        });
        let xml = domain_xml_with_code(
            &vm,
            None,
            vm.virtio_iso.as_deref(),
            Path::new("/firmware/OVMF.fd"),
        )
        .unwrap();
        assert!(xml.contains("<source type='memfd'/><access mode='shared'/"));
        assert!(xml.contains("<driver type='virtiofs' queue='1024'/"));
        assert!(xml.contains("Work &amp; &lt;Lab&gt;"));
        assert!(xml.contains("<target dir='qemu-tui'/><readonly/>"));
    }

    #[test]
    fn windows_integration_launcher_installs_dependencies_in_order() {
        let winfsp = WINDOWS_SETUP_CMD.find("winfsp.msi").unwrap();
        let virtio = WINDOWS_SETUP_CMD.find("virtio-win-gt-x64.msi").unwrap();
        assert!(winfsp < virtio);
        assert!(WINDOWS_SETUP_CMD.contains("Start-Process -FilePath '%~f0' -Verb RunAs"));
        assert!(WINDOWS_SETUP_CMD.contains("sc.exe config VirtioFsSvc start= auto"));
        assert!(WINDOWS_SETUP_CMD.contains("shutdown.exe /r"));
        assert!(
            WINDOWS_DISABLE_HOTKEYS_CMD
                .contains("HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Policies\\Explorer")
        );
        assert!(WINDOWS_DISABLE_HOTKEYS_CMD.contains("/v NoWinKeys /t REG_DWORD /d 1 /f"));
        assert!(WINDOWS_RESTORE_HOTKEYS_CMD.contains("/v NoWinKeys /f"));
        assert!(WINDOWS_DISABLE_HOTKEYS_CMD.contains("goto already_disabled"));
        assert!(WINDOWS_RESTORE_HOTKEYS_CMD.contains("goto already_enabled"));
        assert!(WINDOWS_DISABLE_HOTKEYS_CMD.contains("HKEY_USERS\\%~2"));
        assert!(WINDOWS_RESTORE_HOTKEYS_CMD.contains("HKEY_USERS\\%~2"));
        assert!(WINDOWS_DISABLE_HOTKEYS_CMD.contains("whoami.exe /user /fo csv /nh"));
        assert!(WINDOWS_DISABLE_HOTKEYS_CMD.contains("-Verb RunAs"));
        assert!(WINDOWS_SETUP_README.contains(WINDOWS_DISABLE_HOTKEYS_FILE));
        assert!(WINDOWS_SETUP_README.contains(WINDOWS_RESTORE_HOTKEYS_FILE));
        assert!(WINDOWS_SETUP_README.contains(WINDOWS_TOOLS_MENU_FILE));
        assert!(WINDOWS_TOOLS_MENU_CMD.contains("choice /C 12345Q"));
        assert!(WINDOWS_TOOLS_MENU_CMD.contains("NoWinKeys.*0x1"));
        assert!(WINDOWS_TOOLS_MENU_CMD.contains("%~dp0INSTALL-QEMU-TUI.cmd"));
        assert!(WINDOWS_TOOLS_MENU_CMD.contains(WINDOWS_DISABLE_HOTKEYS_FILE));
        assert!(WINDOWS_TOOLS_MENU_CMD.contains(WINDOWS_RESTORE_HOTKEYS_FILE));
        assert!(WINDOWS_AUTORUN.contains("open=QEMU-TUI-TOOLS.cmd"));
    }

    #[test]
    fn optical_media_xml_is_read_only_and_escapes_paths() {
        let xml = optical_disk_xml(Path::new("/home/test/QEMU & Tools.iso"), "sdb");
        assert!(xml.contains("QEMU &amp; Tools.iso"));
        assert!(xml.contains("<target dev='sdb' bus='sata'/"));
        assert!(xml.contains("<readonly/>"));
        assert!(xml.contains("<seclabel relabel='no'/>"));
        let empty = empty_optical_disk_xml("sdb");
        assert!(empty.contains("<target dev='sdb' bus='sata'/"));
        assert!(!empty.contains("<source"));
    }

    #[test]
    fn adaptive_display_uses_qxl_agent_and_ready_guest_tools_media() {
        let mut vm = sample_vm();
        vm.display = DisplayProfile::SpiceAutoResize;
        vm.phase = VmPhase::Ready;
        vm.install_iso = None;
        let xml = domain_xml_with_code(
            &vm,
            None,
            vm.virtio_iso.as_deref(),
            Path::new("/firmware/OVMF.fd"),
        )
        .unwrap();
        assert!(xml.contains("<model type='qxl'"));
        assert!(xml.contains("name='com.redhat.spice.0'"));
        assert!(xml.contains("<target dev='sdb' bus='sata'/>"));
        assert!(xml.contains("<seclabel relabel='no'/>"));
        assert!(!xml.contains("<model type='vga'"));
        assert!(!xml.contains("Windows &amp; 11.iso"));
    }

    #[test]
    fn public_network_filter_allows_infrastructure_and_blocks_private_targets() {
        let xml = network_filter_xml(NetworkProfile::HostRoute).unwrap();
        assert!(xml.contains("dstipaddr='10.77.0.1' dstportstart='53'"));
        assert!(xml.contains("srcportstart='68' dstportstart='67'"));
        for range in [
            "10.0.0.0",
            "100.64.0.0",
            "169.254.0.0",
            "172.16.0.0",
            "192.168.0.0",
        ] {
            assert!(xml.contains(&format!("dstipaddr='{range}'")));
        }
        assert!(!xml.contains("direction='in' priority='901'><ip/>"));
        assert!(xml.contains("direction='inout' priority='910'><ipv6/>"));
        assert!(xml.contains("direction='out' priority='1000'"));
        assert!(network_filter_xml(NetworkProfile::Isolated).is_none());
    }

    #[test]
    fn existing_network_filter_uuid_is_preserved_for_updates() {
        let uuid = Uuid::parse_str("20557130-8ef9-4113-8720-cf363adc0938").unwrap();
        let current = format!("<filter name='test'><uuid>{uuid}</uuid></filter>");
        assert_eq!(network_filter_uuid(&current).unwrap(), uuid);
        let updated = network_filter_with_uuid("<filter name='test'></filter>", uuid).unwrap();
        assert!(updated.contains(&format!("<uuid>{uuid}</uuid>")));
    }

    #[test]
    fn host_firewall_exposes_only_dhcp_and_dns_on_the_vm_bridge() {
        let rules = network_host_input_rules(NetworkProfile::HostRoute);
        assert_eq!(rules.len(), 3);
        assert!(
            rules
                .iter()
                .all(|rule| rule.iter().any(|item| item == "virbr77"))
        );
        assert!(
            rules
                .iter()
                .all(|rule| rule.iter().any(|item| item == "ACCEPT"))
        );
        assert!(
            rules
                .iter()
                .any(|rule| rule.iter().any(|item| item == "67"))
        );
        assert_eq!(
            rules
                .iter()
                .filter(|rule| rule.iter().any(|item| item == "53"))
                .count(),
            2
        );
    }

    #[test]
    fn rejects_old_protocol() {
        let context = HelperContext {
            uid: 1000,
            home: "/home/test".into(),
        };
        let mut samples = MetricSampler::default();
        let line = serde_json::json!({
            "version": PROTOCOL_VERSION - 1,
            "body": {"op": "probe"}
        })
        .to_string();
        let response = handle_line(&context, &mut samples, &line);
        assert!(!response.ok);
        assert!(response.message.contains("unsupported protocol"));
    }

    #[test]
    fn runtime_acl_traversal_includes_active_storage() {
        let context = HelperContext {
            uid: 1000,
            home: "/home/test".into(),
        };
        let vm = sample_vm();
        let traversal = context.runtime_traversal(&vm.package_root).unwrap();
        assert!(traversal.contains(&vm.package_root));
        assert!(traversal.contains(&vm.active_root()));
    }

    #[test]
    fn external_media_acl_includes_the_mount_parent_gate() {
        assert_eq!(
            external_media_acl_stop(Path::new("/run/media/ziggy/kingluks")),
            Path::new("/run/media/ziggy")
        );
    }
}
