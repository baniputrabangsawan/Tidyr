use std::io::{self, Cursor};

use tidyr_core::backend::copy_stream_with_buffer;
use tidyr_core::device::{DeviceProfile, ResourcePolicy, ScanAdmissionError};
use tidyr_core::scan::CancelFlag;

const GIB: u64 = 1024 * 1024 * 1024;

fn desktop() -> DeviceProfile {
    DeviceProfile {
        available_ram_bytes: 16 * GIB,
        low_ram: false,
        cores: 8,
        battery_percent: None,
        charging: false,
        mobile: false,
    }
}

#[test]
fn desktop_reserves_one_core_and_caps_workers() {
    for (cores, expected) in [
        (0, 1),
        (1, 1),
        (2, 1),
        (3, 2),
        (4, 3),
        (5, 4),
        (usize::MAX, 4),
    ] {
        let profile = DeviceProfile { cores, ..desktop() };
        assert_eq!(profile.resource_policy().threads, expected);
    }
}

#[test]
fn two_gib_and_unknown_memory_use_conservative_bounds() {
    for available_ram_bytes in [0, 1, 2_000_000_000, 2 * GIB] {
        let policy = DeviceProfile {
            available_ram_bytes,
            ..desktop()
        }
        .resource_policy();
        assert_eq!(policy.threads, 1);
        assert_eq!(policy.buffer_bytes, 64 * 1024);
        assert_eq!(policy.batch_size, 32);
        assert_eq!(policy.queue_capacity, 2);
    }
    let above = DeviceProfile {
        available_ram_bytes: 2 * GIB + 1,
        ..desktop()
    }
    .resource_policy();
    assert_eq!(above.threads, 4);
    assert_eq!(above.buffer_bytes, 256 * 1024);
}

#[test]
fn mobile_and_low_ram_caps_override_large_hardware_values() {
    let mobile = DeviceProfile {
        mobile: true,
        ..desktop()
    }
    .resource_policy();
    assert_eq!(mobile.threads, 2);
    assert_eq!(mobile.buffer_bytes, 256 * 1024);
    assert_eq!(mobile.batch_size, 100);
    assert_eq!(mobile.queue_capacity, 4);
    for mobile in [false, true] {
        let policy = DeviceProfile {
            low_ram: true,
            mobile,
            ..desktop()
        }
        .resource_policy();
        assert_eq!(policy.threads, 1);
        assert_eq!(policy.buffer_bytes, 64 * 1024);
        assert_eq!(policy.batch_size, 32);
    }
}

#[test]
fn memory_buffer_boundary_is_deterministic() {
    for (available_ram_bytes, expected) in [
        (8 * GIB - 1, 256 * 1024),
        (8 * GIB, 1024 * 1024),
        (u64::MAX, 1024 * 1024),
    ] {
        let policy = DeviceProfile {
            available_ram_bytes,
            ..desktop()
        }
        .resource_policy();
        assert_eq!(policy.buffer_bytes, expected);
    }
}

#[test]
fn all_resource_combinations_remain_bounded() {
    for available_ram_bytes in [0, 2 * GIB, 4 * GIB, u64::MAX] {
        for cores in [0, 1, 2, usize::MAX] {
            for low_ram in [false, true] {
                for mobile in [false, true] {
                    let profile = DeviceProfile {
                        available_ram_bytes,
                        cores,
                        low_ram,
                        mobile,
                        ..desktop()
                    };
                    let policy = ResourcePolicy::from_profile(&profile);
                    assert_eq!(policy, profile.resource_policy());
                    assert!((1..=4).contains(&policy.threads));
                    assert!((64 * 1024..=1024 * 1024).contains(&policy.buffer_bytes));
                    assert!((1..=200).contains(&policy.batch_size));
                    assert!((1..=8).contains(&policy.queue_capacity));
                    if mobile {
                        assert!(policy.threads <= 2);
                    }
                    if low_ram {
                        assert_eq!(policy.threads, 1);
                    }
                }
            }
        }
    }
}

#[test]
fn battery_admission_pauses_and_recovers_without_sticky_state() {
    for percent in [0, 1, 14] {
        let mut profile = DeviceProfile {
            battery_percent: Some(percent),
            ..desktop()
        };
        assert_eq!(
            profile.resource_policy().ensure_scan_admitted(),
            Err(ScanAdmissionError::LowBattery)
        );
        assert!(profile.resource_policy().scan_suspended);
        profile.charging = true;
        assert!(profile.resource_policy().ensure_scan_admitted().is_ok());
        profile.charging = false;
        profile.battery_percent = Some(15);
        assert!(profile.resource_policy().ensure_scan_admitted().is_ok());
        profile.battery_percent = Some(percent);
        assert_eq!(
            profile.resource_policy().ensure_scan_admitted(),
            Err(ScanAdmissionError::LowBattery)
        );
    }
    for battery_percent in [None, Some(15), Some(100)] {
        assert!(DeviceProfile {
            battery_percent,
            ..desktop()
        }
        .resource_policy()
        .ensure_scan_admitted()
        .is_ok());
    }
    assert!(ScanAdmissionError::LowBattery.to_string().contains("15%"));
}

#[test]
fn device_profile_round_trips_native_wire_fields() {
    let value = serde_json::json!({
        "available_ram_bytes": 2 * GIB,
        "low_ram": true,
        "cores": 1,
        "battery_percent": 14,
        "charging": false,
        "mobile": true
    });
    let profile: DeviceProfile = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(serde_json::to_value(profile).unwrap(), value);
    assert_eq!(
        profile.resource_policy().ensure_scan_admitted(),
        Err(ScanAdmissionError::LowBattery)
    );
}

#[test]
fn caller_owned_copy_buffers_preserve_exact_blake3() {
    let bytes = vec![0xA5; 3 * 1024 * 1024 + 7];
    let expected = blake3::hash(&bytes).to_hex().to_string();
    for size in [64 * 1024, 256 * 1024, 1024 * 1024] {
        let mut buffer = vec![0; size];
        let mut output = Vec::new();
        let result = copy_stream_with_buffer(
            &mut Cursor::new(&bytes),
            &mut output,
            &CancelFlag::new(),
            &mut buffer,
        )
        .unwrap();
        assert_eq!(result, (bytes.len() as u64, expected.clone()));
        assert_eq!(output, bytes);
    }
}

#[test]
fn invalid_copy_buffer_is_explicit_error_without_reading() {
    for size in [0, 64 * 1024 - 1, 1024 * 1024 + 1] {
        let mut source = Cursor::new(b"unchanged");
        let mut output = Vec::new();
        let mut buffer = vec![0; size];
        let error =
            copy_stream_with_buffer(&mut source, &mut output, &CancelFlag::new(), &mut buffer)
                .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(source.position(), 0);
        assert!(output.is_empty());
    }
}
