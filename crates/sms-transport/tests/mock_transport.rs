use sms_transport::{
    DeviceDiscovery, DiscoveredPort, LogSource, MockDeviceDiscovery, MockLogSource, TransportError,
};

#[test]
fn mock_log_source_scripts_lines_errors_and_sticky_eof() {
    let mut source = MockLogSource::new(["line-one", "line-two"]);
    source.push_error(TransportError::Io("synthetic disconnect".to_owned()));
    source.push_line("after-error");
    assert_eq!(source.remaining(), 4);

    assert_eq!(source.next_line().unwrap(), Some(b"line-one".to_vec()));
    assert_eq!(source.next_line().unwrap(), Some(b"line-two".to_vec()));
    assert_eq!(
        source.next_line(),
        Err(TransportError::Io("synthetic disconnect".to_owned()))
    );
    assert_eq!(source.next_line().unwrap(), Some(b"after-error".to_vec()));
    assert_eq!(source.next_line().unwrap(), None);
    assert_eq!(source.remaining(), 0);
    assert_eq!(source.next_line().unwrap(), None);
}

#[test]
fn mock_log_source_preserves_non_utf8_raw_bytes() {
    let mut source = MockLogSource::empty();
    source.push_line(vec![0xff, 0xfe, b'A']);
    assert_eq!(source.next_line().unwrap(), Some(vec![0xff, 0xfe, b'A']));
    assert_eq!(source.next_line().unwrap(), None);
}

#[test]
fn mock_device_discovery_can_change_ports_and_failures() {
    let mut discovery = MockDeviceDiscovery::default();
    assert_eq!(discovery.discover().unwrap(), Vec::new());

    let preferred = DiscoveredPort::new(
        "COM3",
        Some("USB\\VID_19D1&PID_0001&MI_02".to_owned()),
        true,
    );
    discovery.set_available(vec![preferred.clone()]);
    assert_eq!(discovery.discover().unwrap(), vec![preferred]);

    let error = TransportError::Discovery("synthetic access denied".to_owned());
    discovery.set_failure(error.clone());
    assert_eq!(discovery.discover(), Err(error));

    let failing = MockDeviceDiscovery::failing(TransportError::Discovery("busy".to_owned()));
    assert!(failing.discover().is_err());
}
