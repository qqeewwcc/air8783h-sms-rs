//! Read-only Windows device discovery for the Air8783H composite USB device.
//!
//! Discovery never opens a COM port. It asks Windows PowerShell/CIM for present
//! `Win32_SerialPort` entries whose PNP device id starts with
//! `USB\VID_19D1&PID_0001`, then applies the documented selection rule:
//! prefer the `MI_02` log interface in automatic mode; an explicitly configured
//! port must exist and is never silently replaced by another interface.

use std::io::Read;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::{DeviceDiscovery, DiscoveredPort, TransportError};

/// USB vendor/product id of the Air8783H serial interfaces.
pub const TARGET_VID_PID: &str = "VID_19D1&PID_0001";
/// Preferred composite interface used by the verified log path.
pub const PREFERRED_INTERFACE: &str = "MI_02";
/// Default timeout for PowerShell CIM discovery.
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(10);
/// Poll interval while waiting for PowerShell to exit.
const DISCOVERY_POLL_INTERVAL: Duration = Duration::from_millis(50);
/// PowerShell script used for read-only enumeration. Constant, no user input.
const DISCOVERY_SCRIPT: &str = "$ErrorActionPreference='Stop'; [Console]::OutputEncoding=[System.Text.Encoding]::UTF8; $OutputEncoding=[System.Text.Encoding]::UTF8; try { $items = @(Get-CimInstance Win32_SerialPort -ErrorAction Stop | Where-Object { $_.PNPDeviceID -match '(?i)^USB\\\\VID_19D1&PID_0001(&|\\\\|$)' } | ForEach-Object { @{ port = [string]$_.DeviceID; hardwareId = [string]$_.PNPDeviceID } }); [Console]::Out.Write((ConvertTo-Json -InputObject $items -Compress -Depth 3)) } catch { exit 1 }";

/// Check whether `hardware` matches `USB\VID_19D1&PID_0001` at a PnP token boundary.
fn matches_target_vid_pid(hardware: &str) -> bool {
    let upper = hardware.trim().to_ascii_uppercase();
    let prefix = format!("USB\\{}", TARGET_VID_PID.to_ascii_uppercase());
    match upper.strip_prefix(&prefix) {
        Some(rest) => rest.is_empty() || rest.starts_with('&') || rest.starts_with('\\'),
        None => false,
    }
}

/// Check whether `hardware` contains `MI_02` as a bounded PnP token.
fn is_preferred_interface(hardware: &str) -> bool {
    let upper = hardware.trim().to_ascii_uppercase();
    let token = PREFERRED_INTERFACE.to_ascii_uppercase();
    let mut rest = upper.as_str();
    while let Some(idx) = rest.find(&token) {
        let before = idx
            .checked_sub(1)
            .and_then(|i| rest.as_bytes().get(i).copied());
        let after = rest.as_bytes().get(idx + token.len()).copied();
        let before_ok = matches!(before, Some(b'&' | b'\\'));
        let after_ok = matches!(after, None | Some(b'&' | b'\\'));
        if before_ok && after_ok {
            return true;
        }
        rest = &rest[idx + token.len()..];
    }
    false
}

/// Validate a Windows serial port name (`COM` + positive integer).
fn is_valid_com_port(name: &str) -> bool {
    let trimmed = name.trim();
    let bytes = trimmed.as_bytes();
    if bytes.len() < 4 || !bytes[..3].eq_ignore_ascii_case(b"COM") {
        return false;
    }
    let mut value = 0u32;
    for &digit in &bytes[3..] {
        if !digit.is_ascii_digit() {
            return false;
        }
        value = value
            .saturating_mul(10)
            .saturating_add(u32::from(digit - b'0'));
    }
    value > 0
}

/// Port selection mode. Explicit mode must not fall back to another interface.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum PortSelection {
    #[default]
    Auto,
    Explicit(String),
}

/// Pick the log port from already discovered candidates.
///
/// Compatibility note: public signature is unchanged. In `Auto` mode, returns
/// `Some` only when exactly one candidate matches `MI_02`; 0 or multiple
/// `MI_02` matches return `None` instead of silently picking the wrong port.
#[must_use]
pub fn select_port(ports: &[DiscoveredPort], mode: &PortSelection) -> Option<DiscoveredPort> {
    let matching: Vec<&DiscoveredPort> = ports
        .iter()
        .filter(|port| {
            is_valid_com_port(&port.port_name)
                && port
                    .hardware_id
                    .as_deref()
                    .is_some_and(matches_target_vid_pid)
        })
        .collect();

    match mode {
        PortSelection::Auto => {
            let mut preferred = matching.iter().filter(|port| {
                port.preferred
                    || port
                        .hardware_id
                        .as_deref()
                        .is_some_and(is_preferred_interface)
            });
            let first = preferred.next()?;
            if preferred.next().is_some() {
                return None;
            }
            let mut selected = (*first).clone();
            selected.port_name = selected.port_name.trim().to_owned();
            Some(selected)
        }
        PortSelection::Explicit(name) => {
            let target = name.trim();
            if !is_valid_com_port(target) {
                return None;
            }
            let mut selected = matching
                .iter()
                .find(|port| port.port_name.trim().eq_ignore_ascii_case(target))
                .map(|port| (*port).clone())?;
            selected.port_name = selected.port_name.trim().to_owned();
            Some(selected)
        }
    }
}

/// Parse the JSON emitted by [`DISCOVERY_SCRIPT`]. Accepts either a JSON array
/// or (defensively) a single object; never includes raw hardware strings in
/// returned errors.
pub fn parse_discovery_json(output: &str) -> Result<Vec<DiscoveredPort>, TransportError> {
    let trimmed = output.trim().trim_start_matches('\u{feff}');
    if trimmed.is_empty() {
        return Err(TransportError::Discovery(
            "device enumeration returned no output".to_owned(),
        ));
    }
    let value: serde_json::Value = serde_json::from_str(trimmed)
        .map_err(|_| TransportError::Discovery("invalid device enumeration JSON".to_owned()))?;
    let entries = match value {
        serde_json::Value::Array(items) => items,
        serde_json::Value::Object(_) => vec![value],
        _ => {
            return Err(TransportError::Discovery(
                "unexpected device enumeration shape".to_owned(),
            ))
        }
    };

    let mut ports = Vec::new();
    for entry in entries {
        let Some(object) = entry.as_object() else {
            continue;
        };
        let port = object
            .get("port")
            .or_else(|| object.get("Port"))
            .or_else(|| object.get("DeviceID"))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|port| !port.is_empty());
        let Some(port) = port.filter(|p| is_valid_com_port(p)) else {
            continue;
        };
        let hardware = object
            .get("hardwareId")
            .or_else(|| object.get("HardwareId"))
            .or_else(|| object.get("PNPDeviceID"))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let Some(hardware_id) = hardware else {
            continue;
        };
        if !matches_target_vid_pid(&hardware_id) {
            continue;
        }
        let preferred = is_preferred_interface(&hardware_id);
        ports.push(DiscoveredPort::new(port, Some(hardware_id), preferred));
    }
    Ok(ports)
}

/// Production discovery implementation. Spawns `powershell.exe` without a
/// shell, with stdin nulled, stdout/stderr piped and `CREATE_NO_WINDOW`.
#[derive(Clone, Copy, Debug, Default)]
pub struct WindowsDeviceDiscovery;

impl WindowsDeviceDiscovery {
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    fn run_script(&self) -> Result<String, TransportError> {
        // Unchanged limitation (no windows-sys): cannot assign a Windows Job
        // Object to force-kill grandchild processes spawned by powershell.exe.
        #[cfg(windows)]
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        let mut command = Command::new("powershell.exe");
        command
            .arg("-NoLogo")
            .arg("-NoProfile")
            .arg("-NonInteractive")
            .arg("-Command")
            .arg(DISCOVERY_SCRIPT)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        command.creation_flags(CREATE_NO_WINDOW);

        let mut child = command.spawn().map_err(|error| {
            TransportError::Discovery(format!("failed to run enumeration: {}", error.kind()))
        })?;
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let stdout_handle = thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut reader) = stdout {
                let _ = reader.read_to_end(&mut buf);
            }
            buf
        });
        let stderr_handle = thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut reader) = stderr {
                let _ = reader.read_to_end(&mut buf);
            }
            buf
        });

        let deadline = Instant::now() + DISCOVERY_TIMEOUT;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        let _ = stdout_handle.join();
                        let _ = stderr_handle.join();
                        return Err(TransportError::Discovery(format!(
                            "device enumeration timed out after {} ms",
                            DISCOVERY_TIMEOUT.as_millis()
                        )));
                    }
                    thread::sleep(DISCOVERY_POLL_INTERVAL);
                }
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(TransportError::Discovery(format!(
                        "failed while waiting for enumeration: {}",
                        error.kind()
                    )));
                }
            }
        };
        let stdout_bytes = stdout_handle.join().unwrap_or_default();
        let _ = stderr_handle.join();

        if !status.success() {
            // Never propagate raw stderr: it may contain device identifiers.
            return Err(TransportError::Discovery(format!(
                "device enumeration exited with status {}",
                status.code().unwrap_or(-1)
            )));
        }
        String::from_utf8(stdout_bytes).map_err(|_| {
            TransportError::Discovery("device enumeration emitted non-UTF-8 output".to_owned())
        })
    }
}

impl DeviceDiscovery for WindowsDeviceDiscovery {
    fn discover(&self) -> Result<Vec<DiscoveredPort>, TransportError> {
        parse_discovery_json(&self.run_script()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn port(name: &str, mi: Option<&str>) -> DiscoveredPort {
        let hardware = mi.map(|mi| format!("USB\\VID_19D1&PID_0001&{mi}\\7&00000000&0&0002"));
        DiscoveredPort::new(name, hardware, mi == Some("MI_02"))
    }

    #[test]
    fn parses_powershell_json_array_and_single_object() {
        let output = r#"[{"hardwareId":"USB\\VID_19D1\u0026PID_0001\u0026MI_02\\7\u002617910EBA\u00260\u00260002","port":"COM3"},{"hardwareId":"USB\\VID_19D1\u0026PID_0001\u0026MI_04\\x","port":"COM5"},{"hardwareId":"USB\\OTHER&VID_0000\\x","port":"COM9"}]"#;
        let ports = parse_discovery_json(output).unwrap();
        assert_eq!(ports.len(), 2);
        assert_eq!(ports[0].port_name, "COM3");
        assert!(ports[0].preferred);
        assert_eq!(ports[1].port_name, "COM5");
        assert!(!ports[1].preferred);

        let single = r#"{"hardwareId":"USB\\VID_19D1&PID_0001&MI_02\\x","port":"COM7"}"#;
        let ports = parse_discovery_json(single).unwrap();
        assert_eq!(ports.len(), 1);
        assert_eq!(ports[0].port_name, "COM7");
        assert!(ports[0].preferred);
        assert_eq!(
            ports[0].hardware_id.as_deref(),
            Some(r"USB\VID_19D1&PID_0001&MI_02\x")
        );

        assert_eq!(parse_discovery_json("[]").unwrap(), Vec::new());
        assert!(parse_discovery_json("").is_err());
        assert!(parse_discovery_json("not json").is_err());
    }

    #[test]
    fn auto_prefers_mi02_over_other_composite_interfaces() {
        let ports = vec![
            port("COM4", Some("MI_06")),
            port("COM5", Some("MI_04")),
            port("COM3", Some("MI_02")),
        ];
        let selected = select_port(&ports, &PortSelection::Auto).unwrap();
        assert_eq!(selected.port_name, "COM3");
        assert!(selected.preferred);

        let no_preferred = vec![port("COM4", Some("MI_06")), port("COM5", Some("MI_04"))];
        // Updated expectation: Auto no longer falls back to a non-MI_02 port.
        assert!(select_port(&no_preferred, &PortSelection::Auto).is_none());
        assert!(select_port(&[], &PortSelection::Auto).is_none());
    }

    #[test]
    fn auto_rejects_multiple_mi02_and_missing_hardware_id() {
        let dup = vec![port("COM3", Some("MI_02")), port("COM7", Some("MI_02"))];
        assert!(select_port(&dup, &PortSelection::Auto).is_none());

        let missing_hw = vec![DiscoveredPort::new("COM3", None, true)];
        assert!(select_port(&missing_hw, &PortSelection::Auto).is_none());
        assert!(select_port(&missing_hw, &PortSelection::Explicit("COM3".to_owned())).is_none());
    }

    #[test]
    fn parse_rejects_missing_hw_bad_boundary_and_invalid_com_names() {
        let output = r#"[
            {"port":" COM3 ","hardwareId":"USB\\VID_19D1&PID_0001&MI_02\\x"},
            {"port":"COM4"},
            {"port":"COM5","hardwareId":"USB\\VID_19D1&PID_00012&MI_02\\x"},
            {"port":"COM6","hardwareId":"USB\\VID_19D1&PID_0001&MI_020\\x"},
            {"port":"COM0","hardwareId":"USB\\VID_19D1&PID_0001&MI_02\\x"},
            {"port":"COM3X","hardwareId":"USB\\VID_19D1&PID_0001&MI_02\\x"}
        ]"#;
        let ports = parse_discovery_json(output).unwrap();
        assert_eq!(ports.len(), 2);
        assert_eq!(ports[0].port_name, "COM3");
        assert!(ports[0].preferred);
        assert_eq!(ports[1].port_name, "COM6");
        assert!(!ports[1].preferred);
    }

    #[test]
    fn explicit_port_trims_and_validates_com_name() {
        let ports = vec![port(" COM4 ", Some("MI_06"))];
        assert_eq!(
            select_port(&ports, &PortSelection::Explicit(" com4 ".to_owned()))
                .unwrap()
                .port_name,
            "COM4"
        );
        assert!(select_port(&ports, &PortSelection::Explicit("COM0".to_owned())).is_none());
        assert!(select_port(&ports, &PortSelection::Explicit("LPT1".to_owned())).is_none());
        assert!(select_port(&ports, &PortSelection::Explicit("中文".to_owned())).is_none());
        assert!(!is_valid_com_port("中中"));
    }

    #[test]
    fn explicit_port_must_exist_and_is_never_substituted() {
        let ports = vec![port("COM3", Some("MI_02")), port("COM4", Some("MI_06"))];
        let explicit = PortSelection::Explicit("com4".to_owned());
        assert_eq!(select_port(&ports, &explicit).unwrap().port_name, "COM4");
        let missing = PortSelection::Explicit("COM9".to_owned());
        assert!(select_port(&ports, &missing).is_none());
    }

    #[test]
    fn windows_discovery_read_only_smoke() {
        // Read-only enumeration only; never opens a COM port. If Windows CIM is
        // unavailable the call must return a sanitised Discovery error.
        let result = WindowsDeviceDiscovery::new().discover();
        match result {
            Ok(ports) => {
                assert!(ports.iter().all(|port| port.port_name.starts_with("COM")));
                if let Some(selected) = select_port(&ports, &PortSelection::Auto) {
                    if ports.iter().any(|port| port.preferred) {
                        assert!(selected.preferred);
                    }
                }
            }
            Err(TransportError::Discovery(_)) => {}
            Err(other) => panic!("unexpected discovery error: {other}"),
        }
    }
}
