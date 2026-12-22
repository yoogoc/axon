//! Initial process launch record. Handles already belong to the init table.
use crate::{Handle, MsgHeader, Status, ipc::RegisterMessage};

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct Bootstrap {
    pub scope: Handle,
    pub fuzz_seconds: u32,
    pub base: u64,
    pub len: u64,
    pub cpus: u64,
    pub memory: u64,
    pub bootfs: Handle,
    pub log: Handle,
    pub process: Handle,
    pub region: Handle,
    pub thread: Handle,
    pub completion: Handle,
}

impl Bootstrap {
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
            self.cpus,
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
