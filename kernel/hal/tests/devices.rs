use axon_hal::devices::{self, PsciMethod};

// QEMU 11.1.2: virt,gic-version=3,virtualization=off,acpi=off,
// cortex-a72, -smp 1 -m 2G -machine dumpdtb=..., unused trailing FDT padding removed and totalsize adjusted.
const DTB: &[u8] = include_bytes!("fixtures/qemu-virt.dtb");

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
