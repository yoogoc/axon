use crate::root_stream::root::Entry;
use alloc::collections::BTreeSet;
use axon_abi::Status;

pub const PAGE_LIMIT: u32 = 12;

#[derive(Default)]
pub struct DirectoryCursor {
    cookie: u64,
    seen: BTreeSet<u64>,
}

impl DirectoryCursor {
    pub fn cookie(&self) -> u64 {
        self.cookie
    }

    pub fn advance(&mut self, entries: &[Entry]) -> Result<(), Status> {
        if entries.len() > PAGE_LIMIT as usize {
            return Err(Status::PROTOCOL_MISMATCH);
        }
        for entry in entries {
            if entry.next_cookie == 0 || !self.seen.insert(entry.next_cookie) {
                return Err(Status::PROTOCOL_MISMATCH);
            }
            self.cookie = entry.next_cookie;
        }
        Ok(())
    }
}
