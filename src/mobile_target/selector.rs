use std::collections::HashMap;

use super::config::{EffectiveConfig, Target};
use super::schema::{
    DeviceRecord, DeviceState, ExitCode, InventoryV1, Platform, Provider, SelectedDevice,
    SelectionError, SelectionResultV1, Transport,
};

/// Decide from a resolved request and a single snapshot. No resource is acquired.
pub fn select_target(
    config: &EffectiveConfig,
    inventory: &InventoryV1,
) -> (SelectionResultV1, ExitCode) {
    let result = match choose(config, inventory) {
        Ok(device) => {
            let selected = SelectedDevice {
                schema: 1,
                host_id: inventory.host_id.clone(),
                revision: inventory.revision,
                device_id: device.id.clone(),
                resource_id: device.resource_id.clone(),
                boot_timeout_seconds: config.boot_timeout_seconds,
            };
            if device.state == DeviceState::Stopped {
                SelectionResultV1::Boot(selected)
            } else {
                SelectionResultV1::Use(selected)
            }
        }
        Err(error) => error.into(),
    };
    let exit = result.exit_code();
    (result, exit)
}

fn matches_request(config: &EffectiveConfig, device: &DeviceRecord) -> bool {
    if device.platform != config.platform
        || config.provider.is_some_and(|p| p != device.provider)
        || config.model.as_ref().is_some_and(|m| m != &device.model)
        || config.serial.is_some() && config.serial.as_deref() != device.serial()
        || config.avd.is_some() && config.avd != device.avd
        || config.simulator.is_some() && config.simulator != device.udid
    {
        return false;
    }
    let target_matches = match config.target {
        Target::Auto => true,
        Target::Physical => device.provider == Provider::Adb,
        Target::Emulator => device.provider == Provider::Avd,
        Target::Worker => device.provider == Provider::Worker,
        Target::Simulator => device.provider == Provider::X86sim,
    };
    // Explicit USB is already restricted to the ADB provider above.
    let avd_fallback = config.target == Target::Auto
        && config.transport == Transport::Usb
        && config.serial.is_none()
        && config.model.is_none()
        && device.provider == Provider::Avd;
    target_matches
        && (config.transport == Transport::Auto
            || config.transport == device.transport
            || avd_fallback)
}

fn iphone_model(model: &str) -> bool {
    let Some(name) = model.strip_prefix("iPhone ") else {
        return false;
    };
    let (generation, variant) = name.split_once(' ').unwrap_or((name, ""));
    if generation == "SE" {
        return matches!(variant, "" | "(2nd generation)" | "(3rd generation)");
    }
    let number = generation.strip_suffix('e').unwrap_or(generation);
    (matches!(generation, "X" | "XR" | "XS")
        || matches!(number.as_bytes().first(), Some(b'1'..=b'9'))
            && number.bytes().all(|b| b.is_ascii_digit()))
        && matches!(variant, "" | "mini" | "Plus" | "Pro" | "Max" | "Pro Max")
}

fn supported_simulator(device: &DeviceRecord) -> bool {
    // Inventory validation binds x86sim to simulator, x86_64 and a UDID.
    // A runtime must identify a build (e.g. 22A3354), not firmware or an OS label.
    let Some(runtime) = device.runtime.as_deref() else {
        return false;
    };
    let train = runtime.trim_start_matches(|c: char| c.is_ascii_digit());
    let Some(build) = train.strip_prefix(|c: char| c.is_ascii_uppercase()) else {
        return false;
    };
    let digits = build
        .strip_suffix(|c: char| c.is_ascii_lowercase())
        .unwrap_or(build);
    iphone_model(&device.model)
        && train.len() < runtime.len()
        && !digits.is_empty()
        && digits.bytes().all(|b| b.is_ascii_digit())
}

fn rejection(device: &DeviceRecord) -> Option<(u8, SelectionError)> {
    if device.locked {
        Some((0, SelectionError::DeviceLocked))
    } else if device.busy {
        Some((1, SelectionError::DeviceBusy))
    } else if !device.authorized || device.state == DeviceState::Unauthorized {
        Some((2, SelectionError::Unauthorized))
    } else if device.state == DeviceState::Offline {
        Some((3, SelectionError::Offline))
    } else if device.state == DeviceState::Unavailable
        || !device.blockers.is_empty()
        || device.platform == Platform::Ios && !supported_simulator(device)
    {
        Some((4, SelectionError::Unavailable))
    } else {
        None
    }
}

fn choose<'a>(
    config: &EffectiveConfig,
    inventory: &'a InventoryV1,
) -> Result<&'a DeviceRecord, SelectionError> {
    inventory.validate()?;
    if !inventory.complete {
        return Err(SelectionError::InventoryIncomplete);
    }
    let preferences: HashMap<_, _> = config
        .prefer_serials
        .iter()
        .enumerate()
        .map(|(index, serial)| (serial.as_str(), index))
        .collect();
    let mut best: Option<(_, &DeviceRecord)> = None;
    let mut tie = None;
    let mut failure = None;
    for device in inventory
        .devices
        .iter()
        .filter(|d| matches_request(config, d))
    {
        // A locked phone cannot displace an eligible phone, but must prevent
        // virtual fallback. Ignore routes independently blocked for other reasons.
        let locked_phone = device.provider == Provider::Adb
            && device.locked
            && device.authorized
            && !device.busy
            && device.state == DeviceState::Running
            && device.blockers.iter().all(|b| b == "device_locked");
        if !locked_phone && let Some((priority, error)) = rejection(device) {
            if failure.is_none_or(|(previous, _)| priority < previous) {
                failure = Some((priority, error));
            }
            continue;
        }
        let preference = device.serial().and_then(|s| preferences.get(s)).copied();
        let rank = (
            device.provider != Provider::Adb,
            locked_phone,
            preference.unwrap_or(usize::MAX),
            device.state == DeviceState::Stopped,
            device.provider == Provider::Worker,
            device.state == DeviceState::Stopped
                && device.avd.as_deref() != Some(config.avd_name()),
        );
        if let Some((best_rank, current)) = best {
            if rank > best_rank {
                continue;
            }
            if rank == best_rank {
                // validate() verified the key against hardwareId. USB only
                // breaks a tie within that key, never between two phones.
                if device.resource_id != current.resource_id {
                    tie = Some(SelectionError::AmbiguousTarget);
                    continue;
                }
                if tie == Some(SelectionError::AmbiguousTarget) {
                    continue;
                }
                if device.transport == current.transport {
                    tie = Some(SelectionError::IdentityConflict);
                    continue;
                }
                if current.transport == Transport::Usb {
                    continue;
                }
            }
        }
        best = Some((rank, device));
        tie = None;
    }
    if let Some((_, device)) = best {
        // Locked phones only block fallback; none is a selectable candidate.
        if device.locked {
            return Err(SelectionError::DeviceLocked);
        }
        return tie.map_or(Ok(device), Err);
    }
    if let Some((_, error)) = failure {
        return Err(error);
    }
    if config.serial.is_some()
        || config.model.is_some()
        || config.avd.is_some()
        || config.simulator.is_some()
        || matches!(config.target, Target::Physical | Target::Emulator)
    {
        Err(SelectionError::TargetNotFound)
    } else {
        Err(SelectionError::Unavailable)
    }
}
