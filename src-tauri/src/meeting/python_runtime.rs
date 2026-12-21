//! Snack-owned Python lifecycle for local transcription.

use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use futures_util::future::join_all;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tauri::{AppHandle, Manager};

use super::python_process::python_command;

const RUNTIME_ID: &str = "cpython-3.12.13+20260718";
const PYTHON_VERSION: (u8, u8, u8) = (3, 12, 13);
const REQUIREMENTS: &str = include_str!("requirements.lock.txt");
const STATE_FILE: &str = ".runtime-state.json";
const LEGACY_READY_FILE: &str = ".requirements-installed";
const PIP_LOG_FILE: &str = "pip-install.log";
const PIP_DEBUG_LOG_FILE: &str = "pip-debug.log";
const DEPENDENCY_CHECK_LOG_FILE: &str = "dependency-check.log";
const PYTORCH_CPU_INDEX: &str = "https://download.pytorch.org/whl/cpu";
const PYPI_OFFICIAL_INDEX: &str = "https://pypi.org/simple";
const PYPI_ALIYUN_INDEX: &str = "https://mirrors.aliyun.com/pypi/simple";
const PYPI_TENCENT_INDEX: &str = "https://mirrors.cloud.tencent.com/pypi/simple";
const PYPI_INDEX_CANDIDATES: &[&str] = &[
    PYPI_ALIYUN_INDEX,
    PYPI_TENCENT_INDEX,
    PYPI_OFFICIAL_INDEX,
];
const INDEX_PROBE_TIMEOUT: Duration = Duration::from_secs(3);
const PIP_REQUEST_TIMEOUT_SECS: &str = "20";
const PIP_REQUEST_RETRIES: &str = "2";
const COMMAND_POLL_INTERVAL: Duration = Duration::from_millis(250);
const STALE_VENV_CLEANUP_ATTEMPTS: u8 = 12;
const STALE_VENV_CLEANUP_INTERVAL: Duration = Duration::from_millis(500);
const VENV_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const PIP_TIMEOUT: Duration = Duration::from_secs(45 * 60);
const DEPENDENCY_CHECK_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const MAX_DIAGNOSTIC_LINES: usize = 120;
const MAX_DIAGNOSTIC_BYTES: usize = 16 * 1024;
const MAX_PIP_DEBUG_LINES: usize = 30;
const PYTHON_INFO_SCRIPT: &str = concat!(
    "import json,platform,sys;",
    "print(json.dumps({'major':sys.version_info.major,'minor':sys.version_info.minor,",
    "'patch':sys.version_info.micro,'machine':platform.machine()}))"
);
const DEPENDENCY_CHECK_SCRIPT: &str = concat!(
    "import funasr,librosa,modelscope,numpy,sentencepiece,soundfile,torch,torchaudio;",
    "torch.zeros(1).numpy()"
);
static RUNTIME_SETUP_LOCK: Mutex<()> = Mutex::new(());
const DISK_PATTERNS: &[&str] = &["no space left", "errno 28", "disk full"];
const PERMISSION_PATTERNS: &[&str] = &["permission denied", "access is denied", "errno 13"];
const COMPATIBILITY_PATTERNS: &[&str] = &[
    "requires-python",
    "requires python",
    "no matching distribution found",
    "could not find a version that satisfies",
    "not a supported wheel",
];
const NETWORK_PATTERNS: &[&str] = &[
    "timed out",
    "connecttimeouterror",
    "readtimeouterror",
    "newconnectionerror",
    "max retries exceeded",
    "connection error",
    "connectionreseterror",
    "remotedisconnected",
    "protocolerror",
    "temporary failure in name resolution",
    "connection",
    "network is unreachable",
    "name or service not known",
    "certificate verify",
    "sslerror",
    "proxyerror",
];
const PIP_DEBUG_NETWORK_MARKERS: &[&str] = &[
    "connection error",
    "connecttimeouterror",
    "readtimeouterror",
    "newconnectionerror",
    "max retries exceeded",
    "timed out",
    "sslerror",
    "proxyerror",
    "connectionreseterror",
    "remotedisconnected",
    "protocolerror",
    "temporary failure in name resolution",
    "name or service not known",
    "network is unreachable",
    "certificate verify",
    "retrying (",
];

pub(crate) struct RuntimeSetup<'a> {
    pub(crate) app: &'a AppHandle,
    pub(crate) runtime_dir: &'a Path,
    pub(crate) on_stage: &'a dyn Fn(RuntimeSetupStage),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RuntimeSetupStage {
    Checking,
    CreatingEnvironment,
    InstallingDependencies,
    Ready,
}

#[derive(Debug)]
struct ManagedPython {
    executable: PathBuf,
    version: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RuntimeManifest {
    runtime_id: String,
    python_version: String,
    target: String,
    sha256: String,
}

#[derive(Debug, Deserialize)]
struct PythonInfo {
    major: u8,
    minor: u8,
    patch: u8,
    machine: String,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct RuntimeState {
    runtime_id: String,
    python_version: String,
    requirements_sha256: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FailureCategory {
    Package,
    Compatibility,
    Network,
    Disk,
    Permission,
    Timeout,
    Dependency,
}

impl FailureCategory {
    fn as_str(self) -> &'static str {
        match self {
            Self::Package => "package",
            Self::Compatibility => "compatibility",
            Self::Network => "network",
            Self::Disk => "disk",
            Self::Permission => "permission",
            Self::Timeout => "timeout",
            Self::Dependency => "dependency",
        }
    }

    fn user_message(self) -> &'static str {
        match self {
            Self::Package => "Snack 本地运行环境缺失或损坏，请更新或重新安装 Snack 后重试",
            Self::Compatibility => "本地运行环境与转写依赖不兼容，请更新 Snack 后重试",
            Self::Network => "网络异常，下载本地转写依赖失败，请切换网络或检查代理设置后重试",
            Self::Disk => "磁盘空间不足，无法安装本地转写依赖，请清理空间后重试",
            Self::Permission => "无法写入本地运行环境，请检查磁盘权限后重试",
            Self::Timeout => "本地转写依赖安装超时，请检查网络后重试",
            Self::Dependency => "本地转写依赖安装失败，请查看 Snack 日志后重试",
        }
    }
}

#[derive(Debug)]
struct RuntimeFailure {
    category: FailureCategory,
    diagnostic: String,
    exit_code: Option<i32>,
    attempts: u8,
}

impl RuntimeFailure {
    fn package(diagnostic: impl Into<String>) -> Self {
        Self {
            category: FailureCategory::Package,
            diagnostic: diagnostic.into(),
            exit_code: None,
            attempts: 0,
        }
    }
}

struct CommandOutcome {
    success: bool,
    timed_out: bool,
    exit_code: Option<i32>,
    diagnostic: String,
}

pub(crate) fn ensure_ready(params: RuntimeSetup<'_>) -> Result<PathBuf, String> {
    match ensure_ready_inner(&params) {
        Ok(executable) => Ok(executable),
        Err(failure) => {
            log_failure(params.app, &failure);
            Err(failure.category.user_message().to_string())
        }
    }
}

fn ensure_ready_inner(params: &RuntimeSetup<'_>) -> Result<PathBuf, RuntimeFailure> {
    let _guard = RUNTIME_SETUP_LOCK
        .lock()
        .map_err(|_| RuntimeFailure::package("local runtime setup lock poisoned"))?;
    (params.on_stage)(RuntimeSetupStage::Checking);
    fs::create_dir_all(params.runtime_dir)
        .map_err(|error| failure_from_io("create runtime directory", error))?;
    fs::write(
        params.runtime_dir.join("requirements.lock.txt"),
        REQUIREMENTS,
    )
    .map_err(|error| failure_from_io("write dependency lock", error))?;
    fs::remove_file(params.runtime_dir.join("requirements.txt")).ok();
    fs::remove_file(params.runtime_dir.join(LEGACY_READY_FILE)).ok();
    let managed = locate_managed_python(params.app)?;
    let expected = expected_state(&managed);
    if !environment_is_current(params.app, params.runtime_dir, &expected, &managed) {
        (params.on_stage)(RuntimeSetupStage::CreatingEnvironment);
        rebuild_environment(params.runtime_dir, &managed)?;
        (params.on_stage)(RuntimeSetupStage::InstallingDependencies);
        install_dependencies(params.app, params.runtime_dir)?;
        verify_dependencies(params.runtime_dir)?;
        write_state(params.runtime_dir, &expected)?;
    }
    (params.on_stage)(RuntimeSetupStage::Ready);
    Ok(venv_python(params.runtime_dir))
}

fn locate_managed_python(app: &AppHandle) -> Result<ManagedPython, RuntimeFailure> {
    let resource_dir = app
        .path()
        .resource_dir()
        .map_err(|error| RuntimeFailure::package(format!("resolve resource directory: {error}")))?;
    let root = resolve_python_runtime_root(&resource_dir);
    validate_runtime_manifest(&root)?;
    let executable = bundled_python(&root);
    let info = inspect_python(&executable)?;
    validate_python_info(&info)?;
    Ok(ManagedPython {
        executable,
        version: format!("{}.{}.{}", info.major, info.minor, info.patch),
    })
}

fn resolve_python_runtime_root(resource_dir: &Path) -> PathBuf {
    let base = resource_dir.join("python-runtime");
    let arch_dir = base.join(expected_target_triple());
    if arch_dir.join("runtime-manifest.json").is_file() {
        return arch_dir;
    }
    base
}

fn validate_runtime_manifest(root: &Path) -> Result<(), RuntimeFailure> {
    let path = root.join("runtime-manifest.json");
    let bytes = fs::read(&path)
        .map_err(|error| RuntimeFailure::package(format!("read {}: {error}", path.display())))?;
    let manifest: RuntimeManifest = serde_json::from_slice(&bytes)
        .map_err(|error| RuntimeFailure::package(format!("parse runtime manifest: {error}")))?;
    if manifest.runtime_id != RUNTIME_ID || manifest.python_version != version_string() {
        return Err(RuntimeFailure::package(format!(
            "unexpected runtime manifest: {} {}",
            manifest.runtime_id, manifest.python_version
        )));
    }
    if !manifest.target.contains(expected_target_family()) {
        return Err(RuntimeFailure::package(format!(
            "runtime target mismatch: {}",
            manifest.target
        )));
    }
    if manifest.sha256 != expected_runtime_sha256() {
        return Err(RuntimeFailure::package("runtime asset digest mismatch"));
    }
    Ok(())
}

fn inspect_python(executable: &Path) -> Result<PythonInfo, RuntimeFailure> {
    if !executable.is_file() {
        return Err(RuntimeFailure::package(format!(
            "managed interpreter missing: {}",
            executable.display()
        )));
    }
    let output = python_command(executable)
        .args(["-I", "-c", PYTHON_INFO_SCRIPT])
        .output()
        .map_err(|error| RuntimeFailure::package(format!("start managed interpreter: {error}")))?;
    decode_python_info(output)
}

fn decode_python_info(output: std::process::Output) -> Result<PythonInfo, RuntimeFailure> {
    if !output.status.success() {
        return Err(RuntimeFailure::package(format!(
            "managed interpreter exited {:?}: {}",
            output.status.code(),
            sanitize_diagnostic(&String::from_utf8_lossy(&output.stderr))
        )));
    }
    serde_json::from_slice(&output.stdout)
        .map_err(|error| RuntimeFailure::package(format!("read managed Python version: {error}")))
}

fn validate_python_info(info: &PythonInfo) -> Result<(), RuntimeFailure> {
    if (info.major, info.minor, info.patch) != PYTHON_VERSION {
        return Err(RuntimeFailure::package(format!(
            "managed Python version mismatch: {}.{}.{}",
            info.major, info.minor, info.patch
        )));
    }
    if normalized_arch(&info.machine) != expected_arch() {
        return Err(RuntimeFailure::package(format!(
            "managed Python architecture mismatch: {}",
            info.machine
        )));
    }
    Ok(())
}

fn expected_state(managed: &ManagedPython) -> RuntimeState {
    RuntimeState {
        runtime_id: RUNTIME_ID.to_string(),
        python_version: managed.version.clone(),
        requirements_sha256: requirements_sha256(),
    }
}

fn environment_is_current(
    app: &AppHandle,
    runtime_dir: &Path,
    expected: &RuntimeState,
    managed: &ManagedPython,
) -> bool {
    let state_path = runtime_dir.join(STATE_FILE);
    let Ok(bytes) = fs::read(state_path) else {
        return false;
    };
    let Ok(saved) = serde_json::from_slice::<RuntimeState>(&bytes) else {
        return false;
    };
    if &saved != expected {
        return false;
    }
    if venv_is_healthy(runtime_dir) {
        return true;
    }
    // Upgrading from a single-arch bundle to the universal bundle (or moving the
    // app bundle) changes the bundled Python path referenced by `pyvenv.cfg`.
    // Repair `pyvenv.cfg` in place when the runtime identity and lock match so
    // existing installs do not have to re-download all dependencies.
    if repair_venv_base_python(runtime_dir, managed) && venv_is_healthy(runtime_dir) {
        crate::logging::write_app_log(
            app,
            "info",
            "meeting-model",
            "repaired local Python venv path after app layout change",
            Some(&serde_json::json!({
                "runtimeId": RUNTIME_ID,
                "managedPython": managed.executable.display().to_string(),
            })),
        );
        return true;
    }
    false
}

fn venv_is_healthy(runtime_dir: &Path) -> bool {
    inspect_python(&venv_python(runtime_dir))
        .and_then(|info| validate_python_info(&info))
        .is_ok()
        && dependencies_import(runtime_dir)
}

fn repair_venv_base_python(runtime_dir: &Path, managed: &ManagedPython) -> bool {
    if !venv_python(runtime_dir).is_file() {
        return false;
    }
    let cfg_path = runtime_dir.join("venv").join("pyvenv.cfg");
    let Ok(content) = fs::read_to_string(&cfg_path) else {
        return false;
    };
    let Some(updated) = rewrite_pyvenv_cfg(&content, &managed.executable) else {
        return false;
    };
    let temporary = runtime_dir
        .join("venv")
        .join(format!("pyvenv.cfg.{}.tmp", std::process::id()));
    if fs::write(&temporary, updated.as_bytes()).is_err() {
        return false;
    }
    if fs::rename(&temporary, &cfg_path).is_err() {
        // Windows `rename` fails when the destination exists; remove and retry.
        fs::remove_file(&cfg_path).ok();
        if fs::rename(&temporary, &cfg_path).is_err() {
            fs::remove_file(&temporary).ok();
            return false;
        }
    }
    true
}

fn rewrite_pyvenv_cfg(content: &str, managed_executable: &Path) -> Option<String> {
    let home = managed_executable.parent()?.to_string_lossy();
    let executable = managed_executable.to_string_lossy();
    let mut changed = false;
    let mut lines = Vec::new();
    for line in content.lines() {
        let trimmed_line = line.trim_end_matches('\r');
        if let Some((key, _)) = trimmed_line.split_once('=') {
            let rewritten = match key.trim() {
                "home" => Some(format!("home = {home}")),
                "executable" => Some(format!("executable = {executable}")),
                _ => None,
            };
            if let Some(replacement) = rewritten {
                if trimmed_line != replacement {
                    changed = true;
                }
                lines.push(replacement);
                continue;
            }
        }
        lines.push(trimmed_line.to_string());
    }
    changed.then(|| format!("{}\n", lines.join("\n")))
}

fn dependencies_import(runtime_dir: &Path) -> bool {
    python_command(&venv_python(runtime_dir))
        .args(["-I", "-c", DEPENDENCY_CHECK_SCRIPT])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn rebuild_environment(runtime_dir: &Path, managed: &ManagedPython) -> Result<(), RuntimeFailure> {
    let venv = runtime_dir.join("venv");
    fs::remove_file(runtime_dir.join(STATE_FILE)).ok();
    if venv.exists() {
        let mut last_error = None;
        for attempt in 0..STALE_VENV_CLEANUP_ATTEMPTS {
            match fs::remove_dir_all(&venv) {
                Ok(()) => {
                    last_error = None;
                    break;
                }
                Err(error) => {
                    last_error = Some(error);
                    if attempt + 1 < STALE_VENV_CLEANUP_ATTEMPTS {
                        thread::sleep(STALE_VENV_CLEANUP_INTERVAL);
                    }
                }
            }
        }
        if let Some(error) = last_error {
            return Err(failure_from_io(
                "remove stale virtual environment after retries",
                error,
            ));
        }
    }
    let mut command = python_command(&managed.executable);
    command.args(["-I", "-m", "venv", "--copies"]).arg(&venv);
    let outcome = run_logged_command(
        &mut command,
        &runtime_dir.join("venv-create.log"),
        VENV_TIMEOUT,
    )?;
    if outcome.success {
        return Ok(());
    }
    Err(failure_from_outcome(outcome, 1))
}

fn install_dependencies(app: &AppHandle, runtime_dir: &Path) -> Result<(), RuntimeFailure> {
    let indexes = resolve_pip_indexes();
    let mut last_failure = None;
    for (offset, index_url) in indexes.iter().enumerate() {
        let attempt = u8::try_from(offset + 1).unwrap_or(u8::MAX);
        crate::logging::write_app_log(
            app,
            "info",
            "meeting-model",
            "installing local Python dependencies",
            Some(&serde_json::json!({
                "attempt": attempt,
                "indexUrl": sanitize_url_token(index_url),
            })),
        );
        let outcome = run_pip(runtime_dir, index_url)?;
        if outcome.success {
            return Ok(());
        }
        let failure = failure_from_outcome(outcome, attempt);
        let should_fallback = should_try_next_index(failure.category) && offset + 1 < indexes.len();
        if !should_fallback {
            return Err(failure);
        }
        crate::logging::write_app_log(
            app,
            "warn",
            "meeting-model",
            "local Python dependency install failed; falling back to next PyPI index",
            Some(&serde_json::json!({
                "attempt": attempt,
                "indexUrl": sanitize_url_token(index_url),
                "category": failure.category.as_str(),
                "exitCode": failure.exit_code,
            })),
        );
        last_failure = Some(failure);
        thread::sleep(Duration::from_secs(1));
    }
    Err(last_failure.unwrap_or_else(|| RuntimeFailure::package("no PyPI index configured")))
}

fn resolve_pip_indexes() -> Vec<String> {
    let custom = std::env::var("PIP_INDEX_URL")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    let probed = probe_pip_indexes();
    merge_pip_indexes(custom, probed)
}

fn merge_pip_indexes(custom: Option<String>, probed: Vec<&'static str>) -> Vec<String> {
    let mut result = Vec::with_capacity(probed.len() + 1);
    if let Some(url) = custom {
        result.push(url);
    }
    for candidate in probed {
        if !result.iter().any(|existing| existing == candidate) {
            result.push(candidate.to_string());
        }
    }
    result
}

fn probe_pip_indexes() -> Vec<&'static str> {
    let probes = run_async(async {
        let Ok(client) = reqwest::Client::builder()
            .timeout(INDEX_PROBE_TIMEOUT)
            .connect_timeout(INDEX_PROBE_TIMEOUT)
            .user_agent("pip/25.0")
            .build()
        else {
            return PYPI_INDEX_CANDIDATES
                .iter()
                .map(|&index| (index, None))
                .collect::<Vec<_>>();
        };
        let tasks = PYPI_INDEX_CANDIDATES.iter().map(|&index| {
            let client = client.clone();
            async move {
                let probe_url = format!("{}/pip/", index.trim_end_matches('/'));
                let started = Instant::now();
                let latency = match client.head(&probe_url).send().await {
                    Ok(response)
                        if response.status().is_success() || response.status().is_redirection() =>
                    {
                        Some(started.elapsed())
                    }
                    _ => None,
                };
                (index, latency)
            }
        });
        join_all(tasks).await
    });
    rank_pip_indexes(&probes)
}

fn run_async<F: std::future::Future>(future: F) -> F::Output {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.block_on(future)
    } else {
        tauri::async_runtime::block_on(future)
    }
}

fn rank_pip_indexes(probes: &[(&'static str, Option<Duration>)]) -> Vec<&'static str> {
    let mut reachable = probes
        .iter()
        .filter_map(|&(index, latency)| latency.map(|elapsed| (index, elapsed)))
        .collect::<Vec<_>>();
    reachable.sort_by_key(|&(_, elapsed)| elapsed);
    let mut ordered = reachable
        .into_iter()
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    for &(index, latency) in probes {
        if latency.is_none() {
            ordered.push(index);
        }
    }
    ordered
}

fn run_pip(runtime_dir: &Path, index_url: &str) -> Result<CommandOutcome, RuntimeFailure> {
    let debug_log_path = runtime_dir.join(PIP_DEBUG_LOG_FILE);
    fs::remove_file(&debug_log_path).ok();
    let mut command = pip_install_command(runtime_dir, index_url, &debug_log_path);
    let mut outcome =
        run_logged_command(&mut command, &runtime_dir.join(PIP_LOG_FILE), PIP_TIMEOUT)?;
    if !outcome.success {
        let debug_diagnostic = extract_pip_debug_diagnostic(&debug_log_path);
        if !debug_diagnostic.is_empty() {
            outcome.diagnostic = merge_diagnostics(&outcome.diagnostic, &debug_diagnostic);
        }
    }
    fs::remove_file(&debug_log_path).ok();
    Ok(outcome)
}

fn pip_install_command(runtime_dir: &Path, index_url: &str, debug_log_path: &Path) -> Command {
    let mut command = python_command(&venv_python(runtime_dir));
    command.args([
        "-I",
        "-m",
        "pip",
        "install",
        "--disable-pip-version-check",
        "--prefer-binary",
        &format!("--timeout={PIP_REQUEST_TIMEOUT_SECS}"),
        &format!("--retries={PIP_REQUEST_RETRIES}"),
        "--index-url",
        index_url,
    ]);
    command.arg("--log").arg(debug_log_path);
    if let Some(index) = pytorch_index_for(std::env::consts::OS) {
        command.args(["--extra-index-url", index]);
    }
    command
        .arg("--requirement")
        .arg(runtime_dir.join("requirements.lock.txt"));
    command.env("PIP_NO_INPUT", "1");
    command.env("PIP_CACHE_DIR", runtime_dir.join("pip-cache"));
    command.env("PYTHONUTF8", "1");
    command
}

fn extract_pip_debug_diagnostic(path: &Path) -> String {
    let raw = read_log_tail_bytes(path, MAX_DIAGNOSTIC_BYTES * 16);
    if raw.is_empty() {
        return String::new();
    }
    extract_pip_debug_network_lines(&String::from_utf8_lossy(&raw))
}

fn extract_pip_debug_network_lines(raw: &str) -> String {
    let matches = raw
        .lines()
        .filter(|line| {
            let lower = line.to_ascii_lowercase();
            contains_any(&lower, PIP_DEBUG_NETWORK_MARKERS)
        })
        .map(sanitize_line)
        .collect::<Vec<_>>();
    let start = matches.len().saturating_sub(MAX_PIP_DEBUG_LINES);
    matches[start..].join("\n")
}

fn merge_diagnostics(primary: &str, debug_network: &str) -> String {
    if debug_network.is_empty() {
        return primary.to_string();
    }
    if primary.is_empty() {
        return trim_to_last_bytes(debug_network, MAX_DIAGNOSTIC_BYTES);
    }
    let combined = format!("{primary}\n[pip-network-debug]\n{debug_network}");
    trim_to_last_bytes(&combined, MAX_DIAGNOSTIC_BYTES)
}

fn pytorch_index_for(target_os: &str) -> Option<&'static str> {
    (target_os == "windows").then_some(PYTORCH_CPU_INDEX)
}

fn verify_dependencies(runtime_dir: &Path) -> Result<(), RuntimeFailure> {
    let mut command = python_command(&venv_python(runtime_dir));
    command.args(["-I", "-c", DEPENDENCY_CHECK_SCRIPT]);
    let outcome = run_logged_command(
        &mut command,
        &runtime_dir.join(DEPENDENCY_CHECK_LOG_FILE),
        DEPENDENCY_CHECK_TIMEOUT,
    )?;
    if outcome.success {
        return Ok(());
    }
    Err(failure_from_outcome(outcome, 1))
}

fn run_logged_command(
    command: &mut Command,
    log_path: &Path,
    timeout: Duration,
) -> Result<CommandOutcome, RuntimeFailure> {
    let stdout =
        File::create(log_path).map_err(|error| failure_from_io("create diagnostic log", error))?;
    let stderr = stdout
        .try_clone()
        .map_err(|error| failure_from_io("open diagnostic log", error))?;
    let mut child = command
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr))
        .spawn()
        .map_err(|error| failure_from_io("start local runtime command", error))?;
    let started = Instant::now();
    let (status, timed_out) = wait_for_child(&mut child, started, timeout)?;
    let diagnostic = sanitize_log_file(log_path);
    Ok(CommandOutcome {
        success: status.is_some_and(|value| value.success()) && !timed_out,
        timed_out,
        exit_code: status.and_then(|value| value.code()),
        diagnostic,
    })
}

fn wait_for_child(
    child: &mut std::process::Child,
    started: Instant,
    timeout: Duration,
) -> Result<(Option<std::process::ExitStatus>, bool), RuntimeFailure> {
    loop {
        let status = child
            .try_wait()
            .map_err(|error| failure_from_io("wait for local runtime command", error))?;
        if status.is_some() {
            return Ok((status, false));
        }
        if started.elapsed() >= timeout {
            child.kill().ok();
            let status = child.wait().ok();
            return Ok((status, true));
        }
        thread::sleep(COMMAND_POLL_INTERVAL);
    }
}

fn failure_from_outcome(outcome: CommandOutcome, attempts: u8) -> RuntimeFailure {
    RuntimeFailure {
        category: classify_failure(&outcome.diagnostic, outcome.timed_out),
        diagnostic: outcome.diagnostic,
        exit_code: outcome.exit_code,
        attempts,
    }
}

fn failure_from_io(action: &str, error: std::io::Error) -> RuntimeFailure {
    let category = match error.kind() {
        std::io::ErrorKind::PermissionDenied => FailureCategory::Permission,
        std::io::ErrorKind::StorageFull => FailureCategory::Disk,
        _ => FailureCategory::Package,
    };
    RuntimeFailure {
        category,
        diagnostic: format!("{action}: {error}"),
        exit_code: None,
        attempts: 0,
    }
}

fn classify_failure(diagnostic: &str, timed_out: bool) -> FailureCategory {
    if timed_out {
        return FailureCategory::Timeout;
    }
    let detail = diagnostic.to_ascii_lowercase();
    classify_diagnostic(&detail)
}

fn classify_diagnostic(detail: &str) -> FailureCategory {
    [
        (FailureCategory::Disk, DISK_PATTERNS),
        (FailureCategory::Permission, PERMISSION_PATTERNS),
        (FailureCategory::Network, NETWORK_PATTERNS),
        (FailureCategory::Compatibility, COMPATIBILITY_PATTERNS),
    ]
    .into_iter()
    .find_map(|(category, patterns)| contains_any(detail, patterns).then_some(category))
    .unwrap_or(FailureCategory::Dependency)
}

fn contains_any(value: &str, patterns: &[&str]) -> bool {
    patterns.iter().any(|pattern| value.contains(pattern))
}

fn should_try_next_index(category: FailureCategory) -> bool {
    !matches!(
        category,
        FailureCategory::Disk | FailureCategory::Permission | FailureCategory::Package
    )
}

fn write_state(runtime_dir: &Path, state: &RuntimeState) -> Result<(), RuntimeFailure> {
    let path = runtime_dir.join(STATE_FILE);
    let temporary = runtime_dir.join(format!("{STATE_FILE}.{}.tmp", std::process::id()));
    let bytes = serde_json::to_vec_pretty(state)
        .map_err(|error| RuntimeFailure::package(format!("serialize runtime state: {error}")))?;
    fs::write(&temporary, bytes).map_err(|error| failure_from_io("write runtime state", error))?;
    fs::remove_file(&path).ok();
    fs::rename(&temporary, &path).map_err(|error| failure_from_io("save runtime state", error))
}

fn log_failure(app: &AppHandle, failure: &RuntimeFailure) {
    crate::logging::write_app_log(
        app,
        "error",
        "meeting-model",
        "local Python runtime setup failed",
        Some(&serde_json::json!({
            "category": failure.category.as_str(),
            "runtimeId": RUNTIME_ID,
            "exitCode": failure.exit_code,
            "attempts": failure.attempts,
            "diagnostic": failure.diagnostic,
        })),
    );
}

pub(crate) fn model_download_failure(
    app: &AppHandle,
    log_path: &Path,
    exit_code: Option<i32>,
) -> String {
    let diagnostic = sanitize_log_file(log_path);
    let mut failure = failure_from_outcome(
        CommandOutcome {
            success: false,
            timed_out: false,
            exit_code,
            diagnostic,
        },
        1,
    );
    if failure.category == FailureCategory::Dependency {
        failure.diagnostic = format!("ModelScope downloader failed\n{}", failure.diagnostic);
    }
    log_failure(app, &failure);
    model_download_message(failure.category).to_string()
}

fn model_download_message(category: FailureCategory) -> &'static str {
    match category {
        FailureCategory::Network | FailureCategory::Timeout => {
            "模型下载失败，请检查网络或代理设置后重试"
        }
        FailureCategory::Disk => "磁盘空间不足，模型下载未完成，请清理空间后重试",
        FailureCategory::Permission => "无法写入模型文件，请检查磁盘权限后重试",
        _ => "模型下载失败，请查看 Snack 日志后重试",
    }
}

pub(crate) fn sanitize_download_log(path: &Path) {
    sanitize_log_file(path);
}

fn sanitize_log_file(path: &Path) -> String {
    let raw = read_log_tail(path);
    let sanitized = sanitize_diagnostic(&String::from_utf8_lossy(&raw));
    fs::write(path, sanitized.as_bytes()).ok();
    sanitized
}

fn read_log_tail(path: &Path) -> Vec<u8> {
    read_log_tail_bytes(path, MAX_DIAGNOSTIC_BYTES * 4)
}

fn read_log_tail_bytes(path: &Path, max_bytes: usize) -> Vec<u8> {
    let Ok(mut file) = File::open(path) else {
        return Vec::new();
    };
    let length = file.metadata().map(|metadata| metadata.len()).unwrap_or(0);
    let start = length.saturating_sub(max_bytes as u64);
    if file.seek(SeekFrom::Start(start)).is_err() {
        return Vec::new();
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok();
    bytes
}

fn sanitize_diagnostic(value: &str) -> String {
    let lines = value.lines().map(sanitize_line).collect::<Vec<_>>();
    let start = lines.len().saturating_sub(MAX_DIAGNOSTIC_LINES);
    let joined = lines[start..].join("\n");
    trim_to_last_bytes(&joined, MAX_DIAGNOSTIC_BYTES)
}

fn sanitize_line(line: &str) -> String {
    let lower = line.to_ascii_lowercase();
    let contains_url = lower.contains("://");
    let exposes_secret = contains_any(
        &lower,
        &["authorization:", "password=", "passwd=", "api_key="],
    ) || (!contains_url && lower.contains("token="));
    if exposes_secret {
        return "[redacted sensitive diagnostic line]".to_string();
    }
    line.split_whitespace()
        .map(sanitize_url_token)
        .collect::<Vec<_>>()
        .join(" ")
}

fn sanitize_url_token(token: &str) -> String {
    let Some(scheme_at) = token.find("://") else {
        return token.to_string();
    };
    let authority_start = scheme_at + 3;
    let suffix = &token[authority_start..];
    let authority_end = suffix.find('/').unwrap_or(suffix.len());
    let authority = &suffix[..authority_end];
    let safe_authority = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let mut safe = format!("{}{}", &token[..authority_start], safe_authority);
    safe.push_str(&suffix[authority_end..]);
    let secret_at = safe.find(['?', '#']).unwrap_or(safe.len());
    safe.truncate(secret_at);
    safe
}

fn trim_to_last_bytes(value: &str, limit: usize) -> String {
    if value.len() <= limit {
        return value.to_string();
    }
    let mut start = value.len() - limit;
    while !value.is_char_boundary(start) {
        start += 1;
    }
    format!("[diagnostic truncated]\n{}", &value[start..])
}

fn requirements_sha256() -> String {
    format!("{:x}", Sha256::digest(REQUIREMENTS.as_bytes()))
}

fn version_string() -> String {
    format!(
        "{}.{}.{}",
        PYTHON_VERSION.0, PYTHON_VERSION.1, PYTHON_VERSION.2
    )
}

fn bundled_python(root: &Path) -> PathBuf {
    if cfg!(target_os = "windows") {
        root.join("python/python.exe")
    } else {
        root.join("python/bin/python3")
    }
}

pub(crate) fn venv_python(runtime_dir: &Path) -> PathBuf {
    if cfg!(target_os = "windows") {
        runtime_dir.join("venv/Scripts/python.exe")
    } else {
        runtime_dir.join("venv/bin/python")
    }
}

fn expected_target_triple() -> &'static str {
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        "aarch64-apple-darwin"
    } else if cfg!(target_os = "macos") {
        "x86_64-apple-darwin"
    } else {
        "x86_64-pc-windows-msvc"
    }
}

fn expected_target_family() -> &'static str {
    if cfg!(target_os = "windows") {
        "windows"
    } else {
        "apple-darwin"
    }
}

fn expected_arch() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "x86_64"
    }
}

fn expected_runtime_sha256() -> &'static str {
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        "9a1e9e06175c10efd8378b904b07fa21bd791ab3345d7cdffeb4a76c9ff55903"
    } else if cfg!(target_os = "macos") {
        "8e6b7e6533bdf746287008edf91102e7bee0a6ca1d24f16c4514237cafd706c5"
    } else {
        "0d422a1439ec308e03f47df551bc30f5994727c456e414b026d202bcda9b7c1c"
    }
}

fn normalized_arch(value: &str) -> &'static str {
    match value.to_ascii_lowercase().as_str() {
        "arm64" | "aarch64" => "arm64",
        "amd64" | "x86_64" => "x86_64",
        _ => "unknown",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_actionable_failures() {
        assert_eq!(
            classify_failure("No matching distribution found for modelscope", false),
            FailureCategory::Compatibility
        );
        assert_eq!(
            classify_failure("Temporary failure in name resolution", false),
            FailureCategory::Network
        );
        assert_eq!(
            classify_failure("OSError: [Errno 28] No space left", false),
            FailureCategory::Disk
        );
        assert_eq!(classify_failure("", true), FailureCategory::Timeout);
    }

    #[test]
    fn prefers_network_when_pip_falls_through_to_no_matching_distribution() {
        let diagnostic = concat!(
            "Retrying after connection broken by ProxyError\n",
            "Could not find a version that satisfies the requirement funasr==1.3.14\n",
            "No matching distribution found for funasr==1.3.14",
        );
        assert_eq!(
            classify_failure(diagnostic, false),
            FailureCategory::Network
        );
    }

    #[test]
    fn redacts_credentials_and_query_parameters() {
        let raw = concat!(
            "GET https://alice:secret@example.com/simple?token=abc\n",
            "Authorization: Bearer secret\n",
        );
        let sanitized = sanitize_diagnostic(raw);
        assert!(sanitized.contains("https://example.com/simple"));
        assert!(!sanitized.contains("alice"));
        assert!(!sanitized.contains("secret"));
        assert!(!sanitized.contains("token"));
    }

    #[test]
    fn runtime_state_changes_with_dependency_lock() {
        let state = RuntimeState {
            runtime_id: RUNTIME_ID.to_string(),
            python_version: version_string(),
            requirements_sha256: requirements_sha256(),
        };
        assert_eq!(state.runtime_id, "cpython-3.12.13+20260718");
        assert_eq!(state.requirements_sha256.len(), 64);
    }

    #[test]
    fn pins_intel_numpy_and_checks_torch_bridge() {
        assert!(REQUIREMENTS.contains(
            "numpy==1.26.4 ; sys_platform == \"darwin\" and platform_machine == \"x86_64\""
        ));
        assert!(DEPENDENCY_CHECK_SCRIPT.contains("torch.zeros(1).numpy()"));
    }

    #[test]
    fn pins_and_imports_the_windows_sentencepiece_build() {
        assert!(REQUIREMENTS.contains("sentencepiece==0.2.0 ; sys_platform == \"win32\""));
        assert!(DEPENDENCY_CHECK_SCRIPT.contains("sentencepiece"));
    }

    #[test]
    fn allows_slow_dependency_check_cold_starts() {
        assert!(DEPENDENCY_CHECK_TIMEOUT >= Duration::from_secs(5 * 60));
    }

    #[test]
    fn uses_the_official_cpu_wheel_index_on_windows() {
        assert_eq!(pytorch_index_for("windows"), Some(PYTORCH_CPU_INDEX));
        assert_eq!(pytorch_index_for("macos"), None);
        let command = pip_install_command(
            Path::new("runtime"),
            PYPI_ALIYUN_INDEX,
            Path::new("runtime/pip-debug.log"),
        );
        let args = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert!(args.iter().any(|arg| arg == PYPI_ALIYUN_INDEX));
        assert!(args.iter().any(|arg| arg == "--log"));
        if cfg!(target_os = "windows") {
            assert!(args.iter().any(|arg| arg == PYTORCH_CPU_INDEX));
        } else {
            assert!(!args.iter().any(|arg| arg == PYTORCH_CPU_INDEX));
        }
    }

    #[test]
    fn rewrites_pyvenv_cfg_home_and_executable_without_touching_other_fields() {
        let original = concat!(
            "home = /Applications/Snack.app/Contents/Resources/python-runtime/python/bin\n",
            "include-system-site-packages = false\n",
            "version = 3.12.13\n",
            "executable = /Applications/Snack.app/Contents/Resources/python-runtime/python/bin/python3\n",
            "command = /Applications/Snack.app/Contents/Resources/python-runtime/python/bin/python3 -m venv --copies /tmp/venv\n",
        );
        let target = Path::new(
            "/Applications/Snack.app/Contents/Resources/python-runtime/aarch64-apple-darwin/python/bin/python3",
        );
        let updated = rewrite_pyvenv_cfg(original, target).expect("cfg should update");
        assert!(updated.contains(
            "home = /Applications/Snack.app/Contents/Resources/python-runtime/aarch64-apple-darwin/python/bin\n"
        ));
        assert!(updated.contains(
            "executable = /Applications/Snack.app/Contents/Resources/python-runtime/aarch64-apple-darwin/python/bin/python3\n"
        ));
        assert!(updated.contains("include-system-site-packages = false\n"));
        assert!(updated.contains("version = 3.12.13\n"));
        assert!(rewrite_pyvenv_cfg(&updated, target).is_none());
    }

    #[test]
    fn ranks_reachable_pypi_indexes_by_latency_and_keeps_fallbacks() {
        let ranked = rank_pip_indexes(&[
            (PYPI_ALIYUN_INDEX, Some(Duration::from_millis(120))),
            (PYPI_TENCENT_INDEX, None),
            (PYPI_OFFICIAL_INDEX, Some(Duration::from_millis(45))),
        ]);
        assert_eq!(
            ranked,
            vec![PYPI_OFFICIAL_INDEX, PYPI_ALIYUN_INDEX, PYPI_TENCENT_INDEX]
        );

        let merged = merge_pip_indexes(
            Some("https://custom.example/simple".to_string()),
            vec![PYPI_ALIYUN_INDEX, PYPI_OFFICIAL_INDEX],
        );
        assert_eq!(
            merged,
            vec![
                "https://custom.example/simple",
                PYPI_ALIYUN_INDEX,
                PYPI_OFFICIAL_INDEX
            ]
        );
    }

    #[test]
    fn classifies_pip_debug_connect_timeout_as_network_not_compatibility() {
        let primary = concat!(
            "ERROR: Could not find a version that satisfies the requirement scikit-learn>=1.1.0 (from versions: none)\n",
            "ERROR: No matching distribution found for scikit-learn>=1.1.0",
        );
        let debug_raw = concat!(
            "2026-12-21T16:31:09,000 Starting new HTTPS connection (1): pypi.org:443\n",
            "2026-12-21T16:31:09,870 Could not fetch URL https://pypi.org/simple/scikit-learn/: connection error: HTTPSConnectionPool(host='pypi.org', port=443): Max retries exceeded with url: /simple/scikit-learn/ (Caused by ConnectTimeoutError(..., 'Connection to pypi.org timed out. (connect timeout=20.0)')) - skipping\n",
        );
        let debug_network = extract_pip_debug_network_lines(debug_raw);
        assert!(debug_network.contains("ConnectTimeoutError"));
        assert!(!debug_network.contains("Starting new HTTPS connection"));
        let combined = merge_diagnostics(primary, &debug_network);
        assert_eq!(
            classify_failure(&combined, false),
            FailureCategory::Network
        );
    }

    #[test]
    fn keeps_genuine_http_404_missing_package_as_compatibility() {
        let primary = concat!(
            "ERROR: Could not find a version that satisfies the requirement nonexistent==99.0 (from versions: none)\n",
            "ERROR: No matching distribution found for nonexistent==99.0",
        );
        let debug_raw = concat!(
            "2026-12-21T16:31:09,000 Starting new HTTPS connection (1): mirrors.aliyun.com:443\n",
            "2026-12-21T16:31:09,200 Could not fetch URL https://mirrors.aliyun.com/pypi/simple/nonexistent/: 404 Client Error: Not Found for url: https://mirrors.aliyun.com/pypi/simple/nonexistent/ - skipping\n",
        );
        let debug_network = extract_pip_debug_network_lines(debug_raw);
        assert!(debug_network.is_empty());
        let combined = merge_diagnostics(primary, &debug_network);
        assert_eq!(
            classify_failure(&combined, false),
            FailureCategory::Compatibility
        );
    }

    #[test]
    fn fallback_skips_local_disk_and_permission_failures() {
        assert!(should_try_next_index(FailureCategory::Network));
        assert!(should_try_next_index(FailureCategory::Timeout));
        assert!(should_try_next_index(FailureCategory::Compatibility));
        assert!(should_try_next_index(FailureCategory::Dependency));
        assert!(!should_try_next_index(FailureCategory::Disk));
        assert!(!should_try_next_index(FailureCategory::Permission));
        assert!(!should_try_next_index(FailureCategory::Package));
    }

    #[test]
    fn resolves_cross_platform_venv_paths() {
        let path = venv_python(Path::new("runtime"));
        if cfg!(target_os = "windows") {
            assert!(path.ends_with("venv/Scripts/python.exe"));
        } else {
            assert!(path.ends_with("venv/bin/python"));
        }
    }

    #[test]
    fn prefers_per_arch_python_runtime_root_when_universal_layout_is_present() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("python-runtime");
        assert_eq!(resolve_python_runtime_root(dir.path()), base);

        let arch_dir = base.join(expected_target_triple());
        fs::create_dir_all(&arch_dir).unwrap();
        fs::write(arch_dir.join("runtime-manifest.json"), "{}").unwrap();
        assert_eq!(resolve_python_runtime_root(dir.path()), arch_dir);
    }

    #[test]
    fn rejects_mismatched_python_arch_in_info_validation() {
        let wrong_machine = if expected_arch() == "arm64" {
            "x86_64"
        } else {
            "arm64"
        };
        let info = PythonInfo {
            major: PYTHON_VERSION.0,
            minor: PYTHON_VERSION.1,
            patch: PYTHON_VERSION.2,
            machine: wrong_machine.to_string(),
        };
        assert!(validate_python_info(&info).is_err());
    }
}
