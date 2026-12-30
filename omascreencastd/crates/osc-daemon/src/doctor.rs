//! Host prerequisite checks (M4-T5/M6-T6).
//!
//! One implementation serves both the `omascreencastd doctor` CLI and the
//! panel's doctor request over IPC: if they disagreed, the panel would show a
//! green check the daemon does not actually satisfy.
//!
//! Every check is a cheap probe, never a mutation. In particular the identity
//! check reports whether the certificate exists; it does not generate one.

use std::net::Ipv4Addr;

use gs_crypto::IdentityPaths;
use gs_proto::ipc::DoctorCheck;

use crate::ports::{check_ports, gamestream_ports};

/// Run every check against `paths` and the address the host binds.
#[must_use]
pub fn checks(paths: &IdentityPaths, bind: Ipv4Addr) -> Vec<DoctorCheck> {
    checks_with(paths, bind, false)
}

/// Run every check from inside the serving daemon.
///
/// The port preflight binds each GameStream port to see if it is free, which
/// from inside the daemon only ever finds its own listeners: every port would
/// be reported "already in use". When the daemon is asked, it already holds
/// them (it exits at startup if it cannot), so the ports check reports that
/// instead of a false conflict.
#[must_use]
pub fn checks_serving(paths: &IdentityPaths, bind: Ipv4Addr) -> Vec<DoctorCheck> {
    checks_with(paths, bind, true)
}

fn checks_with(paths: &IdentityPaths, bind: Ipv4Addr, serving: bool) -> Vec<DoctorCheck> {
    vec![
        identity(paths),
        ports(bind, serving),
        vaapi(),
        ffmpeg(),
        mdns(),
        wayland(),
        hyprland(),
        data_directory(paths),
    ]
}

/// Run the checks and report whether every one passed.
#[must_use]
pub fn report(paths: &IdentityPaths, bind: Ipv4Addr) -> (bool, Vec<DoctorCheck>) {
    report_of(checks(paths, bind))
}

/// Run the checks from inside the serving daemon (see [`checks_serving`]).
#[must_use]
pub fn report_serving(paths: &IdentityPaths, bind: Ipv4Addr) -> (bool, Vec<DoctorCheck>) {
    report_of(checks_serving(paths, bind))
}

fn report_of(checks: Vec<DoctorCheck>) -> (bool, Vec<DoctorCheck>) {
    let ok = checks.iter().all(|check| check.ok);
    (ok, checks)
}

fn check(name: &str, ok: bool, detail: impl Into<String>) -> DoctorCheck {
    DoctorCheck {
        name: name.to_owned(),
        ok,
        detail: detail.into(),
    }
}

fn identity(paths: &IdentityPaths) -> DoctorCheck {
    let present = paths.cert.exists() && paths.key.exists();
    check(
        "identity",
        present,
        if present {
            paths.cert.display().to_string()
        } else {
            String::from("not created yet; `serve` generates it on first run")
        },
    )
}

fn ports(bind: Ipv4Addr, serving: bool) -> DoctorCheck {
    let specs = gamestream_ports(
        gs_proto::DEFAULT_HTTPS_PORT,
        gs_proto::DEFAULT_HTTP_PORT,
        gs_proto::DEFAULT_RTSP_PORT,
        gs_proto::DEFAULT_CONTROL_PORT,
    );
    if serving {
        let held = specs
            .iter()
            .map(|spec| format!("{} {}", spec.transport.as_str(), spec.port))
            .collect::<Vec<_>>()
            .join(", ");
        return check(
            "ports",
            true,
            format!("this daemon is listening on {bind} ({held})"),
        );
    }
    let conflicts = check_ports(bind, &specs);
    if conflicts.is_empty() {
        check(
            "ports",
            true,
            format!("all GameStream ports free on {bind}"),
        )
    } else {
        check(
            "ports",
            false,
            conflicts
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; "),
        )
    }
}

fn vaapi() -> DoctorCheck {
    let device = gs_encode::default_vaapi_device();
    check("vaapi", device.exists(), device.display().to_string())
}

fn ffmpeg() -> DoctorCheck {
    let ok = std::process::Command::new("ffmpeg")
        .arg("-version")
        .output()
        .is_ok_and(|output| output.status.success());
    check("ffmpeg", ok, if ok { "on PATH" } else { "not found" })
}

fn mdns() -> DoctorCheck {
    match gs_mdns::probe() {
        Ok(()) => check("mdns", true, "responder available"),
        Err(error) => check("mdns", false, error.to_string()),
    }
}

fn wayland() -> DoctorCheck {
    let display = std::env::var("WAYLAND_DISPLAY").ok();
    check(
        "wayland",
        display.is_some(),
        display.unwrap_or_else(|| String::from("WAYLAND_DISPLAY unset")),
    )
}

fn hyprland() -> DoctorCheck {
    // `hyprctl` being installed and a compositor being reachable are
    // different failures: under a plain SSH login the binary exists but
    // HYPRLAND_INSTANCE_SIGNATURE is unset. Report the command's own reason.
    match std::process::Command::new("hyprctl")
        .arg("version")
        .output()
    {
        Ok(output) if output.status.success() => {
            check("hyprland", true, String::from("hyprctl available"))
        }
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let reason = stderr
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .map_or_else(
                    || String::from("hyprctl failed; is this a Hyprland session?"),
                    str::to_owned,
                );
            check("hyprland", false, reason)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            check("hyprland", false, String::from("hyprctl not found"))
        }
        Err(error) => check("hyprland", false, format!("hyprctl could not run: {error}")),
    }
}

fn data_directory(paths: &IdentityPaths) -> DoctorCheck {
    let ok = std::fs::create_dir_all(&paths.dir).is_ok();
    check("data directory", ok, paths.dir.display().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn paths(dir: &TempDir) -> IdentityPaths {
        gs_crypto::paths_under(dir.path())
    }

    #[test]
    fn a_missing_identity_is_reported_without_creating_it() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(&dir);
        let check = identity(&paths);
        assert!(!check.ok);
        assert!(
            !paths.cert.exists(),
            "doctor must not generate the identity"
        );
    }

    #[test]
    fn the_data_directory_check_creates_only_the_directory() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(&dir);
        assert!(data_directory(&paths).ok);
        assert!(paths.dir.is_dir());
    }

    #[test]
    fn the_report_is_the_conjunction_of_the_checks() {
        let dir = tempfile::tempdir().unwrap();
        let (ok, checks) = report(&paths(&dir), Ipv4Addr::LOCALHOST);
        assert_eq!(ok, checks.iter().all(|check| check.ok));
        assert_eq!(checks.len(), 8);
    }

    #[test]
    fn a_serving_daemon_does_not_report_its_own_ports_as_conflicts() {
        let check = ports(Ipv4Addr::LOCALHOST, true);
        assert!(check.ok, "the serving ports check must not self-conflict");
        assert!(
            check
                .detail
                .contains(&gs_proto::DEFAULT_HTTPS_PORT.to_string())
        );
    }
}
