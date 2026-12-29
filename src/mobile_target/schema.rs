use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;

use serde::{Deserialize, Deserializer, Serialize, de};

pub const MAX_INVENTORY_BYTES: usize = 4 * 1024 * 1024;
const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Platform {
    Android,
    Ios,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Transport {
    Auto,
    Usb,
    Wifi,
    Emulator,
    Worker,
    X86sim,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    Adb,
    Avd,
    Worker,
    X86sim,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DeviceKind {
    Physical,
    Emulator,
    Simulator,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DeviceState {
    Running,
    Stopped,
    Offline,
    Unauthorized,
    Unavailable,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum ExitCode {
    Success = 0,
    Internal = 1,
    Invalid = 2,
    Unavailable = 3,
    Conflict = 4,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SelectionError {
    Internal,
    InvalidRequest,
    InvalidConfig,
    InvalidSchema,
    Unavailable,
    Offline,
    Unauthorized,
    TargetNotFound,
    AmbiguousTarget,
    DeviceLocked,
    DeviceBusy,
    IdentityConflict,
    InventoryIncomplete,
}

impl SelectionError {
    pub fn exit_code(self) -> ExitCode {
        match self {
            Self::Internal => ExitCode::Internal,
            Self::InvalidRequest | Self::InvalidConfig | Self::InvalidSchema => ExitCode::Invalid,
            Self::Unavailable | Self::Offline | Self::Unauthorized => ExitCode::Unavailable,
            Self::TargetNotFound
            | Self::AmbiguousTarget
            | Self::DeviceLocked
            | Self::DeviceBusy
            | Self::IdentityConflict
            | Self::InventoryIncomplete => ExitCode::Conflict,
        }
    }
}

// Serde's derived struct readers also accept positional arrays. Force a map
// without going through Value, which would silently collapse duplicate keys.
macro_rules! json_object {
    ($ty:ident $(, $validate:path)?) => {
        impl Serialize for $ty {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                $ty::serialize(self, serializer)
            }
        }

        impl<'de> Deserialize<'de> for $ty {
            fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                struct Object;
                impl<'de> de::Visitor<'de> for Object {
                    type Value = $ty;

                    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                        f.write_str("a JSON object")
                    }

                    fn visit_map<M: de::MapAccess<'de>>(self, map: M) -> Result<$ty, M::Error> {
                        let value = $ty::deserialize(de::value::MapAccessDeserializer::new(map))?;
                        $(if !$validate(&value) {
                            return Err(de::Error::custom("invalid result identity"));
                        })?
                        Ok(value)
                    }
                }
                d.deserialize_map(Object)
            }
        }
    };
}

// A unit enum is a string on the wire, never {"variant": null}.
fn string_enum<'de, D: Deserializer<'de>, T: de::DeserializeOwned>(d: D) -> Result<T, D::Error> {
    struct Text<T>(std::marker::PhantomData<T>);
    impl<T: de::DeserializeOwned> de::Visitor<'_> for Text<T> {
        type Value = T;

        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a string")
        }

        fn visit_str<E: de::Error>(self, value: &str) -> Result<T, E> {
            T::deserialize(de::value::StrDeserializer::new(value))
        }
    }
    d.deserialize_str(Text(std::marker::PhantomData))
}

fn version<'de, D: Deserializer<'de>>(d: D) -> Result<u8, D::Error> {
    match u8::deserialize(d)? {
        1 => Ok(1),
        _ => Err(de::Error::custom("unsupported schema")),
    }
}

fn revision<'de, D: Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
    let value = u64::deserialize(d)?;
    if value > MAX_SAFE_INTEGER {
        return Err(de::Error::custom("unsafe revision"));
    }
    Ok(value)
}

fn timeout<'de, D: Deserializer<'de>>(d: D) -> Result<u16, D::Error> {
    match u16::deserialize(d)? {
        n @ 1..=3600 => Ok(n),
        _ => Err(de::Error::custom("invalid boot timeout")),
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(remote = "Self", deny_unknown_fields, rename_all = "camelCase")]
pub struct SelectedDevice {
    #[serde(deserialize_with = "version")]
    pub schema: u8,
    pub host_id: String,
    #[serde(deserialize_with = "revision")]
    pub revision: u64,
    pub device_id: String,
    pub resource_id: String,
    #[serde(deserialize_with = "timeout")]
    pub boot_timeout_seconds: u16,
}
json_object!(SelectedDevice, SelectedDevice::valid);

impl SelectedDevice {
    fn valid(&self) -> bool {
        if !valid_host(&self.host_id)
            || !valid_string(&self.device_id)
            || self.device_id.chars().count() > 256
        {
            return false;
        }
        let mut parts = self.resource_id.splitn(3, ':');
        match (parts.next(), parts.next(), parts.next()) {
            (Some("android"), Some("hw"), Some(id)) => valid_encoded_id(id),
            (Some("avd" | "worker"), Some(host), Some(id)) => {
                host == self.host_id && valid_encoded_id(id)
            }
            (Some("x86sim"), Some(host), Some(udid)) => host == self.host_id && valid_udid(udid),
            _ => false,
        }
    }
}

// Results carry only the encoded key. Decode once, then use the inventory's
// canonical comparison to reject optional escapes and non-uppercase hex.
fn valid_encoded_id(encoded: &str) -> bool {
    if !encoded.contains('%') {
        return !encoded.is_empty() && canonical_component(encoded, encoded);
    }
    let mut decoded = Vec::with_capacity(encoded.len());
    let mut parts = encoded.split('%');
    decoded.extend_from_slice(parts.next().unwrap_or_default().as_bytes());
    for part in parts {
        let Some((hex, rest)) = part.split_at_checked(2) else {
            return false;
        };
        let Ok(byte) = u8::from_str_radix(hex, 16) else {
            return false;
        };
        decoded.push(byte);
        decoded.extend_from_slice(rest.as_bytes());
    }
    std::str::from_utf8(&decoded)
        .is_ok_and(|raw| valid_string(raw) && canonical_component(raw, encoded))
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(
    remote = "Self",
    tag = "action",
    rename_all = "lowercase",
    deny_unknown_fields
)]
pub enum SelectionResultV1 {
    Use(SelectedDevice),
    Boot(SelectedDevice),
    Error {
        #[serde(deserialize_with = "version")]
        schema: u8,
        #[serde(deserialize_with = "string_enum")]
        code: SelectionError,
    },
}
json_object!(SelectionResultV1);

impl From<SelectionError> for SelectionResultV1 {
    fn from(code: SelectionError) -> Self {
        Self::Error { schema: 1, code }
    }
}

impl SelectionResultV1 {
    pub fn exit_code(&self) -> ExitCode {
        match self {
            Self::Use(_) | Self::Boot(_) => ExitCode::Success,
            Self::Error { code, .. } => code.exit_code(),
        }
    }

    pub fn write_json_line(&self, mut out: impl Write) -> io::Result<()> {
        serde_json::to_writer(&mut out, self)?;
        out.write_all(b"\n")
    }
}

pub(super) fn valid_string(s: &str) -> bool {
    !s.is_empty() && s.trim() == s
}

pub(super) fn distinct_strings(values: &[String]) -> bool {
    let mut seen = HashSet::new();
    values.iter().all(|s| valid_string(s) && seen.insert(s))
}

pub(super) fn valid_udid(s: &str) -> bool {
    s.len() == 36
        && s.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_digit() || (b'a'..=b'f').contains(&b),
        })
}

fn valid_host(host: &str) -> bool {
    host != "local"
        && host.len() <= 128
        && host
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

// A supplied field must deserialize as T, not Option<T>. Only serial permits null.
pub(super) fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(remote = "Self", deny_unknown_fields, rename_all = "camelCase")]
pub struct DeviceRecord {
    pub id: String,
    pub resource_id: String,
    #[serde(deserialize_with = "string_enum")]
    pub platform: Platform,
    #[serde(deserialize_with = "string_enum")]
    pub kind: DeviceKind,
    #[serde(deserialize_with = "string_enum")]
    pub provider: Provider,
    #[serde(deserialize_with = "string_enum")]
    pub transport: Transport,
    pub name: String,
    pub model: String,
    pub abi: String,
    #[serde(deserialize_with = "string_enum")]
    pub state: DeviceState,
    pub authorized: bool,
    pub locked: bool,
    pub busy: bool,
    pub blockers: Vec<String>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub hardware_id: Option<String>,
    /// Absent on iOS, present but possibly null on Android.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    serial: Option<Option<String>>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub avd: Option<String>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub slot: Option<String>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub udid: Option<String>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub runtime: Option<String>,
}
json_object!(DeviceRecord);

impl DeviceRecord {
    pub fn serial(&self) -> Option<&str> {
        self.serial.as_ref()?.as_deref()
    }

    fn valid(&self, host: &str) -> bool {
        if ![&self.id, &self.name, &self.model, &self.abi]
            .iter()
            .all(|s| valid_string(s))
            || self.id.chars().count() > 256
            || !distinct_strings(&self.blockers)
            || !self.serial().is_none_or(valid_string)
        {
            return false;
        }
        let fields = (
            self.hardware_id.as_deref(),
            self.avd.as_deref(),
            self.slot.as_deref(),
            self.udid.as_deref(),
            self.runtime.as_deref(),
        );
        let route = (self.platform, self.kind, self.provider, self.transport);
        let (prefix, component) = match (route, fields) {
            (
                (
                    Platform::Android,
                    DeviceKind::Physical,
                    Provider::Adb,
                    Transport::Usb | Transport::Wifi,
                ),
                (Some(hw), None, None, None, None),
            ) => {
                if self.state == DeviceState::Stopped || self.serial().is_none() {
                    return false;
                }
                ("android:hw:", hw)
            }
            (
                (Platform::Android, DeviceKind::Emulator, Provider::Avd, Transport::Emulator),
                (None, Some(avd), None, None, None),
            ) => ("avd:", avd),
            (
                (Platform::Android, DeviceKind::Emulator, Provider::Worker, Transport::Worker),
                (None, None, Some(slot), None, None),
            ) => ("worker:", slot),
            (
                (Platform::Ios, DeviceKind::Simulator, Provider::X86sim, Transport::X86sim),
                (None, None, None, Some(udid), Some(runtime)),
            ) => {
                if self.serial.is_some()
                    || !valid_udid(udid)
                    || !valid_string(runtime)
                    || self.abi != "x86_64"
                {
                    return false;
                }
                ("x86sim:", udid)
            }
            _ => return false,
        };
        if self.platform == Platform::Android
            && (self.serial.is_none()
                || (self.state == DeviceState::Running && self.serial().is_none()))
        {
            return false;
        }
        let Some(mut suffix) = self.resource_id.strip_prefix(prefix) else {
            return false;
        };
        if self.kind != DeviceKind::Physical {
            let Some(rest) = suffix.strip_prefix(host).and_then(|s| s.strip_prefix(':')) else {
                return false;
            };
            suffix = rest;
        }
        valid_string(component) && canonical_component(component, suffix)
    }
}

fn canonical_component(raw: &str, encoded: &str) -> bool {
    const HEX: &[u8] = b"0123456789ABCDEF";
    let mut bytes = encoded.bytes();
    for b in raw.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            if bytes.next() != Some(b) {
                return false;
            }
        } else if bytes.next() != Some(b'%')
            || bytes.next() != Some(HEX[(b >> 4) as usize])
            || bytes.next() != Some(HEX[(b & 15) as usize])
        {
            return false;
        }
    }
    bytes.next().is_none()
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(remote = "Self", deny_unknown_fields, rename_all = "camelCase")]
pub struct InventoryV1 {
    #[serde(deserialize_with = "version")]
    pub schema: u8,
    pub host_id: String,
    #[serde(deserialize_with = "revision")]
    pub revision: u64,
    pub complete: bool,
    pub devices: Vec<DeviceRecord>,
}
json_object!(InventoryV1);

pub(super) fn read_bounded(
    reader: impl Read,
    oversized: SelectionError,
) -> Result<Vec<u8>, SelectionError> {
    let mut bytes = Vec::new();
    reader
        .take(MAX_INVENTORY_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| SelectionError::Internal)?;
    if bytes.len() > MAX_INVENTORY_BYTES {
        return Err(oversized);
    }
    Ok(bytes)
}

// A replay bundle supplies a snapshot, never overrides or expected decisions.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReplayBundle {
    #[serde(rename = "schema", deserialize_with = "version")]
    _schema: u8,
    inventory: InventoryV1,
    #[serde(rename = "cases")]
    _cases: Vec<de::IgnoredAny>,
}

impl InventoryV1 {
    pub fn read(path: &Path) -> Result<Self, SelectionError> {
        if path == Path::new("-") {
            Self::from_reader(io::stdin().lock())
        } else {
            Self::from_reader(File::open(path).map_err(|_| SelectionError::Internal)?)
        }
    }

    pub fn from_reader(reader: impl Read) -> Result<Self, SelectionError> {
        let bytes = read_bounded(reader, SelectionError::InvalidSchema)?;
        if bytes.iter().find(|b| !b.is_ascii_whitespace()) != Some(&b'{') {
            return Err(SelectionError::InvalidSchema);
        }
        let inventory: Self = serde_json::from_slice(&bytes)
            .or_else(|_| serde_json::from_slice::<ReplayBundle>(&bytes).map(|b| b.inventory))
            .map_err(|_| SelectionError::InvalidSchema)?;
        inventory.validate()?;
        Ok(inventory)
    }

    pub fn validate(&self) -> Result<(), SelectionError> {
        if self.schema != 1
            || self.revision > MAX_SAFE_INTEGER
            || !valid_host(&self.host_id)
            || !self.devices.iter().all(|d| d.valid(&self.host_id))
        {
            return Err(SelectionError::InvalidSchema);
        }
        let mut ids = HashSet::new();
        let mut serials = HashSet::new();
        let mut resources = HashMap::new();
        for d in &self.devices {
            if !ids.insert(&d.id) || d.serial().is_some_and(|s| !serials.insert(s)) {
                return Err(SelectionError::IdentityConflict);
            }
            if let Some(other) = resources.insert(&d.resource_id, d)
                && (d.kind != DeviceKind::Physical
                    || d.model != other.model
                    || d.abi != other.abi
                    || d.locked != other.locked
                    || d.busy != other.busy)
            {
                return Err(SelectionError::IdentityConflict);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mobile_target::config::{CliOverrides, EffectiveConfig, MobileConfig};
    use serde_json::{Value, json};

    fn fixtures() -> Value {
        serde_json::from_str(include_str!("../../tests/fixtures/mobile_target_v1.json")).unwrap()
    }

    fn decode(value: &Value) -> Result<InventoryV1, SelectionError> {
        InventoryV1::from_reader(serde_json::to_vec(value).unwrap().as_slice())
    }

    #[test]
    fn golden_snapshots_requests_and_results() {
        let fixtures = fixtures();
        assert_eq!(fixtures["schema"], 1);
        for case in fixtures["cases"].as_array().unwrap() {
            let mut snapshot = fixtures["inventory"].clone();
            if let Some(fields) = case["inventoryOverride"].as_object() {
                snapshot.as_object_mut().unwrap().extend(fields.clone());
            }
            let expected = &case["expected"];
            let result: SelectionResultV1 = serde_json::from_value(expected.clone()).unwrap();
            assert_eq!(serde_json::to_value(&result).unwrap(), *expected);
            assert_eq!(case["exit"], result.exit_code() as u8);
            if expected["code"] == "identity_conflict" {
                assert_eq!(
                    decode(&snapshot).unwrap_err(),
                    SelectionError::IdentityConflict
                );
            } else {
                assert_eq!(
                    serde_json::to_value(decode(&snapshot).unwrap()).unwrap(),
                    snapshot
                );
            }

            let platform = serde_json::from_value(case["platform"].clone()).unwrap();
            let config = case
                .get("config")
                .map(|v| serde_json::from_value::<MobileConfig>(v.clone()).unwrap())
                .unwrap_or_default();
            let mut selection = case["selection"].clone();
            assert_eq!(
                selection.as_object_mut().unwrap().remove("policy"),
                Some(json!("fragpipe"))
            );
            let cli: CliOverrides = serde_json::from_value(selection).unwrap();
            let resolved = EffectiveConfig::resolve(platform, config, cli);
            if expected["code"] == "invalid_request" {
                assert_eq!(resolved.unwrap_err(), SelectionError::InvalidRequest);
            } else {
                let resolved = resolved.unwrap();
                if let SelectionResultV1::Use(device) | SelectionResultV1::Boot(device) = result {
                    if platform == Platform::Ios
                        && case.get("config").is_none()
                        && case["selection"].get("bootTimeoutSeconds").is_none()
                    {
                        // Thread 0's wire fixture predates the frozen iOS loader default.
                        assert_eq!(device.boot_timeout_seconds, 120);
                        assert_eq!(resolved.boot_timeout_seconds, 180);
                    } else {
                        assert_eq!(device.boot_timeout_seconds, resolved.boot_timeout_seconds);
                    }
                }
            }
        }
    }

    #[test]
    fn result_ids_must_be_canonical_and_host_bound() {
        let valid = &fixtures()["cases"][0]["expected"];
        for (field, value) in [
            ("hostId", "local"),
            ("deviceId", ""),
            ("resourceId", "invalid"),
            ("resourceId", "avd:other:Pixel"),
            ("resourceId", "worker:lab1:pool%3a1"),
            ("resourceId", "android:hw:%41"),
            ("resourceId", "android:hw:%FF"),
            ("resourceId", "android:hw:%"),
            ("resourceId", "android:hw:bad:id"),
            ("resourceId", "x86sim:lab1:invalid"),
        ] {
            let mut bad = valid.clone();
            bad[field] = json!(value);
            assert!(
                serde_json::from_value::<SelectionResultV1>(bad).is_err(),
                "{value}"
            );
        }
    }

    #[test]
    fn version_shape_and_duplicate_checks() {
        for raw in [
            r#"[1,"lab",0,true,[]]"#,
            r#"{"schema":1,"hostId":"lab","revision":0,"complete":true,"devices":[["x","android:hw:h","android","physical","adb","usb","n","m","a","running",true,false,false,[],"h","s"]]}"#,
            r#"{"schema":2,"hostId":"lab","revision":0,"complete":true,"devices":[]}"#,
            r#"{"schema":1,"schema":1,"hostId":"lab","revision":0,"complete":true,"devices":[]}"#,
            r#"{"schema":1,"hostId":"lab","revision":0,"complete":true,"devices":[],"extra":1}"#,
            r#"{"schema":1,"hostId":"lab","revision":9007199254740992,"complete":true,"devices":[]}"#,
            r#"{"schema":1,"hostId":"lab","revision":0,"complete":true,"devices":[]} {}"#,
        ] {
            assert_eq!(
                InventoryV1::from_reader(raw.as_bytes()).unwrap_err(),
                SelectionError::InvalidSchema
            );
        }
        for raw in [
            r#"["error",1,"internal"]"#,
            r#"{"action":"error","schema":1,"code":{"offline":null}}"#,
            r#"{"action":"use","schema":1,"hostId":"lab","revision":0,"deviceId":"x","resourceId":"android:hw:h","bootTimeoutSeconds":0}"#,
            r#"{"action":"error","schema":2,"code":"invalid_schema"}"#,
            r#"{"action":"error","schema":1,"code":"offline","deviceId":"usb42"}"#,
            r#"{"action":"error","schema":1,"code":"unknown"}"#,
        ] {
            assert!(serde_json::from_str::<SelectionResultV1>(raw).is_err());
        }
        let mut success = fixtures()["cases"][0]["expected"].clone();
        success["schema"] = json!(2);
        assert!(serde_json::from_value::<SelectionResultV1>(success).is_err());
    }

    #[test]
    fn provider_bindings_and_route_conflicts() {
        let snapshot = &fixtures()["inventory"];
        for (index, key, wrong) in [
            (0, "extra", json!(false)),
            (0, "state", json!("stopped")),
            (0, "serial", Value::Null),
            (0, "hardwareId", json!("forged")),
            (0, "id", json!("x".repeat(257))),
            (0, "avd", Value::Null),
            (0, "blockers", json!(["a", "a"])),
            (7, "state", json!("running")),
            (8, "resourceId", json!("worker:lab1:pool%3a1")),
            (8, "resourceId", json!("worker:other:pool%3A1")),
            (9, "serial", Value::Null),
            (9, "runtime", json!(" ")),
            (9, "transport", json!("usb")),
            (9, "abi", json!("arm64")),
        ] {
            let mut bad = snapshot.clone();
            bad["devices"][index][key] = wrong;
            assert_eq!(
                decode(&bad).unwrap_err(),
                SelectionError::InvalidSchema,
                "{index}: {key}"
            );
        }
        let mut bad = snapshot.clone();
        bad["devices"][7].as_object_mut().unwrap().remove("serial");
        assert_eq!(decode(&bad).unwrap_err(), SelectionError::InvalidSchema);
        for (key, wrong) in [
            ("model", json!("Pixel")),
            ("busy", json!(true)),
            ("id", json!("usb42")),
        ] {
            let mut bad = snapshot.clone();
            bad["devices"][0][key] = wrong;
            assert_eq!(decode(&bad).unwrap_err(), SelectionError::IdentityConflict);
        }
        let mut repeated = snapshot.clone();
        let mut dup = snapshot["devices"][7].clone();
        dup["id"] = json!("other");
        repeated["devices"].as_array_mut().unwrap().push(dup);
        assert_eq!(
            decode(&repeated).unwrap_err(),
            SelectionError::IdentityConflict
        );
    }

    #[test]
    fn bounded_stream_and_file_count_trailing_bytes() {
        let mut bytes = serde_json::to_vec(&fixtures()["inventory"]).unwrap();
        bytes.resize(MAX_INVENTORY_BYTES, b' ');
        assert_eq!(
            InventoryV1::from_reader(bytes.as_slice()).unwrap().host_id,
            "lab1"
        );
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(&bytes).unwrap();
        assert_eq!(InventoryV1::read(file.path()).unwrap().revision, 17);
        file.write_all(b" ").unwrap();
        assert_eq!(
            InventoryV1::read(file.path()).unwrap_err(),
            SelectionError::InvalidSchema
        );
        let mut stream = io::repeat(b' ').take(MAX_INVENTORY_BYTES as u64 + 20);
        assert_eq!(
            InventoryV1::from_reader(&mut stream).unwrap_err(),
            SelectionError::InvalidSchema
        );
        assert_eq!(stream.limit(), 19);
    }

    #[test]
    fn failures_are_one_json_line_with_the_contract_exit() {
        for (code, wire, exit) in [
            (SelectionError::Internal, "internal", 1),
            (SelectionError::InvalidConfig, "invalid_config", 2),
            (SelectionError::InvalidRequest, "invalid_request", 2),
            (SelectionError::InvalidSchema, "invalid_schema", 2),
            (SelectionError::Offline, "offline", 3),
            (SelectionError::DeviceLocked, "device_locked", 4),
        ] {
            let result = SelectionResultV1::from(code);
            let mut line = Vec::new();
            result.write_json_line(&mut line).unwrap();
            assert_eq!(line.last(), Some(&b'\n'));
            assert_eq!(line.iter().filter(|&&b| b == b'\n').count(), 1);
            assert_eq!(
                serde_json::from_slice::<Value>(&line).unwrap(),
                json!({"schema":1,"action":"error","code":wire})
            );
            assert_eq!(result.exit_code() as u8, exit);
        }
    }
}
