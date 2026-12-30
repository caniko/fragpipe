use fragpipe::mobile_target;

use mobile_target::config::{CliOverrides, EffectiveConfig, MobileConfig};
use mobile_target::schema::{InventoryV1, Platform, SelectionError, SelectionResultV1};
use mobile_target::selector::select_target;
use serde_json::{Value, json};

fn fixture() -> Value {
    serde_json::from_str(include_str!("fixtures/mobile_target_v1.json")).unwrap()
}

fn snapshot(ids: &[&str]) -> InventoryV1 {
    let mut inventory: InventoryV1 = serde_json::from_value(fixture()["inventory"].take()).unwrap();
    inventory.devices.retain(|d| ids.contains(&d.id.as_str()));
    assert_eq!(inventory.devices.len(), ids.len());
    inventory
}

fn resolve(platform: Platform, flags: Value) -> EffectiveConfig {
    let cli = serde_json::from_value(flags).unwrap();
    EffectiveConfig::resolve(platform, MobileConfig::default(), cli).unwrap()
}

fn android(flags: Value) -> EffectiveConfig {
    resolve(Platform::Android, flags)
}

fn ios(flags: Value) -> EffectiveConfig {
    resolve(Platform::Ios, flags)
}

fn success(config: &EffectiveConfig, inventory: &InventoryV1, action: &str, id: &str) {
    let (result, exit) = select_target(config, inventory);
    let device = inventory.devices.iter().find(|d| d.id == id).unwrap();
    assert_eq!(
        serde_json::to_value(result).unwrap(),
        json!({"schema":1, "action":action, "hostId":inventory.host_id,
            "revision":inventory.revision, "deviceId":id, "resourceId":device.resource_id,
            "bootTimeoutSeconds":config.boot_timeout_seconds})
    );
    assert_eq!(exit as u8, 0);
}

fn failure(config: &EffectiveConfig, inventory: &InventoryV1, code: &str, expected_exit: u8) {
    let (result, exit) = select_target(config, inventory);
    assert_eq!(
        serde_json::to_value(result).unwrap(),
        json!({"schema":1, "action":"error", "code":code})
    );
    assert_eq!(exit as u8, expected_exit);
}

#[test]
fn thread_zero_golden_decisions() {
    let fixture = fixture();
    for case in fixture["cases"].as_array().unwrap() {
        let mut inventory = fixture["inventory"].clone();
        if let Some(fields) = case["inventoryOverride"].as_object() {
            inventory.as_object_mut().unwrap().extend(fields.clone());
        }
        let inventory = serde_json::from_value(inventory).unwrap();
        let platform = serde_json::from_value(case["platform"].clone()).unwrap();
        let config = case
            .get("config")
            .map(|v| serde_json::from_value(v.clone()).unwrap())
            .unwrap_or_default();
        let mut flags = case["selection"].clone();
        flags.as_object_mut().unwrap().remove("policy");
        let mut cli: CliOverrides = serde_json::from_value(flags).unwrap();
        // Replay the contract's timeout, not the loader's newer iOS default.
        if platform == Platform::Ios && cli.boot_timeout_seconds.is_none() {
            cli.boot_timeout_seconds = Some(120);
        }
        let (result, exit) = match EffectiveConfig::resolve(platform, config, cli) {
            Ok(config) => select_target(&config, &inventory),
            Err(error) => (SelectionResultV1::from(error), error.exit_code()),
        };
        assert_eq!(
            serde_json::to_value(result).unwrap(),
            case["expected"],
            "{}",
            case["name"]
        );
        assert_eq!(exit as u8, case["exit"], "{}", case["name"]);
    }
}

#[test]
fn single_usb_phone_beats_running_avd() {
    let mut inventory = snapshot(&["usb42", "emu35"]);
    running_avd(&mut inventory);
    inventory.revision = 42;
    success(&android(json!({})), &inventory, "use", "usb42");
}

#[test]
fn serial_preference_precedes_provider_but_not_lock_blocking() {
    let preferred = android(json!({
        "transport": "auto",
        "preferSerials": ["emulator-5556", "USB42"]
    }));
    let unranked = android(json!({"transport":"auto", "preferSerials":[]}));
    let mut inventory = snapshot(&["usb42", "emu35"]);
    running_avd(&mut inventory);
    for _ in 0..2 {
        success(&preferred, &inventory, "use", "emu35");
        success(&unranked, &inventory, "use", "usb42");
        inventory.devices.reverse();
    }
    inventory.devices[0].locked = true;
    failure(&preferred, &inventory, "device_locked", 4);
    inventory.devices.reverse();
    failure(&preferred, &inventory, "device_locked", 4);
}

#[test]
fn unauthorized_offline_and_unsupported_routes_do_not_block_auto() {
    let mut inventory = snapshot(&["usb42", "usb46", "usb47", "emu35"]);
    inventory.devices[0].blockers.push("unsupported".into());
    let auto = android(json!({}));
    success(&auto, &inventory, "boot", "emu35");
    inventory.devices.pop();
    failure(&auto, &inventory, "unauthorized", 3);
    inventory.devices.reverse();
    failure(&auto, &inventory, "unauthorized", 3);
}

#[test]
fn two_phones_of_the_same_model_require_a_unique_preference() {
    let mut inventory = snapshot(&["usb42", "usb43", "emu35"]);
    inventory.devices[1].model = "Pixel 8".into();
    let preferred = android(json!({"preferSerials":["absent", "USB43", "USB42"]}));
    for _ in 0..2 {
        failure(&android(json!({})), &inventory, "ambiguous_target", 4);
        success(&preferred, &inventory, "use", "usb43");
        inventory.devices.reverse();
    }
}

#[test]
fn usb_only_breaks_ties_for_the_same_hardware() {
    let mut inventory = snapshot(&["wifi42", "usb42"]);
    let both = android(json!({"transport":"auto"}));
    for _ in 0..2 {
        success(&both, &inventory, "use", "usb42");
        let wifi = android(json!({"transport":"wifi"}));
        success(&wifi, &inventory, "use", "wifi42");
        inventory.devices.reverse();
    }
    inventory.devices[0].transport = mobile_target::schema::Transport::Usb;
    failure(&both, &inventory, "identity_conflict", 4);
    inventory.devices[0].hardware_id = Some("other".into());
    failure(&both, &inventory, "invalid_schema", 2);
}

#[test]
fn resolved_transport_distinguishes_wireless_from_usb_only() {
    let mut inventory = snapshot(&["wifi42", "emu35"]);
    let usb_only = android(json!({"transport":"usb", "target":"physical"}));
    failure(&usb_only, &inventory, "unavailable", 3);
    let serial = android(json!({"transport":"auto", "serial":"192.0.2.42:5555"}));
    success(&serial, &inventory, "use", "wifi42");
    inventory.devices[0].locked = true;
    let auto = android(json!({"transport":"auto"}));
    failure(&auto, &inventory, "device_locked", 4);
}

#[test]
fn locked_phones_block_fallback_without_creating_a_selection_tie() {
    let auto = android(json!({}));
    for ids in [&["usb42", "usb43"][..], &["usb42", "usb43", "emu35"]] {
        let mut inventory = snapshot(ids);
        inventory.devices[0].locked = true;
        inventory.devices[1].locked = true;
        failure(&auto, &inventory, "device_locked", 4);
        inventory.devices.reverse();
        failure(&auto, &inventory, "device_locked", 4);
        inventory.devices.last_mut().unwrap().locked = false;
        success(&auto, &inventory, "use", "usb42");
    }
}

#[test]
fn locked_phone_never_falls_through_to_an_avd() {
    let mut inventory = snapshot(&["usb44", "emu35"]);
    failure(&android(json!({})), &inventory, "device_locked", 4);
    running_avd(&mut inventory);
    inventory.devices.reverse();
    failure(&android(json!({})), &inventory, "device_locked", 4);
    let exact = android(json!({"serial":"USB44"}));
    failure(&exact, &inventory, "device_locked", 4);
}

fn running_avd(inventory: &mut InventoryV1) {
    let device = inventory
        .devices
        .iter_mut()
        .find(|d| d.id == "emu35")
        .unwrap();
    let mut data = serde_json::to_value(&*device).unwrap();
    data["state"] = json!("running");
    data["serial"] = json!("emulator-5556");
    *device = serde_json::from_value(data).unwrap();
}

#[test]
fn reuse_a_running_avd_or_boot_a_stopped_avd() {
    let mut inventory = snapshot(&["emu35"]);
    let auto = android(json!({}));
    success(&auto, &inventory, "boot", "emu35");
    let mut other = serde_json::to_value(&inventory.devices[0]).unwrap();
    other["id"] = json!("second");
    other["avd"] = json!("Second");
    other["resourceId"] = json!("avd:lab1:Second");
    inventory
        .devices
        .push(serde_json::from_value(other).unwrap());
    failure(&auto, &inventory, "ambiguous_target", 4);
    running_avd(&mut inventory);
    success(&auto, &inventory, "use", "emu35");
    let exact = android(json!({"avd":"Second"}));
    success(&exact, &inventory, "boot", "second");
}

#[test]
fn explicit_misses_never_substitute_another_target() {
    for (flags, ids) in [
        (json!({"serial":"absent"}), &["usb42", "emu35"][..]),
        (json!({"model":"pixel 8"}), &["usb42", "emu35"]),
        (json!({"avd":"missing"}), &["usb42", "emu35"]),
    ] {
        failure(&android(flags), &snapshot(ids), "target_not_found", 4);
    }
}

#[test]
fn missing_device_class_is_unavailable_without_an_identity_filter() {
    let empty = snapshot(&[]);
    for (target, ids) in [
        ("physical", &["emu35"][..]),
        ("emulator", &["usb42", "worker1"]),
    ] {
        let request = android(json!({"target":target}));
        failure(&request, &empty, "unavailable", 3);
        failure(&request, &snapshot(ids), "unavailable", 3);
    }
}

#[test]
fn busy_worker_and_active_reservation_are_excluded() {
    let mut inventory = snapshot(&["usb42", "emu35", "worker1"]);
    inventory.devices[0].blockers.push("reserved".into());
    inventory.devices[2].busy = true;
    let auto = android(json!({"transport":"auto"}));
    let worker = android(json!({"target":"worker"}));
    let phone = android(json!({"serial":"USB42"}));
    success(&auto, &inventory, "boot", "emu35");
    failure(&worker, &inventory, "device_busy", 4);
    failure(&phone, &inventory, "unavailable", 3);
}

#[test]
fn incomplete_inventory_preempts_exact_matches_on_both_platforms() {
    let mut inventory = snapshot(&["usb42", "sim15"]);
    inventory.complete = false;
    for request in [android(json!({"serial":"USB42"})), ios(json!({}))] {
        failure(&request, &inventory, "inventory_incomplete", 4);
    }
}

#[test]
fn simulator_pin_precedes_running_then_stopped_and_ties_fail() {
    use mobile_target::schema::DeviceState;
    let mut inventory = snapshot(&["sim15", "sim14"]);
    let auto = ios(json!({}));
    success(&auto, &inventory, "boot", "sim15");
    let pin = ios(json!({"simulator":inventory.devices[0].udid}));
    inventory.devices[1].blockers.clear();
    inventory.devices[1].state = DeviceState::Stopped;
    failure(&auto, &inventory, "ambiguous_target", 4);
    inventory.devices[1].state = DeviceState::Running;
    success(&auto, &inventory, "use", "sim14");
    success(&pin, &inventory, "boot", "sim15");
    inventory.devices[0].state = DeviceState::Running;
    failure(&auto, &inventory, "ambiguous_target", 4);
    inventory.devices.remove(0);
    failure(&pin, &inventory, "target_not_found", 4);
}

#[test]
fn ios_rejects_non_simulator_routes_firmware_and_unsupported_models() {
    use mobile_target::schema::{DeviceKind, Provider};
    let mut inventory = snapshot(&["sim15"]);
    let auto = ios(json!({}));
    inventory.devices[0].kind = DeviceKind::Physical;
    failure(&auto, &inventory, "invalid_schema", 2);
    inventory.devices[0].kind = DeviceKind::Simulator;
    inventory.devices[0].provider = Provider::Adb;
    failure(&auto, &inventory, "invalid_schema", 2);
    inventory.devices[0].provider = Provider::X86sim;
    inventory.devices[0].runtime = None;
    failure(&auto, &inventory, "invalid_schema", 2);
    for label in ["retail", "iOS 18", "iPhone.ipsw", "22A3354retail"] {
        inventory.devices[0].runtime = Some(label.into());
        failure(&auto, &inventory, "unavailable", 3);
    }
    inventory.devices[0].runtime = Some("22A3354a".into());
    inventory.devices[0].model = "iPhone 15 Pro Max".into();
    success(&auto, &inventory, "boot", "sim15");
    for model in ["iPad Pro", "iPhone Unsupported", "iPhone 15 Unsupported"] {
        inventory.devices[0].model = model.into();
        failure(&auto, &inventory, "unavailable", 3);
    }
}

#[test]
fn invalid_schema_and_config_exit_two() {
    let mut inventory = snapshot(&["usb42"]);
    inventory.schema = 2;
    failure(&android(json!({})), &inventory, "invalid_schema", 2);
    let error = MobileConfig::parse("schema=1\n[android]\nbootTimeoutSeconds=0").unwrap_err();
    assert_eq!(error, SelectionError::InvalidConfig);
    assert_eq!(error.exit_code() as u8, 2);
}

#[test]
fn explicit_usb_never_boots_an_avd() {
    let inventory = snapshot(&["emu35"]);
    for (config, flags) in [
        (MobileConfig::default(), json!({"transport":"usb"})),
        (
            MobileConfig::parse("schema=1\n[android]\ntransport='usb'").unwrap(),
            json!({}),
        ),
    ] {
        let overrides = serde_json::from_value(flags).unwrap();
        let request = EffectiveConfig::resolve(Platform::Android, config, overrides).unwrap();
        failure(&request, &inventory, "unavailable", 3);
    }
}

#[test]
fn cli_separates_json_from_diagnostics() {
    let root = tempfile::tempdir().unwrap();
    let invoke = |args: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_fragpipe"))
            .env("XDG_CONFIG_HOME", root.path())
            .arg("mobile-target")
            .args(args)
            .arg("--json")
            .output()
            .unwrap()
    };
    for args in [&["--unknown"][..], &["--platform", "bogus"], &[]] {
        let output = invoke(args);
        assert_eq!(output.status.code(), Some(2));
        assert!(!output.stderr.is_empty());
        assert_eq!(
            serde_json::from_slice::<Value>(&output.stdout).unwrap(),
            json!({"schema":1,"action":"error","code":"invalid_request"})
        );
    }
    let output = invoke(&[
        "--inventory",
        "tests/fixtures/mobile_target_v1.json",
        "--serial",
        "USB42",
    ]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(output.stderr.is_empty());
    let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(reply["action"], "use");
    assert_eq!(reply["deviceId"], "usb42");
}

#[test]
fn broken_stderr_does_not_prevent_json_argument_errors() {
    for command in ["mobile-target", "mobile-lease"] {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_fragpipe"))
            .args([command, "--json"])
            .stderr(writer)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2));
        let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(reply["code"], "invalid_request");
    }
}
