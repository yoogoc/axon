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
    pub physical: [u64; 6],
}

impl DriverMemory {
    pub const HEADER: MsgHeader = MsgHeader {
        method: 1,
        ..Bootstrap::HEADER
    };
    pub const MMIO_SIZE: u64 = 0x4000;
    pub const PAGE: u64 = 4096;
    pub const DMA_SIZE: u64 = 6 * Self::PAGE;

    pub fn words(self) -> [u64; 8] {
        let mut words = [0; 8];
        words[0] = self.mmio;
        words[1] = self.dma;
        words[2..].copy_from_slice(&self.physical);
        words
    }

    pub fn decode(msg: RegisterMessage) -> Result<Self, Status> {
        let [mmio, dma, physical @ ..] = msg.words;
        if msg.header != Self::HEADER
            || msg
                .words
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

#[test]
fn driver_windows_cannot_alias_or_wrap() {
    let mut msg = RegisterMessage {
        header: DriverMemory::HEADER,
        badge: 0,
        words: [0x10000, 0x20000, 4096, 8192, 12288, 16384, 20480, 24576],
    };
    assert_eq!(DriverMemory::decode(msg).unwrap().words(), msg.words);
    for (i, value) in [
        (0, 0),
        (1, 0x11000),
        (1, u64::MAX - 4095),
        (2, 1),
        (7, 4096),
    ] {
        let mut bad = msg;
        bad.words[i] = value;
        assert_eq!(DriverMemory::decode(bad), Err(Status::INVALID_ARGS));
    }
    msg.header.method = 0;
    assert_eq!(DriverMemory::decode(msg), Err(Status::INVALID_ARGS));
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
