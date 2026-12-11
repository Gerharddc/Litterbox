use anyhow::{Context, Result, anyhow};
use inquire::{Confirm, Text};
use inquire_derive::Selectable;
use log::debug;
use serde::{Deserialize, Serialize};
use std::{fmt::Display, path::Path};

use crate::files::{pipewire_socket_path, read_file, settings_path, write_file};

#[derive(Debug, Copy, Clone, Selectable, Serialize, Deserialize, PartialEq)]
pub enum NetworkMode {
    Pasta,
    PastaHostToContainer,
    PastaContainerToHost,
    PastaBidirectional,
    Host,
}

impl NetworkMode {
    fn name(&self) -> &'static str {
        match self {
            NetworkMode::Pasta => "Pasta (isolated user-mode networking stack)",
            NetworkMode::PastaHostToContainer => {
                "Pasta with automatic port forwarding (host to container)"
            }
            NetworkMode::PastaContainerToHost => {
                "Pasta with automatic port forwarding (container to host)"
            }
            NetworkMode::PastaBidirectional => {
                "Pasta with automatic port forwarding (bidirectional)"
            }
            NetworkMode::Host => "Host networking (i.e. NO ISOLATION)",
        }
    }

    pub fn podman_args(&self) -> &'static str {
        match self {
            NetworkMode::Pasta => "pasta",
            NetworkMode::PastaHostToContainer => "pasta:-t,auto,-u,auto",
            NetworkMode::PastaContainerToHost => "pasta:-T,auto,-U,auto",
            NetworkMode::PastaBidirectional => "pasta:-t,auto,-u,auto,-T,auto,-U,auto",
            NetworkMode::Host => "host",
        }
    }
}

impl Display for NetworkMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

/// Settings for a Litterbox container, persisted to disk as RON.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct LitterboxSettings {
    /// Version of the settings format stored for future migrations
    pub version: u32,

    // Original settings:
    pub support_ping: bool,
    pub support_tuntap: bool,
    pub packet_forwarding: bool,
    pub expose_pipewire: bool,

    // Settings added later which need defaults:
    #[serde(default = "default_false")]
    pub keep_groups: bool,
    #[serde(default = "default_false")]
    pub enable_kvm: bool,
    #[serde(default = "default_false")]
    pub expose_kfd: bool,
    #[serde(default = "default_false")]
    pub unconfine_seccomp: bool,
    #[serde(default = "default_false")]
    pub unconfine_landlock: bool,
    #[serde(default)]
    pub shm_size_gb: Option<u32>,
    #[serde(default = "default_pasta")]
    pub network_mode: NetworkMode,
    #[serde(default)]
    pub custom_podman_args: Option<String>,
}

fn default_false() -> bool {
    false
}

fn default_pasta() -> NetworkMode {
    NetworkMode::Pasta
}

impl LitterboxSettings {
    /// Load existing settings if available, prompt user if they want to change them,
    /// and save the final settings. This is the main entry point for getting settings
    /// during a build.
    pub fn load_or_prompt(lbx_name: &str) -> Result<Self> {
        let existing = Self::load(lbx_name)?;

        let settings = match &existing {
            Some(existing) => {
                if Confirm::new("Would you like to change the settings for this Litterbox?")
                    .with_default(false)
                    .prompt()?
                {
                    Self::prompt(Some(existing))?
                } else {
                    existing.clone()
                }
            }
            None => Self::prompt(None)?,
        };

        settings.save_to_file(lbx_name)?;
        Ok(settings)
    }

    /// Load the settings from disk without prompting. Returns `None` when no
    /// settings file exists yet.
    pub fn load(lbx_name: &str) -> Result<Option<Self>> {
        let path = settings_path(lbx_name)?;
        if !path.exists() {
            debug!("Settings file does not exist for {}", lbx_name);
            return Ok(None);
        }

        let contents = read_file(&path)?;
        let settings: Self = ron::from_str(&contents)?;
        Ok(Some(settings))
    }

    /// Stable fingerprint of the settings, used to detect when an existing
    /// container was created with a different configuration.
    pub fn fingerprint(&self) -> String {
        use std::hash::{DefaultHasher, Hash, Hasher};

        let serialized =
            ron::ser::to_string(self).expect("Litterbox settings should be serialisable");
        let mut hasher = DefaultHasher::new();
        serialized.hash(&mut hasher);

        format!("{:016x}", hasher.finish())
    }

    fn save_to_file(&self, lbx_name: &str) -> Result<()> {
        use ron::ser::{PrettyConfig, to_string_pretty};

        let path = settings_path(lbx_name)?;
        let contents = to_string_pretty(self, PrettyConfig::default())
            .context("Failed to serialise settings")?;
        write_file(&path, &contents)
    }

    fn prompt(existing: Option<&Self>) -> Result<Self> {
        let network_mode = NetworkMode::select("Choose the network mode for this Litterbox:")
            .with_starting_cursor(existing.map(|s| s.network_mode as usize).unwrap_or(0))
            .prompt()?;

        let support_ping = Confirm::new("Do you want to support `ping` inside this Litterbox?")
            .with_default(existing.map(|s| s.support_ping).unwrap_or(false))
            .with_help_message("This will enable `CAP_NET_RAW`.")
            .prompt()?;

        let support_tuntap =
            Confirm::new("Do you want to support TUN/TAP creation inside this Litterbox?")
                .with_default(existing.map(|s| s.support_tuntap).unwrap_or(false))
                .with_help_message("This will enable `CAP_NET_ADMIN` and expose `/dev/net/tun`.")
                .prompt()?;

        let packet_forwarding =
            Confirm::new("Do you want to enable packet forwarding inside this Litterbox?")
                .with_default(existing.map(|s| s.packet_forwarding).unwrap_or(false))
                .prompt()?;

        let keep_groups =
            Confirm::new("Do you want to keep your user groups inside this Litterbox?")
                .with_default(existing.map(|s| s.keep_groups).unwrap_or(false))
                .with_help_message("This will preserve your host user's group memberships.")
                .prompt()?;

        let unconfine_seccomp = Confirm::new("Do you want to disable seccomp confinement?")
            .with_default(existing.map(|s| s.unconfine_seccomp).unwrap_or(false))
            .with_help_message(
                "This enables 'dangerous' syscalls required by things like the Mojo debugger.",
            )
            .prompt()?;

        let unconfine_landlock = Confirm::new("Do you want to disable Landlock confinement?")
            .with_default(existing.map(|s| s.unconfine_landlock).unwrap_or(false))
            .with_help_message(
                "A Landlock domain denies every mount operation, so this is required to use \
                 `mount`, `fusermount3`, bind mounts, etc. inside the Litterbox. It also \
                 exposes Litterbox's internal files in '/'.",
            )
            .prompt()?;

        let enable_kvm = if Path::new("/dev/kvm").exists() {
            Confirm::new("Do you want to enable KVM support in this Litterbox?")
                .with_default(existing.map(|s| s.enable_kvm).unwrap_or(false))
                .with_help_message("This will expose '/dev/kvm' to the Litterbox.")
                .prompt()?
        } else {
            debug!("/dev/kvm not found on host system, user not prompted to expose it.");
            false
        };

        let expose_kfd = if Path::new("/dev/kfd").exists() {
            Confirm::new("Do you want to expose /dev/kfd inside this Litterbox?")
                .with_default(existing.map(|s| s.expose_kfd).unwrap_or(false))
                .with_help_message("This will expose the AMD Kernel Fusion Driver for GPU compute.")
                .prompt()?
        } else {
            debug!("/dev/kfd not found on host system, user not prompted to expose it.");
            false
        };

        let expose_pipewire = if pipewire_socket_path()?.exists() {
            Confirm::new("Do you want to expose PipeWire inside this Litterbox?")
                .with_default(existing.map(|s| s.expose_pipewire).unwrap_or(false))
                .with_help_message(
                    "This will allow audio applications to work inside the Litterbox.",
                )
                .prompt()?
        } else {
            debug!("PipeWire socket not found on host system, user not prompted to expose it.");
            false
        };

        let shm_size_default = existing.and_then(|s| s.shm_size_gb);
        let shm_size_input = Text::new("Shared memory size in GB (leave empty for default):")
            .with_default(&shm_size_default.map(|v| v.to_string()).unwrap_or_default())
            .with_help_message("Sets --shm-size for the container (e.g., 8 for 8G).")
            .prompt()?;
        let shm_size_gb: Option<u32> = if shm_size_input.trim().is_empty() {
            None
        } else {
            Some(
                shm_size_input
                    .trim()
                    .parse()
                    .map_err(|_| anyhow!("shm_size_gb must be a valid integer"))?,
            )
        };

        let custom_podman_args_input =
            Text::new("Custom podman arguments (space-separated, leave empty for none):")
                .with_default(
                    &existing
                        .and_then(|s| s.custom_podman_args.clone())
                        .unwrap_or_default(),
                )
                .with_help_message("Example: --device /dev/foo --volume /bar")
                .prompt()?;
        let custom_podman_args: Option<String> = if custom_podman_args_input.trim().is_empty() {
            None
        } else {
            Some(custom_podman_args_input.trim().to_string())
        };

        Ok(Self {
            version: 1,
            network_mode,
            support_ping,
            support_tuntap,
            packet_forwarding,
            unconfine_seccomp,
            unconfine_landlock,
            expose_pipewire,
            keep_groups,
            enable_kvm,
            expose_kfd,
            shm_size_gb,
            custom_podman_args,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> LitterboxSettings {
        LitterboxSettings {
            version: 1,
            support_ping: false,
            support_tuntap: false,
            packet_forwarding: false,
            expose_pipewire: false,
            keep_groups: false,
            enable_kvm: false,
            expose_kfd: false,
            unconfine_seccomp: false,
            unconfine_landlock: false,
            shm_size_gb: None,
            network_mode: NetworkMode::Pasta,
            custom_podman_args: None,
        }
    }

    // The fingerprint decides when `enter` replaces an existing container. It
    // must only depend on the saved settings, so that things that vary between
    // login sessions (like the Wayland socket) never change it and cause every
    // container to be re-created.
    #[test]
    fn fingerprint_only_depends_on_the_settings() {
        assert_eq!(settings().fingerprint(), settings().fingerprint());

        let mut changed = settings();
        changed.expose_pipewire = true;
        assert_ne!(settings().fingerprint(), changed.fingerprint());
    }

    #[test]
    fn fingerprint_survives_a_round_trip_through_ron() {
        let original = settings();
        let ron = ron::ser::to_string(&original).unwrap();
        let loaded: LitterboxSettings = ron::from_str(&ron).unwrap();

        assert_eq!(original.fingerprint(), loaded.fingerprint());
    }
}
