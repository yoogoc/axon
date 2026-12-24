use axon_axi::{dynamic::Codec, parse_and_validate};
use axon_events::system::*;

#[test]
fn notifications_match_standalone_axi_bodies_including_imported_enums() {
    let events = parse_and_validate(include_str!("../../../axi/axon.events.axi")).unwrap();
    let realm = parse_and_validate(include_str!("../../../axi/axon.realm.axi")).unwrap();
    let service = r#"{"key":"fs","instance":1,"generation":2}"#;
    let cases = [
        ("service/added", "ServiceAdded", service),
        ("service/removed", "ServiceRemoved", service),
        ("service/rebound", "ServiceRebound", service),
        (
            "instance/state",
            "StateChanged",
            r#"{"instance":{"id":9,"name":"net","state":"Active"},"generation":3}"#,
        ),
        (
            "patch/applied",
            "PatchApplied",
            r#"{"patch_id":18446744073709551615}"#,
        ),
        (
            "fs/mounted",
            "FsMounted",
            r#"{"path":"/","device":"dev.blk.0","filesystem":"ext4","read_only":true}"#,
        ),
        ("net/link-up", "LinkUp", r#"{"iface":"eth0"}"#),
        ("net/link-down", "LinkDown", r#"{"iface":"eth0"}"#),
        (
            "device/added",
            "DeviceAdded",
            r#"{"path":"/virtio_mmio@a003c00","compatible":"virtio,mmio","irq":78}"#,
        ),
        (
            "device/removed",
            "DeviceRemoved",
            r#"{"path":"/platform/test","compatible":"test,device","irq":null}"#,
        ),
    ];
    assert_eq!(NAMES.len(), cases.len());
    for (name, ty, json) in cases {
        let codec = Codec::for_type(&events, &[&realm], ty).unwrap();
        let mut bytes = codec.encode(json).unwrap();
        let body = Notification::decode(name, &bytes).unwrap();
        assert_eq!(body.name(), name);
        assert_eq!(body.encode().unwrap(), bytes);
        assert_eq!(codec.decode(&bytes).unwrap(), json);
        for end in 0..bytes.len() {
            assert!(Notification::decode(name, &bytes[..end]).is_err());
        }
        if ty != "PatchApplied" {
            *bytes.last_mut().unwrap() = 1;
            assert!(Notification::decode(name, &bytes).is_err());
        }
    }
    assert!(Notification::decode("unknown/name", &[0; 8]).is_err());
}
