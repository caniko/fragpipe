use std::env;
use std::fs::File;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use super::schema::{
    Platform, Provider, SelectionError, Transport, distinct_strings, present, read_bounded,
    valid_string, valid_udid,
};

pub const DEFAULT_AVD: &str = "canix-pixel7-api35";

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Target {
    #[default]
    Auto,
    Physical,
    Emulator,
    Worker,
    Simulator,
}

/// Absence inherits the configured value. Some([]) explicitly clears the list.
#[derive(Debug, Default, Deserialize, clap::Args)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct CliOverrides {
    #[arg(long)]
    #[serde(default, deserialize_with = "present")]
    pub target: Option<Target>,
    #[arg(long)]
    #[serde(default, deserialize_with = "present")]
    pub transport: Option<Transport>,
    #[arg(long)]
    #[serde(default, deserialize_with = "present")]
    pub serial: Option<String>,
    #[arg(long = "prefer-serial")]
    #[serde(default, deserialize_with = "present")]
    pub prefer_serials: Option<Vec<String>>,
    #[arg(long, conflicts_with = "prefer_serials")]
    #[serde(skip)]
    pub clear_prefer_serials: bool,
    #[arg(long)]
    #[serde(default, deserialize_with = "present")]
    pub model: Option<String>,
    #[arg(long)]
    #[serde(default, deserialize_with = "present")]
    pub avd: Option<String>,
    #[arg(long)]
    #[serde(default, deserialize_with = "present")]
    pub simulator: Option<String>,
    #[arg(long)]
    #[serde(default, deserialize_with = "present")]
    pub boot_timeout_seconds: Option<u16>,
}

impl CliOverrides {
    fn valid(&self, platform: Platform) -> bool {
        if !self
            .boot_timeout_seconds
            .is_none_or(|n| (1..=3600).contains(&n))
            || !self.model.as_deref().is_none_or(valid_string)
        {
            return false;
        }
        let target = self.target.unwrap_or_default();
        let transport = self.transport.unwrap_or(Transport::Auto);
        match platform {
            Platform::Ios => {
                matches!(target, Target::Auto | Target::Simulator)
                    && matches!(transport, Transport::Auto | Transport::X86sim)
                    && self.simulator.as_deref().is_none_or(valid_udid)
                    && self.serial.is_none()
                    && self.prefer_serials.is_none()
                    && !self.clear_prefer_serials
                    && self.avd.is_none()
            }
            Platform::Android => {
                let implied = match transport {
                    Transport::Auto => Target::Auto,
                    Transport::Usb | Transport::Wifi => Target::Physical,
                    Transport::Emulator => Target::Emulator,
                    Transport::Worker => Target::Worker,
                    Transport::X86sim => return false,
                };
                target != Target::Simulator
                    && (target == Target::Auto || implied == Target::Auto || target == implied)
                    && self.simulator.is_none()
                    && self.serial.as_deref().is_none_or(valid_string)
                    && self.prefer_serials.as_deref().is_none_or(distinct_strings)
                    && self.avd.as_deref().is_none_or(|name| {
                        valid_string(name)
                            && self.serial.is_none()
                            && matches!(target, Target::Auto | Target::Emulator)
                            && matches!(implied, Target::Auto | Target::Emulator)
                    })
            }
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfigFile {
    schema: u8,
    #[serde(default)]
    android: CliOverrides,
    #[serde(default)]
    ios: CliOverrides,
}

#[derive(Debug, Default, Deserialize)]
#[serde(try_from = "ConfigFile")]
pub struct MobileConfig {
    android: CliOverrides,
    ios: CliOverrides,
}

impl TryFrom<ConfigFile> for MobileConfig {
    type Error = &'static str;

    fn try_from(file: ConfigFile) -> Result<Self, Self::Error> {
        if file.schema != 1
            || !file.android.valid(Platform::Android)
            || !file.ios.valid(Platform::Ios)
        {
            return Err("invalid mobile configuration");
        }
        Ok(Self {
            android: file.android,
            ios: file.ios,
        })
    }
}

impl MobileConfig {
    pub fn parse(text: &str) -> Result<Self, SelectionError> {
        toml::from_str(text).map_err(|_| SelectionError::InvalidConfig)
    }

    pub fn load(explicit: Option<&Path>) -> Result<Self, SelectionError> {
        if let Some(path) = explicit {
            return Self::read(path, true);
        }
        let root = env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| env::home_dir().map(|home| home.join(".config")));
        match root {
            Some(root) => Self::read(&root.join("fragpipe/mobile.toml"), false),
            None => Ok(Self::default()),
        }
    }

    fn read(path: &Path, required: bool) -> Result<Self, SelectionError> {
        let file = match File::open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == ErrorKind::NotFound && !required => return Ok(Self::default()),
            Err(e) if e.kind() == ErrorKind::NotFound => return Err(SelectionError::InvalidConfig),
            Err(_) => return Err(SelectionError::Internal),
        };
        let bytes = read_bounded(file, SelectionError::InvalidConfig)?;
        Self::parse(std::str::from_utf8(&bytes).map_err(|_| SelectionError::InvalidConfig)?)
    }
}

#[derive(Debug)]
pub struct EffectiveConfig {
    pub platform: Platform,
    pub target: Target,
    pub transport: Transport,
    pub provider: Option<Provider>,
    pub serial: Option<String>,
    pub prefer_serials: Vec<String>,
    pub model: Option<String>,
    /// Only a supplied AVD is an exact filter. DEFAULT_AVD is a boot default.
    pub avd: Option<String>,
    pub simulator: Option<String>,
    pub boot_timeout_seconds: u16,
}

impl EffectiveConfig {
    pub fn resolve(
        platform: Platform,
        config: MobileConfig,
        cli: CliOverrides,
    ) -> Result<Self, SelectionError> {
        if cli.clear_prefer_serials && cli.prefer_serials.is_some() {
            return Err(SelectionError::InvalidRequest);
        }
        let table = match platform {
            Platform::Android => config.android,
            Platform::Ios => config.ios,
        };
        let merged = CliOverrides {
            target: cli.target.or(table.target),
            transport: cli.transport.or(table.transport),
            serial: cli.serial.or(table.serial),
            prefer_serials: if cli.clear_prefer_serials {
                Some(Vec::new())
            } else {
                cli.prefer_serials.or(table.prefer_serials)
            },
            model: cli.model.or(table.model),
            avd: cli.avd.or(table.avd),
            simulator: cli.simulator.or(table.simulator),
            boot_timeout_seconds: cli.boot_timeout_seconds.or(table.boot_timeout_seconds),
            clear_prefer_serials: false,
        };
        if !merged.valid(platform) {
            return Err(SelectionError::InvalidRequest);
        }
        let (target, transport, provider, timeout) = match platform {
            Platform::Android => {
                // A virtual selector implies its own route, not the USB fallback.
                let transport = match merged.target {
                    Some(Target::Worker) => Transport::Worker,
                    Some(Target::Emulator) => Transport::Emulator,
                    _ if merged.avd.is_some() => Transport::Emulator,
                    _ => Transport::Usb,
                };
                // Explicit USB is a filter, unlike the USB-first default.
                let provider = (merged.transport == Some(Transport::Usb)).then_some(Provider::Adb);
                (Target::Auto, transport, provider, 120)
            }
            Platform::Ios => (
                Target::Simulator,
                Transport::X86sim,
                Some(Provider::X86sim),
                180,
            ),
        };
        Ok(Self {
            platform,
            target: merged.target.unwrap_or(target),
            transport: merged.transport.unwrap_or(transport),
            provider,
            serial: merged.serial,
            prefer_serials: merged.prefer_serials.unwrap_or_default(),
            model: merged.model,
            avd: merged.avd,
            simulator: merged.simulator,
            boot_timeout_seconds: merged.boot_timeout_seconds.unwrap_or(timeout),
        })
    }

    pub fn avd_name(&self) -> &str {
        self.avd.as_deref().unwrap_or(DEFAULT_AVD)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn missing_default_is_optional_but_explicit_path_is_required() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mobile.toml");
        let defaults = MobileConfig::read(&path, false).unwrap();
        let android =
            EffectiveConfig::resolve(Platform::Android, defaults, CliOverrides::default()).unwrap();
        assert_eq!(android.target, Target::Auto);
        assert_eq!(android.transport, Transport::Usb);
        assert!(android.prefer_serials.is_empty());
        assert!(android.avd.is_none());
        assert_eq!(android.avd_name(), "canix-pixel7-api35");
        assert_eq!(android.boot_timeout_seconds, 120);
        let ios = EffectiveConfig::resolve(
            Platform::Ios,
            MobileConfig::default(),
            CliOverrides::default(),
        )
        .unwrap();
        assert_eq!(ios.target, Target::Simulator);
        assert_eq!(ios.provider, Some(Provider::X86sim));
        assert_eq!(ios.transport, Transport::X86sim);
        assert_eq!(ios.boot_timeout_seconds, 180);
        assert_eq!(
            MobileConfig::load(Some(&path)).unwrap_err(),
            SelectionError::InvalidConfig
        );
        fs::write(&path, "schema=1\n[ios]\nbootTimeoutSeconds=300").unwrap();
        let file = MobileConfig::load(Some(&path)).unwrap();
        let ios = EffectiveConfig::resolve(Platform::Ios, file, CliOverrides::default()).unwrap();
        assert_eq!(ios.boot_timeout_seconds, 300);
    }

    #[test]
    fn overrides_replace_individual_fields_and_whole_lists() {
        let text = r#"schema = 1
[android]
target = "physical"
transport = "wifi"
preferSerials = ["A", "B"]
model = "Pixel 8"
bootTimeoutSeconds = 1"#;
        let resolve = |cli| {
            EffectiveConfig::resolve(Platform::Android, MobileConfig::parse(text).unwrap(), cli)
                .unwrap()
        };
        let inherited = resolve(CliOverrides::default());
        assert_eq!(inherited.prefer_serials, ["A", "B"]);
        assert_eq!(inherited.transport, Transport::Wifi);
        assert_eq!(inherited.boot_timeout_seconds, 1);
        let replaced = resolve(CliOverrides {
            transport: Some(Transport::Usb),
            prefer_serials: Some(vec!["C".into(), "A".into()]),
            boot_timeout_seconds: Some(3600),
            ..Default::default()
        });
        assert_eq!(replaced.target, Target::Physical);
        assert_eq!(replaced.model.as_deref(), Some("Pixel 8"));
        assert_eq!(replaced.prefer_serials, ["C", "A"]);
        assert_eq!(replaced.transport, Transport::Usb);
        assert_eq!(replaced.boot_timeout_seconds, 3600);
        for cli in [
            CliOverrides {
                clear_prefer_serials: true,
                ..Default::default()
            },
            CliOverrides {
                prefer_serials: Some(vec![]),
                ..Default::default()
            },
        ] {
            assert!(resolve(cli).prefer_serials.is_empty());
        }
    }

    #[test]
    fn config_limit_and_io_errors_are_distinct() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            MobileConfig::load(Some(dir.path())).unwrap_err(),
            SelectionError::Internal
        );
        let path = dir.path().join("mobile.toml");
        let mut bytes = b"schema=1\n#".to_vec();
        bytes.resize(super::super::schema::MAX_INVENTORY_BYTES + 1, b' ');
        fs::write(&path, bytes).unwrap();
        assert_eq!(
            MobileConfig::load(Some(&path)).unwrap_err(),
            SelectionError::InvalidConfig
        );
    }

    #[test]
    fn null_is_not_an_omitted_override() {
        for field in [
            "target",
            "transport",
            "serial",
            "preferSerials",
            "avd",
            "simulator",
            "model",
            "bootTimeoutSeconds",
        ] {
            let input = serde_json::json!({(field): null});
            assert!(
                serde_json::from_value::<CliOverrides>(input).is_err(),
                "{field}"
            );
        }
    }

    #[test]
    fn strict_file_including_unused_table() {
        for text in [
            "",
            "schema=2",
            "schema=1\nschema=1",
            "schema=1\nworkers=[]",
            "schema=1\n[ios]\nserial='s'",
            "schema=1\n[ios]\npreferSerials=[]",
            "schema=1\n[ios]\nsimulator='UDID'",
            "schema=1\n[ios]\ntarget='physical'",
            "schema=1\n[android]\nclearPreferSerials=true",
            "schema=1\n[android]\nprefer_serials=[]",
            "schema=1\n[android]\nmodel=' Pixel'",
            "schema=1\n[android]\navd=''",
            "schema=1\n[android]\npreferSerials=['a','a']",
            "schema=1\n[android]\nbootTimeoutSeconds='12'",
            "schema=1\n[ios]\nbootTimeoutSeconds=3601",
            "schema=1\n[android]\nbootTimeoutSeconds=0",
            "schema=1\n[android]\ntarget='worker'\ntransport='usb'",
        ] {
            assert_eq!(
                MobileConfig::parse(text).unwrap_err(),
                SelectionError::InvalidConfig,
                "{text}"
            );
        }
    }

    #[test]
    fn rejects_contradictions_after_merging() {
        for (platform, flags) in [
            (Platform::Android, "target='simulator'"),
            (Platform::Android, "transport='x86sim'"),
            (Platform::Android, "serial='s'\navd='a'"),
            (Platform::Android, "target='worker'\navd='a'"),
            (Platform::Android, "target='physical'\ntransport='worker'"),
            (Platform::Ios, "transport='wifi'"),
            (Platform::Ios, "avd='a'"),
        ] {
            let cli = toml::from_str(flags).unwrap();
            assert_eq!(
                EffectiveConfig::resolve(platform, MobileConfig::default(), cli).unwrap_err(),
                SelectionError::InvalidRequest
            );
        }
        for cli in [
            CliOverrides {
                target: Some(Target::Worker),
                ..Default::default()
            },
            CliOverrides {
                clear_prefer_serials: true,
                prefer_serials: Some(vec!["s".into()]),
                ..Default::default()
            },
        ] {
            let cfg = MobileConfig::parse("schema=1\n[android]\ntransport='usb'").unwrap();
            assert_eq!(
                EffectiveConfig::resolve(Platform::Android, cfg, cli).unwrap_err(),
                SelectionError::InvalidRequest
            );
        }
    }
}
