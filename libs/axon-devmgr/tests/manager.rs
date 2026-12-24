use axon_abi::ipc::IPC_BUFFER_BYTES;
use axon_axi::{Message, dynamic::Error as WireError};
use axon_devmgr::{
    Device, DeviceTree, Error,
    manager::{Manager, wire},
};
use std::{
    pin::pin,
    task::{Context, Poll, Waker},
};

const FIRST: Device = Device {
    name: "/soc/virtio_mmio@a000200",
    compatible: "virtio,mmio",
    irq: Some(49),
};
const SECOND: Device = Device {
    name: "/soc/virtio_mmio@a000000",
    irq: Some(48),
    ..FIRST
};
const PROTOCOL: u32 = wire::PROTOCOL_ID as u32;

fn ready<F: Future>(future: F) -> F::Output {
    let Poll::Ready(result) = pin!(future).poll(&mut Context::from_waker(Waker::noop())) else {
        panic!("inventory request blocked");
    };
    result
}

fn list(tree: &DeviceTree) -> wire::ListResponse {
    let server = Manager::new(tree).unwrap();
    let request = wire::ListRequest {}.encode().unwrap();
    let bytes = ready(wire::dispatch(&server, PROTOCOL, 0, &request)).unwrap();
    wire::ListResponse::decode(&bytes).unwrap()
}

fn describe(tree: &DeviceTree, path: &str) -> wire::DescribeResponse {
    let server = Manager::new(tree).unwrap();
    let request = wire::DescribeRequest { path: path.into() }
        .encode()
        .unwrap();
    let bytes = ready(wire::dispatch(&server, PROTOCOL, 1, &request)).unwrap();
    wire::DescribeResponse::decode(&bytes).unwrap()
}

#[test]
fn dispatch_lists_in_enumeration_order_and_describes_only_exact_paths() {
    let mut tree = DeviceTree::new(2);
    assert!(list(&tree).is_empty());
    tree.enumerate(FIRST).unwrap();
    tree.enumerate(SECOND).unwrap();
    let id = u64::from(u32::MAX) + 42;
    tree.bind_driver(SECOND.name, id).unwrap();
    let expected = [
        wire::Device {
            path: FIRST.name.into(),
            compatible: FIRST.compatible.into(),
            driver_instance: None,
        },
        wire::Device {
            path: SECOND.name.into(),
            compatible: SECOND.compatible.into(),
            driver_instance: Some(id),
        },
    ];
    assert_eq!(list(&tree), expected);
    assert_eq!(list(&tree), expected);
    for device in expected {
        assert_eq!(describe(&tree, &device.path), Ok(device));
    }
    for missing in [
        "",
        FIRST.compatible,
        "virtio_mmio@a000200",
        "/soc/virtio_mmio@a000200/",
    ] {
        assert_eq!(describe(&tree, missing), Err(wire::DeviceError::NotFound));
    }
    assert_eq!(tree.find_compatible(FIRST.compatible), Some(FIRST));
}

#[test]
fn failed_bindings_and_stale_teardown_preserve_the_inventory() {
    let mut tree = DeviceTree::new(2);
    tree.enumerate(FIRST).unwrap();
    tree.enumerate(SECOND).unwrap();
    tree.bind_driver(FIRST.name, 1).unwrap();
    let before = list(&tree);
    assert_eq!(tree.bind_driver("missing", 2), Err(Error::NotFound));
    assert_eq!(tree.unbind_driver("missing", 1), Err(Error::NotFound));
    assert_eq!(
        tree.bind_driver(SECOND.name, 0),
        Err(Error::InvalidInstance)
    );
    assert_eq!(tree.bind_driver(FIRST.name, 2), Err(Error::Duplicate));
    assert_eq!(tree.bind_driver(SECOND.name, 1), Err(Error::Duplicate));
    assert_eq!(tree.enumerate(FIRST), Err(Error::Duplicate));
    assert_eq!(
        tree.unbind_driver(SECOND.name, 1),
        Err(Error::BindingMismatch)
    );
    assert_eq!(list(&tree), before);

    tree.unbind_driver(FIRST.name, 1).unwrap();
    assert_eq!(describe(&tree, FIRST.name).unwrap().driver_instance, None);
    tree.bind_driver(FIRST.name, 2).unwrap();
    assert_eq!(
        tree.unbind_driver(FIRST.name, 1),
        Err(Error::BindingMismatch)
    );
    assert_eq!(
        describe(&tree, FIRST.name).unwrap().driver_instance,
        Some(2)
    );
}

#[test]
fn manager_reports_atomic_rebind_immediately() {
    let mut tree = DeviceTree::new(1);
    tree.enumerate(FIRST).unwrap();
    tree.bind_driver(FIRST.name, 11).unwrap();
    assert_eq!(
        describe(&tree, FIRST.name).unwrap().driver_instance,
        Some(11)
    );
    tree.rebind_driver(FIRST.name, 11, 12).unwrap();
    assert_eq!(
        describe(&tree, FIRST.name).unwrap().driver_instance,
        Some(12)
    );
    assert_eq!(list(&tree)[0].driver_instance, Some(12));
}

#[test]
fn dispatch_rejects_malformed_or_misdirected_requests() {
    let tree = DeviceTree::new(0);
    let server = Manager::new(&tree).unwrap();
    for (protocol, ordinal, body, expected) in [
        (PROTOCOL ^ 1, 0, &[][..], WireError::UnknownProtocol),
        (PROTOCOL, 2, &[], WireError::UnknownMethod),
        (PROTOCOL, 0, &[1], WireError::InvalidWire),
        (PROTOCOL, 1, &[], WireError::InvalidWire),
    ] {
        assert_eq!(
            ready(wire::dispatch(&server, protocol, ordinal, body)),
            Err(expected)
        );
    }
}

#[test]
fn full_sized_reply_is_allowed_but_an_oversized_inventory_is_never_truncated() {
    // Two device slots share an aligned region. Each string gets its own tail.
    let mut tree = DeviceTree::new(3);
    const OVERHEAD: usize = wire::ListResponse::WIDTH + 2 * wire::Device::WIDTH + 3 * 8;
    let path = str::from_utf8(&[b'a'; IPC_BUFFER_BYTES - OVERHEAD]).unwrap();
    tree.enumerate(Device {
        name: path,
        compatible: "x",
        irq: None,
    })
    .unwrap();
    tree.enumerate(Device {
        name: "b",
        compatible: "y",
        irq: None,
    })
    .unwrap();
    tree.bind_driver(path, 1).unwrap();
    assert_eq!(list(&tree).encode().unwrap().len(), IPC_BUFFER_BYTES);
    assert_eq!(describe(&tree, path).unwrap().driver_instance, Some(1));
    tree.enumerate(FIRST).unwrap();
    assert!(matches!(Manager::new(&tree), Err(Error::Capacity)));
    assert_eq!(tree.len(), 3);
}
