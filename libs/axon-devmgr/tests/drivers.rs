#[path = "../driver_manifest.rs"]
mod driver_manifest;

use axon_devmgr::{Device, DeviceTree, Error, MatchedTransport, Resource};
use axon_virtio::{
    RegisterIo, Transport,
    drivers::{BLOCK_DEVICE_ID, CONSOLE_DEVICE_ID, NET_DEVICE_ID, RNG_DEVICE_ID},
    mmio,
};
use driver_manifest::compile;

const BLOCK: &str = include_str!("../drivers/virtio-blk.toml");

#[test]
fn compiler_rejects_missing_malformed_and_overbroad_selectors() {
    let check = |source: &str| compile([("@axon/virtio-blk", BLOCK_DEVICE_ID, source)]);
    assert!(check(BLOCK).is_ok());
    for source in [
        String::new(),
        "[match]\ncompatible = ['virtio,mmio']".into(),
        "[match]\nvirtio_device_id = [2]".into(),
        BLOCK.replace("[match]", "[driver]"),
        BLOCK.replace("[match]", "plugin = 'another'\n[match]"),
        format!("{BLOCK}\npriority = 1"),
        BLOCK.replace("virtio,mmio", ""),
        BLOCK.replace("virtio,mmio", "virtio,pci"),
        BLOCK.replace("[\"virtio,mmio\"]", "[]"),
        BLOCK.replace("[\"virtio,mmio\"]", "['virtio,mmio', 'virtio,mmio']"),
    ] {
        assert!(check(&source).is_err(), "accepted {source}");
    }
    for ids in [
        "[]",
        "2",
        "['2']",
        "[-1]",
        "[0]",
        "[4294967296]",
        "[1]",
        "[2, 1]",
        "[2, 2]",
    ] {
        assert!(check(&BLOCK.replace("[2]", ids)).is_err(), "accepted {ids}");
    }
}

#[test]
fn compiler_rejects_ambiguous_drivers_instead_of_using_source_order() {
    let error = compile([
        ("first", BLOCK_DEVICE_ID, BLOCK),
        ("second", BLOCK_DEVICE_ID, BLOCK),
    ])
    .unwrap_err();
    assert!(error.contains("duplicate match"), "{error}");
}

// A preprobe may only read identification; even a reset would be a write.
struct Registers(u32);
impl RegisterIo for Registers {
    fn read32(&self, offset: usize) -> u32 {
        match offset {
            mmio::MAGIC_VALUE => mmio::MAGIC,
            mmio::VERSION => mmio::VERSION_2,
            mmio::DEVICE_ID => self.0,
            mmio::VENDOR_ID => 0,
            _ => panic!("unexpected read at {offset}"),
        }
    }
    fn write32(&mut self, _: usize, _: u32) {
        panic!("unexpected transport write")
    }
}

fn device(name: &str) -> Device<'_> {
    Device {
        name,
        compatible: "virtio,mmio",
        irq: None,
    }
}

fn probe(
    tree: &mut DeviceTree,
    device: Device<'_>,
    id: u32,
) -> Result<Option<MatchedTransport<Registers>>, Error> {
    tree.preprobe(device, Transport::new(Registers(id)).unwrap())
}

#[test]
fn compiled_inventory_requires_both_identifiers_and_skips_unsupported_devices() {
    let mut tree = DeviceTree::new(4);
    let wrong_bus = Device {
        compatible: "virtio,mmio-extra",
        ..device("wrong")
    };
    assert!(
        probe(&mut tree, wrong_bus, BLOCK_DEVICE_ID)
            .unwrap()
            .is_none()
    );
    assert!(probe(&mut tree, device("unknown"), 99).unwrap().is_none());
    assert!(tree.is_empty());
    assert_eq!(
        tree.assign_resource("unknown", Resource { base: 1, length: 1 }),
        Err(Error::NotFound)
    );
    assert_eq!(tree.bind_driver("wrong", 1), Err(Error::NotFound));
    for (id, plugin) in [
        (BLOCK_DEVICE_ID, "@axon/virtio-blk"),
        (CONSOLE_DEVICE_ID, "@axon/virtio-console"),
        (NET_DEVICE_ID, "@axon/virtio-net"),
        (RNG_DEVICE_ID, "@axon/virtio-rng"),
    ] {
        let matched = probe(&mut tree, device(plugin), id).unwrap().unwrap();
        assert_eq!(matched.plugin(), plugin);
    }
    assert_eq!(tree.len(), 4);
}

#[test]
fn selection_is_single_use_and_preserves_disk_order_after_a_wrong_request() {
    let mut tree = DeviceTree::new(3);
    let mut slots = [
        probe(&mut tree, device("nic"), NET_DEVICE_ID).unwrap(),
        probe(&mut tree, device("root"), BLOCK_DEVICE_ID).unwrap(),
        None,
        probe(&mut tree, device("journal"), BLOCK_DEVICE_ID).unwrap(),
    ];
    assert!(matches!(
        probe(&mut tree, device("root"), NET_DEVICE_ID),
        Err(Error::Duplicate)
    ));
    for id in [RNG_DEVICE_ID, 0, 99] {
        assert!(matches!(
            MatchedTransport::take(&mut slots, id),
            Err(Error::NotFound)
        ));
    }
    for (expected, id) in [
        (1, BLOCK_DEVICE_ID),
        (3, BLOCK_DEVICE_ID),
        (0, NET_DEVICE_ID),
    ] {
        let (index, transport) = MatchedTransport::take(&mut slots, id).unwrap();
        assert_eq!(index, expected);
        assert_eq!(transport.info().device_id, id);
    }
    assert!(matches!(
        MatchedTransport::take(&mut slots, BLOCK_DEVICE_ID),
        Err(Error::NotFound)
    ));
}
