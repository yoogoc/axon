//! Initial process launch record. Handles already belong to the init table.
use crate::{Handle, MsgHeader, Status, ipc::RegisterMessage};

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct Bootstrap {
    pub scope: Handle,
    pub fuzz_seconds: u32,
    pub base: u64,
    pub len: u64,
    pub cpus: u32,
    pub drivers: Handle,
    pub memory: u64,
    pub bootfs: Handle,
    pub log: Handle,
    pub process: Handle,
    pub region: Handle,
    pub thread: Handle,
    pub completion: Handle,
}

impl Bootstrap {
    /// A successful startup report at this stage requests supervision until exit.
    pub const SERVICE_READY: u64 = 11;
    pub const CHECKPOINT_NS: u64 = 30_000_000_000;
    pub const SELF_TEST_NS: u64 = 60_000_000_000;

    pub const fn watchdog_ns(fuzz_seconds: u32) -> u64 {
        if fuzz_seconds == 0 {
            return Self::SELF_TEST_NS;
        }
        let self_tests_ns = 90_000_000_000;
        self_tests_ns + fuzz_seconds as u64 * 1_000_000_000 + Self::CHECKPOINT_NS
    }

    pub const HEADER: MsgHeader = MsgHeader {
        protocol: 0,
        method: 0,
        flags: MsgHeader::ONEWAY,
        len: 64,
        handles: 0,
        reserved: [0; 3],
    };

    pub fn words(self) -> [u64; 8] {
        let pair = |lo: Handle, hi: u32| u64::from(lo.as_raw()) | (u64::from(hi) << 32);
        [
            pair(self.scope, self.fuzz_seconds),
            self.base,
            self.len,
            u64::from(self.cpus) | (u64::from(self.drivers.as_raw()) << 32),
            self.memory,
            pair(self.bootfs, self.log.as_raw()),
            pair(self.process, self.region.as_raw()),
            pair(self.thread, self.completion.as_raw()),
        ]
    }

    /// Check wire shape and address arithmetic, not mapping ownership or rights.
    pub fn decode(msg: RegisterMessage) -> Result<Self, Status> {
        let [root, base, len, cpus, memory, files, objects, task] = msg.words;
        let lo = |w: u64| Handle::from_raw(w as u32);
        let hi = |w: u64| lo(w >> 32);
        let drivers = hi(cpus);
        let cpus = cpus as u32;
        let handles = [
            lo(root),
            lo(files),
            hi(files),
            lo(objects),
            hi(objects),
            lo(task),
            hi(task),
        ];
        if msg.header != Self::HEADER
            || handles.contains(&Handle::INVALID)
            || cpus == 0
            || base == 0
            || len == 0
            || len > isize::MAX as u64
            || base
                .checked_add(len)
                .is_none_or(|end| end > usize::MAX as u64)
        {
            return Err(Status::INVALID_ARGS);
        }
        let [scope, bootfs, log, process, region, thread, completion] = handles;
        Ok(Self {
            scope,
            fuzz_seconds: (root >> 32) as u32,
            base,
            len,
            cpus,
            drivers,
            memory,
            bootfs,
            log,
            process,
            region,
            thread,
            completion,
        })
    }
}

/// Second, one-way bootstrap record for the trusted QEMU virtio driver host.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct DriverMemory {
    pub devices: [Handle; 32],
}

impl DriverMemory {
    pub const MMIO_SIZE: u64 = 0x4000;
    pub const PAGE: u64 = 4096;
    const LEN: usize = 32 * 4;

    fn validate(&self, grants: [Handle; 3]) -> Result<(), Status> {
        for (index, grant) in grants.iter().enumerate() {
            if *grant == Handle::INVALID || grants[..index].contains(grant) {
                return Err(Status::INVALID_ARGS);
            }
        }
        for (index, device) in self.devices.iter().enumerate() {
            if *device != Handle::INVALID
                && (grants.contains(device) || self.devices[..index].contains(device))
            {
                return Err(Status::INVALID_ARGS);
            }
        }
        Ok(())
    }
}

/// DTB-derived metadata for the trusted driver's QEMU virt aperture. This
/// describes the mapping; it does not grant IRQ or physical memory access.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct VirtioLayout {
    pub base: u64,
    pub irqs: [u16; 32],
}

impl VirtioLayout {
    pub const STRIDE: u64 = 512;
    pub const LEN: usize = 72;
    pub const HEADER: MsgHeader = MsgHeader {
        method: 9,
        len: (DriverMemory::LEN + Self::LEN + 12) as u32,
        ..Bootstrap::HEADER
    };
    pub fn pack(
        self,
        memory: DriverMemory,
        reader: Handle,
        dma_resource: Handle,
        irq_resource: Handle,
        body: &mut [u8],
    ) -> Result<(), Status> {
        memory.validate([reader, dma_resource, irq_resource])?;
        if body.len() != Self::HEADER.len as usize {
            return Err(Status::INVALID_ARGS);
        }
        let (devices, layout) = body.split_at_mut(DriverMemory::LEN);
        for (bytes, handle) in devices
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(memory.devices)
        {
            *bytes = handle.as_raw().to_le_bytes();
        }
        layout[..Self::LEN].copy_from_slice(&self.encode());
        layout[Self::LEN..Self::LEN + 4].copy_from_slice(&reader.as_raw().to_le_bytes());
        layout[Self::LEN + 4..Self::LEN + 8].copy_from_slice(&dma_resource.as_raw().to_le_bytes());
        layout[Self::LEN + 8..Self::LEN + 12].copy_from_slice(&irq_resource.as_raw().to_le_bytes());
        Ok(())
    }
    pub fn unpack(
        header: MsgHeader,
        body: &[u8],
    ) -> Result<(DriverMemory, Self, Handle, Handle, Handle), Status> {
        if header != Self::HEADER || body.len() != header.len as usize {
            return Err(Status::INVALID_ARGS);
        }
        let (memory, layout) = body.split_at(DriverMemory::LEN);
        let handles = memory.as_chunks::<4>().0;
        let memory = DriverMemory {
            devices: core::array::from_fn(|index| {
                Handle::from_raw(u32::from_le_bytes(handles[index]))
            }),
        };
        let (layout, raw) = layout.split_at(Self::LEN);
        let reader = Handle::from_raw(u32::from_le_bytes(raw[..4].try_into().unwrap()));
        let dma_resource = Handle::from_raw(u32::from_le_bytes(raw[4..8].try_into().unwrap()));
        let irq_resource = Handle::from_raw(u32::from_le_bytes(raw[8..12].try_into().unwrap()));
        memory.validate([reader, dma_resource, irq_resource])?;
        Ok((
            memory,
            Self::decode(layout)?,
            reader,
            dma_resource,
            irq_resource,
        ))
    }
    fn encode(self) -> [u8; Self::LEN] {
        let mut body = [0; Self::LEN];
        body[..8].copy_from_slice(&self.base.to_le_bytes());
        for (dst, irq) in body[8..].as_chunks_mut::<2>().0.iter_mut().zip(self.irqs) {
            dst.copy_from_slice(&irq.to_le_bytes());
        }
        body
    }
    pub fn decode(bytes: &[u8]) -> Result<Self, Status> {
        if bytes.len() != Self::LEN {
            return Err(Status::INVALID_ARGS);
        }
        let base = u64::from_le_bytes(bytes[..8].try_into().unwrap());
        if base == 0
            || !base.is_multiple_of(DriverMemory::PAGE)
            || base.checked_add(DriverMemory::MMIO_SIZE).is_none()
        {
            return Err(Status::INVALID_ARGS);
        }
        let mut irqs = [0; 32];
        for (i, bytes) in bytes[8..].as_chunks::<2>().0.iter().enumerate() {
            let irq = u16::from_le_bytes(*bytes);
            if !(32..1020).contains(&irq) || irqs[..i].contains(&irq) {
                return Err(Status::INVALID_ARGS);
            }
            irqs[i] = irq;
        }
        Ok(Self { base, irqs })
    }
}

#[test]
fn layout_requires_one_distinct_spi_per_transport() {
    let layout = VirtioLayout {
        base: 0xa000000,
        irqs: core::array::from_fn(|i| 48 + i as u16),
    };
    let bytes = layout.encode();
    assert_eq!(VirtioLayout::decode(&bytes), Ok(layout));
    let mut mem = DriverMemory {
        devices: [Handle::INVALID; 32],
    };
    mem.devices[31] = Handle::from_raw(0x8000_0055);
    let mut frame = [0; VirtioLayout::HEADER.len as usize];
    let reader = Handle::from_raw(0x8000_0042);
    let dma = Handle::from_raw(0x8000_0043);
    let irq = Handle::from_raw(0x8000_0044);
    assert!(
        layout
            .pack(mem, Handle::INVALID, dma, irq, &mut frame)
            .is_err()
    );
    layout.pack(mem, reader, dma, irq, &mut frame).unwrap();
    assert_eq!(
        VirtioLayout::unpack(VirtioLayout::HEADER, &frame),
        Ok((mem, layout, reader, dma, irq))
    );
    assert_eq!(frame.len(), 212);
    assert_eq!(&frame[128..200], &bytes);
    for start in [200, 204, 208] {
        let mut invalid = frame;
        invalid[start..start + 4].fill(0);
        assert!(VirtioLayout::unpack(VirtioLayout::HEADER, &invalid).is_err());
    }
    for (method, len) in [(2, 136), (3, 144), (4, 168), (7, 180), (8, 92)] {
        let old = MsgHeader {
            method,
            len,
            ..VirtioLayout::HEADER
        };
        assert!(VirtioLayout::unpack(old, &[0; 180][..len as usize]).is_err());
    }
    assert!(
        VirtioLayout::unpack(
            MsgHeader {
                method: 2,
                ..VirtioLayout::HEADER
            },
            &frame
        )
        .is_err()
    );
    assert!(VirtioLayout::unpack(VirtioLayout::HEADER, &frame[..211]).is_err());
    assert!(VirtioLayout::unpack(VirtioLayout::HEADER, &frame[..64]).is_err());
    for duplicate in [reader, dma, irq, mem.devices[31]] {
        frame[..4].copy_from_slice(&duplicate.as_raw().to_le_bytes());
        assert!(VirtioLayout::unpack(VirtioLayout::HEADER, &frame).is_err());
    }
    assert!(VirtioLayout::decode(&bytes[..71]).is_err());
    for base in [0, 1, u64::MAX - 4095] {
        assert!(VirtioLayout::decode(&VirtioLayout { base, ..layout }.encode()).is_err());
    }
    for irq in [31, 49, 1020] {
        let mut bad = layout;
        bad.irqs[0] = irq;
        assert!(VirtioLayout::decode(&bad.encode()).is_err());
    }
}

#[test]
fn watchdog_includes_self_tests_and_the_last_complete_checkpoint() {
    assert_eq!(Bootstrap::watchdog_ns(0), Bootstrap::SELF_TEST_NS);
    for seconds in [1, 600, 3600] {
        let duration = u64::from(seconds) * 1_000_000_000;
        assert_eq!(Bootstrap::watchdog_ns(seconds) - duration, 120_000_000_000);
        assert!(
            Bootstrap::watchdog_ns(seconds) > 40_000_000_000 + duration + Bootstrap::CHECKPOINT_NS
        );
    }
}

#[test]
fn launch_record_preserves_word_positions_and_rejects_invalid_ranges() {
    let mut msg = RegisterMessage {
        header: Bootstrap::HEADER,
        badge: 0,
        words: [
            0xe10_00000001,
            4096,
            8192,
            4,
            1 << 30,
            0x3_00000002,
            0x5_00000004,
            0xffffffff_00000006,
        ],
    };
    let record = Bootstrap::decode(msg).unwrap();
    assert_eq!(record.words(), msg.words);
    assert_eq!(record.completion.as_raw(), u32::MAX);
    assert_eq!(record.fuzz_seconds, 3600);
    assert_eq!(record.region.as_raw(), 5);
    for (i, value) in [(1, u64::MAX), (2, 0), (3, 0), (5, 2)] {
        let mut bad = msg;
        bad.words[i] = value;
        assert_eq!(Bootstrap::decode(bad), Err(Status::INVALID_ARGS));
    }
    msg.header.flags = 0;
    assert_eq!(Bootstrap::decode(msg), Err(Status::INVALID_ARGS));
}
