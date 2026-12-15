//! Handling of the host's Wayland socket, which is bind-mounted into every
//! Litterbox.
//!
//! The name of the compositor's socket is not stable across sessions (e.g.
//! `wayland-0` before a re-login and `wayland-1` after), but the bind mount is
//! baked into a container when it is created. The helpers in this module build
//! the mount for a new container and decide whether an existing container has
//! to be re-created because the socket it refers to is no longer the right one.
//!
//! Everything here is a pure function of its inputs (the environment is only
//! read by [`WaylandSocket::from_env`]) so that it can be unit tested.

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
};

/// Names inside the container's runtime directory that are used for other
/// purposes and must therefore not be shadowed by the Wayland socket.
const RESERVED_NAMES: &[&str] = &["ssh-agent.sock"];

/// The host's Wayland socket and the name it is given inside the container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaylandSocket {
    /// Absolute path of the socket on the host.
    pub host_path: PathBuf,
    /// File name of the socket inside the container's runtime directory. This is
    /// also the value of `WAYLAND_DISPLAY` inside the container.
    pub name: String,
}

impl WaylandSocket {
    /// Resolve the socket for the given `WAYLAND_DISPLAY` value.
    ///
    /// Like libwayland, a relative value names a socket inside the host's
    /// runtime directory while an absolute value is the path of the socket.
    pub fn resolve(host_rt_dir: Option<&Path>, display: &str) -> Result<Self> {
        if display.is_empty() {
            bail!("WAYLAND_DISPLAY is empty");
        }

        let host_path = if Path::new(display).is_absolute() {
            PathBuf::from(display)
        } else {
            let rt_dir = host_rt_dir.context(
                "XDG_RUNTIME_DIR is not defined, so the Wayland socket can not be located",
            )?;
            rt_dir.join(display)
        };

        let name = host_path
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::to_owned)
            .with_context(|| {
                format!(
                    "WAYLAND_DISPLAY '{display}' does not refer to a socket file with a valid name"
                )
            })?;

        // `:` separates the fields of a `--volume` argument.
        if host_path.to_string_lossy().contains(':') {
            bail!(
                "The Wayland socket path '{}' contains a ':' which can not be mounted into a Litterbox",
                host_path.display()
            );
        }

        if RESERVED_NAMES.contains(&name.as_str()) {
            bail!("'{name}' is not a valid Wayland socket name for a Litterbox");
        }

        Ok(Self { host_path, name })
    }

    /// The socket of the current session, or `None` if the session does not
    /// have a Wayland display (e.g. when connected over SSH).
    pub fn from_env() -> Result<Option<Self>> {
        let display = match std::env::var("WAYLAND_DISPLAY") {
            Ok(display) if !display.is_empty() => display,
            Ok(_) | Err(std::env::VarError::NotPresent) => return Ok(None),
            Err(e) => return Err(e).context("WAYLAND_DISPLAY is not valid unicode"),
        };

        let rt_dir = shared::env::xdg_runtime_dir().ok();
        Self::resolve(rt_dir.as_deref(), &display).map(Some)
    }

    /// Where the socket lives inside the container.
    pub fn container_path(&self, container_rt_dir: &Path) -> PathBuf {
        container_rt_dir.join(&self.name)
    }

    /// The `--volume` argument that mounts the socket into the container.
    pub fn volume_arg(&self, container_rt_dir: &Path) -> OsString {
        let mut arg = self.host_path.clone().into_os_string();
        arg.push(":");
        arg.push(self.container_path(container_rt_dir));
        arg
    }

    /// The `--env` argument that points clients inside the container at the
    /// socket.
    pub fn env_arg(&self) -> String {
        format!("WAYLAND_DISPLAY={}", self.name)
    }
}

// The subset of `podman inspect` output that is needed to find out which
// Wayland socket a container was created with.
#[derive(Deserialize)]
struct InspectedContainer {
    #[serde(rename = "Config", default)]
    config: Option<InspectedConfig>,

    #[serde(rename = "Mounts", default)]
    mounts: Option<Vec<InspectedMount>>,
}

#[derive(Deserialize)]
struct InspectedConfig {
    #[serde(rename = "Env", default)]
    env: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct InspectedMount {
    #[serde(rename = "Source", default)]
    source: String,

    #[serde(rename = "Destination", default)]
    destination: String,
}

/// Find the host path of the Wayland socket that a container was created with
/// in the JSON printed by `podman inspect`.
///
/// This looks at what podman will actually mount instead of relying on any
/// metadata, so it also works for containers that were created by versions of
/// Litterbox that did not record anything about the socket. `None` is returned
/// if the container does not have a Wayland socket mount.
pub fn recorded_socket(inspect_json: &str, container_rt_dir: &Path) -> Result<Option<PathBuf>> {
    let containers: Vec<InspectedContainer> =
        serde_json::from_str(inspect_json).context("Failed to parse 'podman inspect' output")?;

    let Some(container) = containers.into_iter().next() else {
        return Ok(None);
    };

    // The last definition wins, like it does when the container starts.
    let display = container
        .config
        .and_then(|config| config.env)
        .unwrap_or_default()
        .iter()
        .rev()
        .find_map(|var| var.strip_prefix("WAYLAND_DISPLAY=").map(str::to_owned));

    let Some(display) = display else {
        return Ok(None);
    };

    let destination = container_rt_dir.join(display);

    Ok(container
        .mounts
        .unwrap_or_default()
        .into_iter()
        .find(|mount| Path::new(&mount.destination) == destination)
        .map(|mount| PathBuf::from(mount.source)))
}

/// What to do about the Wayland socket of an existing container when it is
/// entered.
#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    /// The container is fine as it is.
    Nothing,
    /// The container has to be re-created for the current socket.
    Recreate,
    /// The container is running with a socket that is no longer the current
    /// one. It can not be changed while it is running.
    WarnRunning,
    /// The socket that the container would use does not exist, so it can not
    /// be started.
    MissingSocket(PathBuf),
}

/// Decide what to do about the Wayland socket of a container.
///
/// * `recorded` is the socket that the container was created with, if any.
/// * `current` is the socket of the current session, if there is one.
/// * `exists` tells whether a socket is present on the host.
pub fn decide(
    recorded: Option<&Path>,
    current: Option<&Path>,
    running: bool,
    exists: impl Fn(&Path) -> bool,
) -> Action {
    // A container without a Wayland mount has nothing to go stale.
    let Some(recorded) = recorded else {
        return Action::Nothing;
    };

    if running {
        // Whatever is running keeps working until it is stopped, just like when
        // the settings change.
        return match current {
            Some(current) if current != recorded => Action::WarnRunning,
            _ => Action::Nothing,
        };
    }

    match current {
        Some(current) if current != recorded => {
            if exists(current) {
                Action::Recreate
            } else {
                Action::MissingSocket(current.to_owned())
            }
        }
        // Either the session is the one the container was created for or there
        // is no Wayland session. Only the existing mount can be used.
        _ => {
            if exists(recorded) {
                Action::Nothing
            } else {
                Action::MissingSocket(recorded.to_owned())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const HOST_RT: &str = "/run/user/1000";

    fn host_rt() -> Option<&'static Path> {
        Some(Path::new(HOST_RT))
    }

    fn socket(display: &str) -> WaylandSocket {
        WaylandSocket::resolve(host_rt(), display).expect("display should be valid")
    }

    #[test]
    fn resolves_relative_display_inside_runtime_dir() {
        let socket = socket("wayland-1");
        assert_eq!(socket.host_path, Path::new("/run/user/1000/wayland-1"));
        assert_eq!(socket.name, "wayland-1");
    }

    #[test]
    fn resolves_absolute_display_to_its_own_path() {
        let socket = WaylandSocket::resolve(host_rt(), "/tmp/custom/compositor-0").unwrap();
        assert_eq!(socket.host_path, Path::new("/tmp/custom/compositor-0"));
        assert_eq!(socket.name, "compositor-0");
    }

    #[test]
    fn absolute_display_does_not_need_a_runtime_dir() {
        let socket = WaylandSocket::resolve(None, "/tmp/wayland-9").unwrap();
        assert_eq!(socket.host_path, Path::new("/tmp/wayland-9"));
    }

    #[test]
    fn relative_display_needs_a_runtime_dir() {
        let err = WaylandSocket::resolve(None, "wayland-0").unwrap_err();
        assert!(err.to_string().contains("XDG_RUNTIME_DIR"));
    }

    #[test]
    fn rejects_empty_display() {
        assert!(WaylandSocket::resolve(host_rt(), "").is_err());
    }

    #[test]
    fn rejects_display_without_a_file_name() {
        assert!(WaylandSocket::resolve(host_rt(), "..").is_err());
        assert!(WaylandSocket::resolve(host_rt(), "/").is_err());
    }

    #[test]
    fn rejects_paths_that_would_corrupt_the_volume_argument() {
        assert!(WaylandSocket::resolve(host_rt(), "way:land").is_err());
        assert!(WaylandSocket::resolve(host_rt(), "/tmp/a:b/wayland-0").is_err());
        assert!(WaylandSocket::resolve(Some(Path::new("/run/us:er")), "wayland-0").is_err());
    }

    #[test]
    fn rejects_names_that_would_shadow_other_mounts() {
        assert!(WaylandSocket::resolve(host_rt(), "ssh-agent.sock").is_err());
    }

    #[test]
    fn tolerates_a_trailing_slash_in_the_runtime_dir() {
        let socket =
            WaylandSocket::resolve(Some(Path::new("/run/user/1000/")), "wayland-0").unwrap();
        assert_eq!(socket.host_path, Path::new("/run/user/1000/wayland-0"));
    }

    #[test]
    fn builds_volume_and_env_arguments() {
        let socket = socket("wayland-1");
        let container_rt = Path::new("/run/user/4242");

        assert_eq!(
            socket.volume_arg(container_rt),
            OsString::from("/run/user/1000/wayland-1:/run/user/4242/wayland-1")
        );
        assert_eq!(socket.env_arg(), "WAYLAND_DISPLAY=wayland-1");
        assert_eq!(
            socket.container_path(container_rt),
            Path::new("/run/user/4242/wayland-1")
        );
    }

    #[test]
    fn absolute_display_is_mounted_by_name_inside_the_container() {
        let socket = WaylandSocket::resolve(host_rt(), "/tmp/custom/compositor-0").unwrap();

        assert_eq!(
            socket.volume_arg(Path::new("/run/user/1000")),
            OsString::from("/tmp/custom/compositor-0:/run/user/1000/compositor-0")
        );
        assert_eq!(socket.env_arg(), "WAYLAND_DISPLAY=compositor-0");
    }

    fn inspect(env: &[&str], mounts: &[(&str, &str)]) -> String {
        json!([{
            "Id": "abc",
            "Config": { "Env": env },
            "Mounts": mounts
                .iter()
                .map(|(source, destination)| json!({
                    "Type": "bind",
                    "Source": source,
                    "Destination": destination,
                }))
                .collect::<Vec<_>>(),
        }])
        .to_string()
    }

    #[test]
    fn finds_the_recorded_socket() {
        let json = inspect(
            &["PATH=/usr/bin", "WAYLAND_DISPLAY=wayland-0"],
            &[
                ("/home/me/lock", "/session.lock"),
                ("/run/user/1000/wayland-0", "/run/user/1000/wayland-0"),
            ],
        );

        assert_eq!(
            recorded_socket(&json, Path::new("/run/user/1000")).unwrap(),
            Some(PathBuf::from("/run/user/1000/wayland-0"))
        );
    }

    #[test]
    fn finds_the_recorded_socket_of_an_absolute_display() {
        let json = inspect(
            &["WAYLAND_DISPLAY=compositor-0"],
            &[("/tmp/custom/compositor-0", "/run/user/1000/compositor-0")],
        );

        assert_eq!(
            recorded_socket(&json, Path::new("/run/user/1000")).unwrap(),
            Some(PathBuf::from("/tmp/custom/compositor-0"))
        );
    }

    #[test]
    fn last_display_definition_wins() {
        let json = inspect(
            &["WAYLAND_DISPLAY=wayland-0", "WAYLAND_DISPLAY=wayland-3"],
            &[
                ("/run/user/1000/wayland-0", "/run/user/1000/wayland-0"),
                ("/run/user/1000/wayland-3", "/run/user/1000/wayland-3"),
            ],
        );

        assert_eq!(
            recorded_socket(&json, Path::new("/run/user/1000")).unwrap(),
            Some(PathBuf::from("/run/user/1000/wayland-3"))
        );
    }

    #[test]
    fn container_without_wayland_has_no_recorded_socket() {
        let no_env = inspect(&["PATH=/usr/bin"], &[("/a", "/b")]);
        let no_mount = inspect(&["WAYLAND_DISPLAY=wayland-0"], &[("/a", "/b")]);

        let rt = Path::new("/run/user/1000");
        assert_eq!(recorded_socket(&no_env, rt).unwrap(), None);
        assert_eq!(recorded_socket(&no_mount, rt).unwrap(), None);
    }

    #[test]
    fn tolerates_missing_or_null_fields() {
        let rt = Path::new("/run/user/1000");

        assert_eq!(recorded_socket("[]", rt).unwrap(), None);
        assert_eq!(recorded_socket("[{}]", rt).unwrap(), None);
        assert_eq!(
            recorded_socket(r#"[{"Config":{"Env":null},"Mounts":null}]"#, rt).unwrap(),
            None
        );
        assert_eq!(
            recorded_socket(r#"[{"Config":null,"Mounts":null}]"#, rt).unwrap(),
            None
        );
    }

    #[test]
    fn rejects_malformed_inspect_output() {
        let rt = Path::new("/run/user/1000");

        assert!(recorded_socket("", rt).is_err());
        assert!(recorded_socket("not json", rt).is_err());
    }

    fn p(path: &str) -> &Path {
        Path::new(path)
    }

    const OLD: &str = "/run/user/1000/wayland-0";
    const NEW: &str = "/run/user/1000/wayland-1";

    #[test]
    fn nothing_to_do_without_a_recorded_socket() {
        for running in [false, true] {
            assert_eq!(
                decide(None, Some(p(NEW)), running, |_| false),
                Action::Nothing
            );
            assert_eq!(decide(None, None, running, |_| false), Action::Nothing);
        }
    }

    #[test]
    fn nothing_to_do_when_the_socket_is_unchanged() {
        assert_eq!(
            decide(Some(p(OLD)), Some(p(OLD)), false, |_| true),
            Action::Nothing
        );
    }

    #[test]
    fn recreates_when_the_session_uses_a_different_socket() {
        assert_eq!(
            decide(Some(p(OLD)), Some(p(NEW)), false, |path| path == p(NEW)),
            Action::Recreate
        );
    }

    #[test]
    fn recreates_even_if_the_old_socket_still_exists() {
        // e.g. two compositors are running; the session's one wins.
        assert_eq!(
            decide(Some(p(OLD)), Some(p(NEW)), false, |_| true),
            Action::Recreate
        );
    }

    #[test]
    fn does_not_recreate_for_a_socket_that_does_not_exist() {
        assert_eq!(
            decide(Some(p(OLD)), Some(p(NEW)), false, |_| false),
            Action::MissingSocket(PathBuf::from(NEW))
        );
    }

    #[test]
    fn reports_a_missing_socket_when_the_session_has_not_changed() {
        assert_eq!(
            decide(Some(p(OLD)), Some(p(OLD)), false, |_| false),
            Action::MissingSocket(PathBuf::from(OLD))
        );
    }

    #[test]
    fn without_a_session_the_existing_mount_is_used_if_it_is_there() {
        assert_eq!(
            decide(Some(p(OLD)), None, false, |path| path == p(OLD)),
            Action::Nothing
        );
    }

    #[test]
    fn without_a_session_a_missing_socket_is_reported() {
        assert_eq!(
            decide(Some(p(OLD)), None, false, |_| false),
            Action::MissingSocket(PathBuf::from(OLD))
        );
    }

    #[test]
    fn never_recreates_a_running_container() {
        assert_eq!(
            decide(Some(p(OLD)), Some(p(NEW)), true, |_| true),
            Action::WarnRunning
        );
        assert_eq!(
            decide(Some(p(OLD)), Some(p(OLD)), true, |_| false),
            Action::Nothing
        );
        assert_eq!(decide(Some(p(OLD)), None, true, |_| false), Action::Nothing);
    }
}
