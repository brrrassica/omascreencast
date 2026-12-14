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
    vec![
        identity(paths),
        ports(bind),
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
    let checks = checks(paths, bind);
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

fn ports(bind: Ipv4Addr) -> DoctorCheck {
    let specs = gamestream_ports(
        gs_proto::DEFAULT_HTTPS_PORT,
        gs_proto::DEFAULT_HTTP_PORT,
        gs_proto::DEFAULT_RTSP_PORT,
        gs_proto::DEFAULT_CONTROL_PORT,
        gs_proto::DEFAULT_VIDEO_PORT,
    );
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
    let ok = std::process::Command::new("hyprctl")
        .arg("version")
        .output()
        .is_ok_and(|output| output.status.success());
    check(
        "hyprland",
        ok,
        if ok {
            String::from("hyprctl available")
        } else {
            String::from("hyprctl not found")
        },
    )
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
}
