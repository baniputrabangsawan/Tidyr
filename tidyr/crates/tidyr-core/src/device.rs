//! Platform facts and deterministic, bounded scan resource limits.
//!
//! Zero available RAM means unavailable telemetry, not observed zero hardware.
//! It deliberately selects the same conservative limits as a low-memory device.

use serde::{Deserialize, Serialize};

const GIB: u64 = 1024 * 1024 * 1024;
pub const MIN_BUFFER_BYTES: usize = 64 * 1024;
pub const MAX_BUFFER_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceProfile {
    /// Currently available physical memory, or zero when the platform cannot report it.
    pub available_ram_bytes: u64,
    pub low_ram: bool,
    /// Available logical processors; zero is treated conservatively as one.
    pub cores: usize,
    pub battery_percent: Option<u8>,
    /// Also true while connected to external power with a full battery.
    pub charging: bool,
    pub mobile: bool,
}

impl DeviceProfile {
    pub fn resource_policy(&self) -> ResourcePolicy {
        ResourcePolicy::from_profile(self)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResourcePolicy {
    pub threads: usize,
    /// Per-worker reusable streaming buffer, never a whole-file allocation.
    pub buffer_bytes: usize,
    pub batch_size: usize,
    /// Number of batches permitted to wait for workers.
    pub queue_capacity: usize,
    pub scan_suspended: bool,
}

impl ResourcePolicy {
    pub fn from_profile(profile: &DeviceProfile) -> Self {
        let constrained = profile.low_ram || profile.available_ram_bytes <= 2 * GIB;
        let mut threads = profile.cores.saturating_sub(1).clamp(1, 4);
        if profile.mobile {
            threads = threads.min(2);
        }
        if constrained {
            threads = 1;
        }
        let buffer_bytes = if constrained {
            MIN_BUFFER_BYTES
        } else if profile.mobile || profile.available_ram_bytes < 8 * GIB {
            256 * 1024
        } else {
            MAX_BUFFER_BYTES
        };
        let batch_size = if constrained {
            32
        } else if profile.mobile {
            100
        } else {
            200
        };
        Self {
            threads,
            buffer_bytes,
            batch_size,
            queue_capacity: threads * 2,
            scan_suspended: !profile.charging
                && profile.battery_percent.is_some_and(|percent| percent < 15),
        }
    }

    /// Check before accepting a scan. Re-sample platform facts for each new scan
    /// so plugging in or recovering battery charge immediately permits admission.
    pub fn ensure_scan_admitted(&self) -> Result<(), ScanAdmissionError> {
        if self.scan_suspended {
            Err(ScanAdmissionError::LowBattery)
        } else {
            Ok(())
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ScanAdmissionError {
    #[error("Scan paused: battery below 15% and not charging. Connect power or charge to at least 15% before starting a new scan.")]
    LowBattery,
}

/// Linux exposes available (rather than merely free) memory near the start of
/// meminfo. Bound the telemetry read even if the supplied reader is unexpected.
#[cfg(target_os = "linux")]
pub(crate) fn linux_available_ram(reader: &mut dyn std::io::Read) -> Option<u64> {
    let mut bytes = [0; 4096];
    let mut length = 0;
    while length < bytes.len() {
        match reader.read(&mut bytes[length..]) {
            Ok(0) => break,
            Ok(count) => length += count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
    let text = std::str::from_utf8(&bytes[..length]).ok()?;
    for line in text.lines() {
        let Some(value) = line.strip_prefix("MemAvailable:") else {
            continue;
        };
        let mut fields = value.split_ascii_whitespace();
        let kib = fields.next()?.parse::<u64>().ok()?;
        if fields.next()? != "kB" || fields.next().is_some() {
            return None;
        }
        return kib.checked_mul(1024);
    }
    None
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::linux_available_ram;
    use std::io::{self, Cursor, Read};

    #[test]
    fn meminfo_reports_available_not_total_or_free() {
        let bytes = b"MemTotal: 16777216 kB\nMemFree: 64 kB\nMemAvailable: 2097152 kB\n";
        assert_eq!(
            linux_available_ram(&mut Cursor::new(bytes)),
            Some(2 * 1024 * 1024 * 1024)
        );
    }

    #[test]
    fn missing_malformed_and_overflowing_telemetry_is_unknown() {
        for bytes in [
            "MemFree: 1 kB\n",
            "MemAvailable: unknown kB\n",
            "MemAvailable: 1 MB\n",
            "MemAvailable: 18446744073709551615 kB\n",
            "MemAvailable: 1 kB extra\n",
        ] {
            assert_eq!(linux_available_ram(&mut Cursor::new(bytes)), None);
        }
    }

    struct EndlessReader {
        read_bytes: usize,
    }

    impl Read for EndlessReader {
        fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
            output.fill(b' ');
            self.read_bytes += output.len();
            Ok(output.len())
        }
    }

    #[test]
    fn telemetry_read_is_bounded() {
        let mut reader = EndlessReader { read_bytes: 0 };
        assert_eq!(linux_available_ram(&mut reader), None);
        assert_eq!(reader.read_bytes, 4096);
    }
}
