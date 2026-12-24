//! Podman and Podman-managed monitoring tools (Prometheus, Grafana, Loki).
//!
//! Podman itself is detected from a user-configured custom path or the user's
//! login-shell `PATH`, never installed silently with root privileges. On macOS
//! with Homebrew available, Yerd runs `brew install podman`; on Linux it
//! returns the OS package-manager command so the user can install Podman
//! explicitly.
//!
//! Prometheus, Grafana, and Loki require Podman and run as rootless containers
//! attached to a shared `yerd-monitoring` Podman network so they can reach one
//! another by container name while exposing only their own port on the host.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use yerd_core::network::ChildEnvPlan;
use yerd_ipc::ToolStatus;
use yerd_platform::PlatformDirs;

use super::{
    custom_path, drain, external, note, tool_dir, ProgressTx, Tool, ToolError, VERSION_MARKER,
};

/// Shared rootless Podman network connecting Yerd's monitoring containers.
pub(crate) const MONITORING_NETWORK: &str = "yerd-monitoring";

/// Budget for quick `podman` probes such as `--version` or `network exists`.
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// Budget for pulling container images on slower connections.
const PULL_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// Budget for creating/starting or removing a container.
const CONTAINER_TIMEOUT: Duration = Duration::from_secs(60);

/// Static container specification for one Podman-managed monitoring tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MonitoringSpec {
    /// Fully qualified container image reference.
    pub image: &'static str,
    /// Stable container name used by Podman and internal DNS.
    pub container: &'static str,
    /// Host and container TCP port exposed for this tool.
    pub port: u16,
    /// Version marker recorded after a successful install.
    pub marker: &'static str,
}

/// Return the container specification for a monitoring tool, or `None`.
#[must_use]
pub(crate) const fn monitoring_spec(tool: Tool) -> Option<MonitoringSpec> {
    match tool {
        Tool::Prometheus => Some(MonitoringSpec {
            image: "docker.io/prom/prometheus:latest",
            container: "yerd-prometheus",
            port: 9090,
            marker: "latest",
        }),
        Tool::Grafana => Some(MonitoringSpec {
            image: "docker.io/grafana/grafana:latest",
            container: "yerd-grafana",
            port: 3000,
            marker: "latest",
        }),
        Tool::Loki => Some(MonitoringSpec {
            image: "docker.io/grafana/loki:latest",
            container: "yerd-loki",
            port: 3100,
            marker: "latest",
        }),
        _ => None,
    }
}

/// Parse the version token from `podman --version` output, e.g.
/// `"podman version 6.2.1"` -> `Some("6.2.1")`.
#[must_use]
pub(crate) fn parse_podman_version(output: &str) -> Option<String> {
    let line = output.lines().next()?.trim();
    let mut parts = line.split_whitespace();
    while let Some(part) = parts.next() {
        if part.eq_ignore_ascii_case("version") {
            let trimmed = parts.next()?.trim_start_matches('v');
            return trimmed
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_digit())
                .then(|| trimmed.to_owned());
        }
    }
    None
}

/// Arguments passed to `podman` to pull a monitoring image.
#[must_use]
pub(crate) const fn pull_args(spec: MonitoringSpec) -> [&'static str; 2] {
    ["pull", spec.image]
}

/// Arguments passed to `podman` to create and start a monitoring container on
/// the shared [`MONITORING_NETWORK`].
#[must_use]
pub(crate) fn run_args(spec: MonitoringSpec) -> Vec<String> {
    vec![
        "run".to_owned(),
        "-d".to_owned(),
        "--replace".to_owned(),
        "--name".to_owned(),
        spec.container.to_owned(),
        "--network".to_owned(),
        MONITORING_NETWORK.to_owned(),
        "-p".to_owned(),
        format!("{}:{}", spec.port, spec.port),
        spec.image.to_owned(),
    ]
}

/// Human-readable hint explaining how to install Podman on the current OS
/// without silently elevating privileges inside Yerd.
#[must_use]
pub(crate) fn install_hint() -> &'static str {
    if cfg!(target_os = "macos") {
        "Podman is not installed. Run `brew install podman && podman machine init && podman machine start`, then refresh Tooling."
    } else if cfg!(target_os = "linux") {
        "Podman is not installed. Install it with your package manager (Fedora: `sudo dnf install podman`, Ubuntu/Debian: `sudo apt install podman`, Arch: `sudo pacman -S podman`), then refresh Tooling."
    } else {
        "Podman is not installed on this platform. Install Podman manually and refresh Tooling."
    }
}

/// Mark the `podman` entry of `tools` as installed when a usable `podman`
/// binary was detected on the host.
pub(crate) fn apply_detection(
    tools: &mut [ToolStatus],
    path: Option<&Path>,
    version: Option<&str>,
) {
    let Some(path) = path else {
        return;
    };
    let Some(entry) = tools.iter_mut().find(|t| t.id == Tool::Podman.id()) else {
        return;
    };
    entry.installed = true;
    entry.external = false;
    entry.external_path = Some(path.display().to_string());
    entry.version = version.map(str::to_owned);
}

/// Locate `podman` using an explicit custom path first, then `user_path`.
#[must_use]
pub(crate) fn locate(
    dirs: &PlatformDirs,
    user_path: Option<&[PathBuf]>,
    data_bin: &Path,
    data_root: &Path,
) -> Option<PathBuf> {
    if let Some(custom) = custom_path(dirs, Tool::Podman) {
        if external::is_executable(&custom) {
            return Some(custom);
        }
    }
    let search_dirs = user_path?;
    external::find_in_path(search_dirs, Tool::Podman.primary_bin(), data_bin, data_root)
}

/// Probe `podman --version` with a short timeout.
pub(crate) async fn probe_version(bin: &Path) -> Option<String> {
    let mut cmd = tokio::process::Command::new(bin);
    cmd.arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let out = tokio::time::timeout(PROBE_TIMEOUT, cmd.output())
        .await
        .ok()?
        .ok()?;
    if !out.status.success() {
        return None;
    }
    parse_podman_version(&String::from_utf8_lossy(&out.stdout))
}

/// Find `podman` on the host, resolving the user's login-shell `PATH` if
/// needed.
pub(crate) async fn resolve_podman(dirs: &PlatformDirs) -> Option<PathBuf> {
    let data_bin = super::bin_dir(dirs);
    if let Some(p) = locate(dirs, None, &data_bin, &dirs.data) {
        return Some(p);
    }
    let user_path = external::resolve_user_path().await;
    locate(dirs, user_path.as_deref(), &data_bin, &dirs.data)
}

/// Handle `Install` for Podman itself.
///
/// If Podman is already installed, returns `Ok(())`. On macOS with Homebrew on
/// the user's `PATH`, installs Podman via `brew install podman`. On Linux,
/// Yerd never elevates silently and returns the package-manager command.
pub(crate) async fn install_podman(
    dirs: &PlatformDirs,
    proxy_env: &ChildEnvPlan,
    progress: Option<&ProgressTx>,
) -> Result<(), ToolError> {
    if let Some(existing) = resolve_podman(dirs).await {
        let ver = probe_version(&existing)
            .await
            .unwrap_or_else(|| "detected".to_owned());
        note(
            progress,
            format!(
                "Podman {ver} is already installed at {}",
                existing.display()
            ),
        );
        return Ok(());
    }
    install_podman_missing(dirs, proxy_env, progress).await
}

#[cfg(target_os = "macos")]
async fn install_podman_missing(
    dirs: &PlatformDirs,
    proxy_env: &ChildEnvPlan,
    progress: Option<&ProgressTx>,
) -> Result<(), ToolError> {
    let data_bin = super::bin_dir(dirs);
    let user_path = external::resolve_user_path().await;
    let brew = user_path
        .as_deref()
        .and_then(|p| external::find_in_path(p, "brew", &data_bin, &dirs.data));
    let Some(brew) = brew else {
        return Err(ToolError::Io(install_hint().to_owned()));
    };
    note(progress, "Running `brew install podman`…");
    run_streaming(
        &brew,
        &["install", "podman"],
        Some(proxy_env),
        PULL_TIMEOUT,
        progress,
    )
    .await
    .map_err(|e| ToolError::Io(format!("brew install podman failed: {e}")))?;
    note(
        progress,
        "Installed Podman. On macOS, run `podman machine init && podman machine start` if no machine is running yet.",
    );
    Ok(())
}

#[cfg(not(target_os = "macos"))]
#[allow(clippy::unused_async)]
async fn install_podman_missing(
    _dirs: &PlatformDirs,
    _proxy_env: &ChildEnvPlan,
    _progress: Option<&ProgressTx>,
) -> Result<(), ToolError> {
    Err(ToolError::Io(install_hint().to_owned()))
}

/// Pull and start a monitoring tool (`prometheus`, `grafana`, or `loki`)
/// through Podman on the shared [`MONITORING_NETWORK`].
pub(crate) async fn install_monitoring(
    tool: Tool,
    dirs: &PlatformDirs,
    proxy_env: &ChildEnvPlan,
    progress: Option<&ProgressTx>,
) -> Result<(), ToolError> {
    let spec = monitoring_spec(tool).ok_or_else(|| ToolError::Unknown(tool.id().to_owned()))?;
    let Some(podman) = resolve_podman(dirs).await else {
        return Err(ToolError::Io(format!(
            "{} requires Podman and is installed through Podman. Install Podman from the Containers section first.",
            tool.display_name()
        )));
    };
    note(
        progress,
        format!(
            "{} requires Podman - using {}",
            tool.display_name(),
            podman.display()
        ),
    );
    ensure_network(&podman, progress).await?;

    note(progress, format!("Pulling {} via Podman…", spec.image));
    let pull = pull_args(spec);
    run_streaming(&podman, &pull, Some(proxy_env), PULL_TIMEOUT, progress)
        .await
        .map_err(|e| ToolError::Download(format!("podman pull {}: {e}", spec.image)))?;

    note(
        progress,
        format!(
            "Starting container {} on http://localhost:{}…",
            spec.container, spec.port
        ),
    );
    let run = run_args(spec);
    let run_refs: Vec<&str> = run.iter().map(String::as_str).collect();
    run_streaming(&podman, &run_refs, None, CONTAINER_TIMEOUT, progress)
        .await
        .map_err(|e| ToolError::Io(format!("podman run {}: {e}", spec.container)))?;

    let dir = tool_dir(dirs, tool);
    std::fs::create_dir_all(&dir).map_err(|e| ToolError::Io(format!("{}: {e}", dir.display())))?;
    let marker = dir.join(VERSION_MARKER);
    std::fs::write(&marker, spec.marker)
        .map_err(|e| ToolError::Io(format!("{}: {e}", marker.display())))?;

    note(
        progress,
        format!(
            "{} is running via Podman at http://localhost:{}",
            tool.display_name(),
            spec.port
        ),
    );
    Ok(())
}

/// Remove a monitoring tool's container (if Podman is present) and its local
/// marker directory.
pub(crate) async fn uninstall_monitoring(tool: Tool, dirs: &PlatformDirs) -> Result<(), ToolError> {
    if let Some(spec) = monitoring_spec(tool) {
        if let Some(podman) = resolve_podman(dirs).await {
            let mut cmd = tokio::process::Command::new(&podman);
            cmd.args(["rm", "-f", spec.container])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true);
            let _ = tokio::time::timeout(CONTAINER_TIMEOUT, cmd.status()).await;
        }
    }
    super::uninstall(dirs, tool)
}

async fn ensure_network(podman: &Path, progress: Option<&ProgressTx>) -> Result<(), ToolError> {
    let mut exists_cmd = tokio::process::Command::new(podman);
    exists_cmd
        .args(["network", "exists", MONITORING_NETWORK])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let already_exists = tokio::time::timeout(PROBE_TIMEOUT, exists_cmd.status())
        .await
        .ok()
        .and_then(Result::ok)
        .is_some_and(|s| s.success());
    if already_exists {
        return Ok(());
    }
    note(
        progress,
        format!("Creating Podman network `{MONITORING_NETWORK}`…"),
    );
    run_streaming(
        podman,
        &["network", "create", MONITORING_NETWORK],
        None,
        CONTAINER_TIMEOUT,
        progress,
    )
    .await
    .map_err(|e| ToolError::Io(format!("podman network create {MONITORING_NETWORK}: {e}")))
}

async fn run_streaming(
    program: &Path,
    args: &[&str],
    proxy_env: Option<&ChildEnvPlan>,
    timeout: Duration,
    progress: Option<&ProgressTx>,
) -> Result<(), String> {
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(plan) = proxy_env {
        crate::network::apply_plan(&mut cmd, plan);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to start {}: {e}", program.display()))?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let out_tx = progress.cloned();
    let err_tx = progress.cloned();
    let out_task = tokio::spawn(drain(stdout, out_tx));
    let err_task = tokio::spawn(drain(stderr, err_tx));

    let status = tokio::time::timeout(timeout, child.wait())
        .await
        .map_err(|_| format!("timed out after {}s", timeout.as_secs()))?
        .map_err(|e| format!("wait failed: {e}"))?;
    let _ = out_task.await;
    let _ = err_task.await;
    if !status.success() {
        return Err(format!("exited with status {status}"));
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn parse_podman_version_cases() {
        let cases = [
            ("podman version 6.2.1\n", Some("6.2.1")),
            ("podman version v5.4.0\n", Some("5.4.0")),
            ("Podman Version 4.9.3", Some("4.9.3")),
            ("not a version string", None),
            ("", None),
        ];
        for (input, want) in cases {
            assert_eq!(
                parse_podman_version(input).as_deref(),
                want,
                "input={input:?}"
            );
        }
    }

    #[test]
    fn monitoring_specs_cover_all_monitoring_tools() {
        let prom = monitoring_spec(Tool::Prometheus).unwrap();
        assert_eq!(prom.port, 9090);
        assert_eq!(prom.container, "yerd-prometheus");
        assert!(prom.image.contains("prometheus"));

        let graf = monitoring_spec(Tool::Grafana).unwrap();
        assert_eq!(graf.port, 3000);
        assert_eq!(graf.container, "yerd-grafana");
        assert!(graf.image.contains("grafana"));

        let loki = monitoring_spec(Tool::Loki).unwrap();
        assert_eq!(loki.port, 3100);
        assert_eq!(loki.container, "yerd-loki");
        assert!(loki.image.contains("loki"));

        assert!(monitoring_spec(Tool::Podman).is_none());
        assert!(monitoring_spec(Tool::Composer).is_none());
    }

    #[test]
    fn run_args_bind_shared_network_and_port() {
        let spec = monitoring_spec(Tool::Grafana).unwrap();
        assert_eq!(
            run_args(spec),
            vec![
                "run",
                "-d",
                "--replace",
                "--name",
                "yerd-grafana",
                "--network",
                "yerd-monitoring",
                "-p",
                "3000:3000",
                "docker.io/grafana/grafana:latest",
            ]
        );
    }

    #[test]
    fn apply_detection_marks_podman_installed() {
        let mut tools = vec![
            ToolStatus {
                id: "podman".to_owned(),
                display_name: "Podman".to_owned(),
                installed: false,
                version: None,
                binaries: vec!["podman".to_owned()],
                external: false,
                external_path: None,
                update_available: None,
                components: Vec::new(),
                external_version: None,
                web_tool: None,
                default_toolchain: None,
            },
            ToolStatus {
                id: "composer".to_owned(),
                display_name: "Composer".to_owned(),
                installed: false,
                version: None,
                binaries: vec!["composer".to_owned()],
                external: false,
                external_path: None,
                update_available: None,
                components: Vec::new(),
                external_version: None,
                web_tool: None,
                default_toolchain: None,
            },
        ];
        apply_detection(
            &mut tools,
            Some(Path::new("/usr/bin/podman")),
            Some("6.2.1"),
        );
        let podman = tools.first().unwrap();
        let composer = tools.get(1).unwrap();
        assert!(podman.installed);
        assert_eq!(podman.version.as_deref(), Some("6.2.1"));
        assert_eq!(podman.external_path.as_deref(), Some("/usr/bin/podman"));
        assert!(!composer.installed);
    }
}
