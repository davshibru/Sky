//! Explicit WSL transport for the existing Docker OCI lifecycle.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

// Static shell source: the operator's distribution and Docker arguments are
// always separate argv values. Never interpolate either into this program.
const PROBE: &str = r#"set -eu
test -f /usr/bin/docker && test -x /usr/bin/docker || exit 71
test -S /var/run/docker.sock || exit 72
owner=$(/usr/bin/stat -Lc '%u' /var/run/docker.sock)
mode=$(/usr/bin/stat -Lc '%a' /var/run/docker.sock)
uid=$(/usr/bin/id -u)
case "$owner:$uid:$mode" in *[!0-9:]*) exit 73;; esac
test "$owner" = 0 || test "$owner" = "$uid" || exit 73
test $((0$mode & 2)) -eq 0 || exit 73
test ! -e /nonexistent && test ! -L /nonexistent || exit 74
exec /usr/bin/docker --host unix:///var/run/docker.sock "$@"
"#;

pub(super) fn valid_distribution(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 256
        && !name.starts_with('-')
        && !name.chars().any(char::is_control)
}

pub(super) fn probe_command(
    binary: &std::path::Path,
    distro: &str,
    docker_args: &[&str],
) -> Result<Command, String> {
    docker_command(binary, distro, docker_args, None)
}

pub(super) fn docker_command(
    binary: &Path,
    distro: &str,
    docker_args: &[&str],
    buildx_config: Option<&str>,
) -> Result<Command, String> {
    if !valid_distribution(distro) {
        return Err("Invalid WSL distribution name".into());
    }
    let mut cmd = Command::new(binary);
    cmd.env_clear();
    if let Some(root) = std::env::var_os("SystemRoot") {
        cmd.env("SystemRoot", root);
    }
    cmd.args([
        "--distribution",
        distro,
        "--exec",
        "/usr/bin/env",
        "-i",
        "HOME=/nonexistent",
        "DOCKER_CONFIG=/nonexistent/.docker",
    ]);
    if let Some(config) = buildx_config {
        cmd.arg(format!("BUILDX_CONFIG={config}"));
    }
    cmd.args([
        "PATH=/usr/bin:/bin",
        "LANG=C.UTF-8",
        "/bin/sh",
        "-c",
        PROBE,
        "sky-wsl",
    ]);
    cmd.args(docker_args);
    Ok(cmd)
}

/// Convert a Windows path in the selected distribution without shell parsing.
pub fn linux_path(distro: &str, path: &Path) -> Result<String, String> {
    if !valid_distribution(distro) || !path.is_absolute() {
        return Err("Invalid WSL distribution or path".into());
    }
    let binary = binary()?;
    let mut command = Command::new(binary);
    command.env_clear();
    if let Some(root) = std::env::var_os("SystemRoot") {
        command.env("SystemRoot", root);
    }
    command.args(["--distribution", distro, "--exec", "/usr/bin/wslpath", "-u"]);
    command.arg(path);
    let result = super::run_capture(
        command,
        &[],
        Instant::now() + Duration::from_secs(20),
        &AtomicBool::new(false),
    )?;
    if !result.status.success() {
        return Err("Cannot convert Windows path in the selected WSL distribution".into());
    }
    let text = std::str::from_utf8(&result.out).map_err(|_| "Invalid WSL path output")?;
    let text = text.strip_suffix('\n').ok_or("Invalid WSL path output")?;
    if !text.starts_with('/') || text.chars().any(char::is_control) {
        return Err("Invalid WSL path output".into());
    }
    Ok(text.to_owned())
}

/// Check the directory is accessible to the selected WSL user.
pub fn check_directory(distro: &str, path: &str, writable: bool) -> Result<(), String> {
    if !valid_distribution(distro) || !path.starts_with('/') || path.chars().any(char::is_control) {
        return Err("Invalid WSL directory".into());
    }
    let mut command = Command::new(binary()?);
    command.env_clear();
    if let Some(root) = std::env::var_os("SystemRoot") {
        command.env("SystemRoot", root);
    }
    let script = if writable {
        "test -d \"$1\" && test -r \"$1\" && test -w \"$1\" && test -x \"$1\""
    } else {
        "test -d \"$1\" && test -r \"$1\" && test -x \"$1\""
    };
    command.args([
        "--distribution",
        distro,
        "--exec",
        "/bin/sh",
        "-c",
        script,
        "sky-wsl-path",
        path,
    ]);
    let result = super::run_capture(
        command,
        &[],
        Instant::now() + Duration::from_secs(20),
        &AtomicBool::new(false),
    )?;
    if !result.status.success() {
        return Err("Directory is not accessible in the selected WSL distribution".into());
    }
    Ok(())
}

pub fn binary() -> Result<PathBuf, String> {
    let root = std::env::var_os("SystemRoot").ok_or("SystemRoot is unavailable")?;
    let binary = PathBuf::from(root).join("System32").join("wsl.exe");
    binary
        .canonicalize()
        .map_err(|_| "WSL executable is unavailable".into())
}

/// Check the selected distribution and Linux CLI without contacting Docker.
pub fn check_cli(distro: &str) -> Result<(), String> {
    if !valid_distribution(distro) {
        return Err("Invalid WSL distribution name".into());
    }
    let mut cmd = Command::new(binary()?);
    cmd.env_clear();
    if let Some(root) = std::env::var_os("SystemRoot") {
        cmd.env("SystemRoot", root);
    }
    cmd.args([
        "--distribution",
        distro,
        "--exec",
        "/bin/sh",
        "-c",
        "test -f /usr/bin/docker && test -x /usr/bin/docker || exit 71",
    ]);
    let result = super::run_capture(
        cmd,
        &[],
        Instant::now() + Duration::from_secs(20),
        &AtomicBool::new(false),
    )?;
    check_cli_status(result.status.code())
}

fn check_cli_status(code: Option<i32>) -> Result<(), String> {
    match code {
        Some(0) => Ok(()),
        Some(71) => Err("Docker CLI not found in the selected WSL distribution".into()),
        _ => Err("WSL distribution is unavailable or cannot be started".into()),
    }
}

/// Verify a fixed local Docker endpoint without creating or modifying resources.
pub fn probe(distro: &str) -> Result<String, String> {
    let binary = binary()?;
    let result = super::run_capture(
        probe_command(
            &binary,
            distro,
            &["version", "--format", "{{.Server.Version}}"],
        )?,
        &[],
        Instant::now() + Duration::from_secs(20),
        &AtomicBool::new(false),
    )?;
    if !result.status.success() {
        if result.status.code() == Some(71) {
            return Err("Docker CLI not found in the selected WSL distribution".into());
        }
        if result.status.code() == Some(-1) || result.status.code().is_none() {
            return Err("WSL distribution is unavailable or cannot be started".into());
        }
        return Err(format!(
            "WSL Docker probe failed (exit {:?}): {}",
            result.status.code(),
            String::from_utf8_lossy(&result.err)
                .chars()
                .take(1000)
                .collect::<String>()
        ));
    }
    let version = std::str::from_utf8(&result.out)
        .map_err(|_| "Invalid Docker version output")?
        .trim();
    if version.is_empty() || version.len() > 128 || version.chars().any(char::is_control) {
        return Err("Invalid Docker version output".into());
    }
    Ok(version.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distro_is_a_separate_argument_and_environment_is_cleared() {
        let cmd = probe_command(
            std::path::Path::new("wsl.exe"),
            "Ubuntu Test; echo unsafe",
            &["version", "$(unsafe)"],
        )
        .unwrap();
        let args: Vec<_> = cmd
            .get_args()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            &args[..3],
            ["--distribution", "Ubuntu Test; echo unsafe", "--exec"]
        );
        assert!(args.contains(&"-i".to_string()));
        assert!(args.contains(&PROBE.to_string()));
        assert!(!PROBE.contains("Ubuntu Test"));
        assert_eq!(&args[args.len() - 2..], ["version", "$(unsafe)"]);
    }

    #[test]
    fn rejects_invalid_distro_names() {
        for name in ["", "-x", "line\nbreak", "nul\0byte"] {
            assert!(probe_command(std::path::Path::new("wsl.exe"), name, &[]).is_err());
        }
    }

    #[test]
    fn cli_diagnostic_distinguishes_missing_cli_from_unavailable_wsl() {
        assert!(check_cli_status(Some(0)).is_ok());
        assert!(
            check_cli_status(Some(71))
                .unwrap_err()
                .contains("Docker CLI not found")
        );
        assert!(
            check_cli_status(Some(-1))
                .unwrap_err()
                .contains("WSL distribution")
        );
    }

    #[test]
    fn buildx_config_is_confined_to_build_command_arguments() {
        let binary = Path::new("wsl.exe");
        let normal = probe_command(binary, "Ubuntu", &["version"]).unwrap();
        let build = docker_command(binary, "Ubuntu", &["build"], Some("/tmp/a space&x")).unwrap();
        let normal_args: Vec<_> = normal
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let build_args: Vec<_> = build
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(
            !normal_args
                .iter()
                .any(|arg| arg.starts_with("BUILDX_CONFIG="))
        );
        assert!(build_args.contains(&"BUILDX_CONFIG=/tmp/a space&x".to_string()));
        assert!(build_args.contains(&"DOCKER_CONFIG=/nonexistent/.docker".to_string()));
    }

    #[test]
    #[ignore = "requires WSL and an explicitly selected running distribution"]
    fn unavailable_distribution_and_directory_are_reported() {
        assert!(
            check_cli("NoSuchDistro-Sky-Test-7f1d8458")
                .unwrap_err()
                .contains("WSL distribution")
        );
        let distro = std::env::var("SKY_TEST_WSL_DISTRO").unwrap();
        assert!(check_directory(&distro, "/sky-no-such-dir-7f1d8458", true).is_err());
    }

    #[test]
    fn wsl_profile_rejects_other_endpoints_and_binaries() {
        let exe = std::env::current_exe().unwrap();
        let profile = super::super::object(vec![
            ("engine", crate::json::JsonValue::String("docker".into())),
            (
                "binary",
                crate::json::JsonValue::String(exe.to_string_lossy().into_owned()),
            ),
            (
                "endpoint",
                crate::json::JsonValue::String("tcp://127.0.0.1:2375".into()),
            ),
            ("transport", crate::json::JsonValue::String("wsl".into())),
            (
                "wsl_distro",
                crate::json::JsonValue::String("Ubuntu".into()),
            ),
        ]);
        assert!(super::super::Engine::load(&profile).is_err());
        let mut changed = profile;
        super::super::set_field(
            &mut changed,
            "endpoint",
            crate::json::JsonValue::String("unix:///var/run/docker.sock".into()),
        );
        assert!(super::super::Engine::load(&changed).is_err());
        super::super::set_field(
            &mut changed,
            "endpoint",
            crate::json::JsonValue::String("npipe:////./pipe/dockerDesktopLinuxEngine".into()),
        );
        super::super::set_field(
            &mut changed,
            "transport",
            crate::json::JsonValue::String("legacy-extra-field".into()),
        );
        assert!(super::super::Engine::load(&changed).is_ok());
    }

    #[test]
    #[ignore = "requires an explicitly selected running WSL distribution and Docker"]
    fn live_read_only_probe() {
        let distro = std::env::var("SKY_TEST_WSL_DISTRO").expect("select WSL distribution");
        assert!(!probe(&distro).unwrap().is_empty());
    }

    #[test]
    #[ignore = "requires an explicitly selected running WSL distribution and Docker"]
    fn live_docker_arguments_are_not_interpreted_by_shell() {
        let distro = std::env::var("SKY_TEST_WSL_DISTRO").expect("select WSL distribution");
        let binary = PathBuf::from(std::env::var_os("SystemRoot").unwrap())
            .join("System32")
            .join("wsl.exe");
        let literal = "text;$(echo unsafe) spaced";
        let command = probe_command(&binary, &distro, &["version", "--format", literal]).unwrap();
        let result = super::super::run_capture(
            command,
            &[],
            Instant::now() + Duration::from_secs(20),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(result.status.success());
        assert_eq!(std::str::from_utf8(&result.out).unwrap().trim(), literal);
    }
}
