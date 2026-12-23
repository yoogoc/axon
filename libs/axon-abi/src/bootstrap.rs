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
/// DMA pages are individually contiguous, not necessarily adjacent in RAM.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct DriverMemory {
    pub mmio: u64,
    pub dma: u64,
    pub physical: [u64; Self::PAGES],
}

impl DriverMemory {
    pub const MMIO_SIZE: u64 = 0x4000;
    pub const PAGE: u64 = 4096;
    // One larger journal queue, root disk, console RX/TX, network RX/TX and RNG.
    pub const JOURNAL_PAGES: usize = 4;
    pub const PAGES: usize = Self::JOURNAL_PAGES + 6;
    pub const DMA_SIZE: u64 = Self::PAGES as u64 * Self::PAGE;
    const WORDS: usize = Self::PAGES + 2;
    const LEN: usize = Self::WORDS * 8;

    fn words(self) -> [u64; Self::WORDS] {
        let mut words = [0; Self::WORDS];
        words[0] = self.mmio;
        words[1] = self.dma;
        words[2..].copy_from_slice(&self.physical);
        words
    }

    fn decode(words: [u64; Self::WORDS]) -> Result<Self, Status> {
        let [mmio, dma, physical @ ..] = words;
        if words
            .iter()
            .any(|&addr| addr == 0 || addr % Self::PAGE != 0)
            || mmio.checked_add(Self::MMIO_SIZE).is_none()
            || dma.checked_add(Self::DMA_SIZE).is_none()
            || (mmio < dma + Self::DMA_SIZE && dma < mmio + Self::MMIO_SIZE)
            || physical
                .iter()
                .enumerate()
                .any(|(i, pa)| physical[..i].contains(pa) || pa.checked_add(Self::PAGE).is_none())
        {
            return Err(Status::INVALID_ARGS);
        }
        Ok(Self {
            mmio,
            dma,
            physical,
        })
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
    /// Method 5 adds a separate read-only debuglog grant for colocated logd.
    pub const HEADER: MsgHeader = MsgHeader {
        method: 7,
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
        if reader == Handle::INVALID
            || dma_resource == Handle::INVALID
            || irq_resource == Handle::INVALID
            || body.len() != Self::HEADER.len as usize
        {
            return Err(Status::INVALID_ARGS);
        }
        let (words, layout) = body.split_at_mut(DriverMemory::LEN);
        for (dst, value) in words.as_chunks_mut::<8>().0.iter_mut().zip(memory.words()) {
            *dst = value.to_le_bytes();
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
        let chunks = memory.as_chunks::<8>().0;
        let words = core::array::from_fn(|i| u64::from_le_bytes(chunks[i]));
        let (layout, raw) = layout.split_at(Self::LEN);
        let reader = Handle::from_raw(u32::from_le_bytes(raw[..4].try_into().unwrap()));
        let dma_resource = Handle::from_raw(u32::from_le_bytes(raw[4..8].try_into().unwrap()));
        let irq_resource = Handle::from_raw(u32::from_le_bytes(raw[8..12].try_into().unwrap()));
        if reader == Handle::INVALID
            || dma_resource == Handle::INVALID
            || irq_resource == Handle::INVALID
        {
            return Err(Status::INVALID_ARGS);
        }
        Ok((
            DriverMemory::decode(words)?,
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
    let mem = DriverMemory {
        mmio: 0x10000,
        dma: 0x20000,
        physical: [
            4096, 8192, 12288, 16384, 20480, 24576, 28672, 32768, 36864, 40960,
        ],
    };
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
    let no_reader = MsgHeader {
        method: 4,
        len: 168,
        ..VirtioLayout::HEADER
    };
    assert!(VirtioLayout::unpack(no_reader, &frame[..168]).is_err());
    let mut invalid = frame;
    invalid[168..].fill(0);
    assert!(VirtioLayout::unpack(VirtioLayout::HEADER, &invalid).is_err());
    let old = MsgHeader {
        method: 2,
        len: 136,
        ..VirtioLayout::HEADER
    };
    assert!(VirtioLayout::unpack(old, &frame[..136]).is_err());
    let seven = MsgHeader {
        method: 3,
        len: 144,
        ..VirtioLayout::HEADER
    };
    assert!(VirtioLayout::unpack(seven, &frame[..144]).is_err());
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
    assert!(VirtioLayout::unpack(VirtioLayout::HEADER, &frame[..136]).is_err());
    assert!(VirtioLayout::unpack(VirtioLayout::HEADER, &frame[..64]).is_err());
    frame[0] = 1;
    assert!(VirtioLayout::unpack(VirtioLayout::HEADER, &frame).is_err());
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
fn driver_windows_cannot_alias_or_wrap() {
    let words = [
        0x10000, 0x20000, 4096, 8192, 12288, 16384, 20480, 24576, 28672, 32768, 36864, 40960,
    ];
    assert_eq!(DriverMemory::decode(words).unwrap().words(), words);
    for (i, value) in [
        (0, 0),
        (1, 0x11000),
        (1, 0x7000), // only the last page overlaps MMIO
        (11, 4096),
        (11, u64::MAX - 4095),
        (1, u64::MAX - 4095),
        (2, 1),
        (7, 4096),
        (8, 24576),
        (8, u64::MAX - 4095),
    ] {
        let mut bad = words;
        bad[i] = value;
        assert_eq!(DriverMemory::decode(bad), Err(Status::INVALID_ARGS));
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
