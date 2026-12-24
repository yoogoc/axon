use axon_hal::devices::{self, PsciMethod};

// QEMU 11.1.2: virt,gic-version=3,virtualization=off,acpi=off,
// cortex-a72, -smp 1 -m 2G -machine dumpdtb=..., unused trailing FDT padding removed and totalsize adjusted.
const DTB: &[u8] = include_bytes!("fixtures/qemu-virt.dtb");

#[test]
fn virtio_slots_never_authorize_neighbor_or_raw_queue_writes() {
    let window = devices::virtio_window(&fdt::Fdt::new(DTB).unwrap()).unwrap();
    assert!(window.slot(32).is_none());
    assert!(window.slot(usize::MAX).is_none());
    for index in 0..32 {
        let slot = window.slot(index).unwrap();
        let base = 0xa000000 + index * 512;
        assert_eq!(slot.read_address(8), Some(base + 8));
        assert_eq!(slot.write_address(0x50, 1, 2), Some(base + 0x50));
        assert_eq!(slot.write_address(0x50, 1, 1), None);
        assert_eq!(slot.write_address(0x64, 4, 2), None);
        for offset in [1, 0x1ff, 0x200, 0x208, 0x250, u64::MAX] {
            assert_eq!(slot.read_address(offset), None);
            assert_eq!(slot.write_address(offset, 0, 2), None);
        }
        for offset in [
            0, 8, 0x30, 0x38, 0x44, 0x80, 0x84, 0x90, 0x94, 0xa0, 0xa4, 0x100,
        ] {
            assert_eq!(slot.write_address(offset, 0, 2), None);
        }
    }
    use devices::VirtioSlot;
    assert_eq!(
        VirtioSlot::queue_addresses(1, &[4096, 8192]),
        Some([8192, 8320, 8352])
    );
    assert_eq!(VirtioSlot::queue_addresses(1, &[4096]), None);
    for base in [0, 4097, u64::MAX - 4095] {
        assert_eq!(VirtioSlot::queue_addresses(0, &[base]), None);
    }
}

#[test]
fn accepts_uefi_tree_without_memory_nodes() {
    // Captured after edk2 ExitBootServices and Limine handoff. UEFI removes
    // /memory nodes because its memory map is authoritative.
    let tree = fdt::Fdt::new(include_bytes!("fixtures/qemu-uefi.dtb")).unwrap();
    let devices = devices::parse(&tree).unwrap();
    assert_eq!(devices.memory_bytes, None);
    assert_eq!(devices.uart.base, 0x0900_0000);
    assert_eq!(devices.timer_irq, 27);
}

#[test]
fn discovers_qemu_devices_from_real_dtb() {
    let tree = fdt::Fdt::new(DTB).unwrap();
    let devices = devices::parse(&tree).unwrap();
    assert_eq!(devices.memory_bytes, Some(2 * 1024 * 1024 * 1024));
    assert_eq!(devices.uart.base, 0x0900_0000);
    assert_eq!(devices.gicd.base, 0x0800_0000);
    assert_eq!(devices.gicr.base, 0x080a_0000);
    assert_eq!(devices.timer_irq, 27);
    assert_eq!(devices.psci, PsciMethod::Hvc);
}

#[test]
fn virtio_grant_requires_a_complete_mmio_window() {
    for bytes in [DTB, include_bytes!("fixtures/qemu-uefi.dtb").as_slice()] {
        let tree = fdt::Fdt::new(bytes).unwrap();
        let window = devices::virtio_window(&tree).unwrap();
        let region = window.region();
        assert_eq!((region.base, region.size), (0x0a00_0000, 0x4000));
        let va = devices::VirtioWindow::USER_BASE;
        assert!(window.allows(va + 4096, 0x0a00_1000));
        assert!(!window.allows(va, 0x0a00_1000));
        assert!(!window.allows(va + 0x4000, 0x0a00_4000));
        assert!(window.overlaps(&(va - 1..va + 1)));
        assert!(!window.overlaps(&(va - 1..va)));
        assert!(!window.overlaps(&(va..va)));
        let mut blob = bytes.to_vec();
        let pos = blob
            .windows(12)
            .position(|w| w == b"virtio,mmio\0")
            .unwrap();
        blob[pos] = b'x';
        assert!(devices::virtio_window(&fdt::Fdt::new(&blob).unwrap()).is_err());
    }
}

#[test]
fn maps_each_transport_to_its_dtb_spi_and_rejects_shared_or_wrong_bindings() {
    for bytes in [DTB, include_bytes!("fixtures/qemu-uefi.dtb").as_slice()] {
        let tree = fdt::Fdt::new(bytes).unwrap();
        let (window, layout) = devices::virtio_layout(&tree).unwrap();
        assert_eq!(layout.base, window.region().base as u64);
        assert_eq!(layout.irqs, core::array::from_fn(|i| 48 + i as u16));
        let irq = tree
            .find_node("/virtio_mmio@a000000")
            .unwrap()
            .property("interrupts")
            .unwrap()
            .value;
        let offset = irq.as_ptr() as usize - bytes.as_ptr() as usize;
        for (field, value) in [(0, 1u32), (4, 17), (4, u32::MAX), (8, 4)] {
            let mut bad = bytes.to_vec();
            bad[offset + field..offset + field + 4].copy_from_slice(&value.to_be_bytes());
            assert!(devices::virtio_layout(&fdt::Fdt::new(&bad).unwrap()).is_err());
        }
    }
}

#[test]
fn rejects_missing_interrupt_controller() {
    let mut blob = DTB.to_vec();
    let pos = blob.windows(11).position(|w| w == b"arm,gic-v3\0").unwrap();
    blob[pos] = b'x';
    let tree = fdt::Fdt::new(&blob).unwrap();
    assert!(devices::parse(&tree).is_err());
}

#[test]
fn rejects_invalid_timer_interrupt_binding() {
    let mut blob = DTB.to_vec();
    let tree = fdt::Fdt::new(&blob).unwrap();
    let timer = tree.find_node("/timer").unwrap();
    let interrupts = timer.property("interrupts").unwrap().value;
    let offset = interrupts.as_ptr() as usize - blob.as_ptr() as usize;
    // Change the virtual timer interrupt type from PPI to SPI.
    blob[offset + 24..offset + 28].fill(0);
    let tree = fdt::Fdt::new(&blob).unwrap();
    assert!(devices::parse(&tree).is_err());
}
