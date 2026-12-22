use crate::{Entry, Journal};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PatchOp {
    Set { kind: u16, payload: &'static [u8] },
    Remove { kind: u16 },
}
impl Journal {
    pub fn replay_patches(&mut self, entries: &[Entry]) -> usize {
        let mut applied = 0;
        for entry in entries.iter().copied() {
            let op = if entry.kind == 1 {
                PatchOp::Set {
                    kind: entry.kind,
                    payload: entry.payload,
                }
            } else {
                PatchOp::Remove { kind: entry.kind }
            };
            match op {
                PatchOp::Set { .. } | PatchOp::Remove { .. } => {
                    if self
                        .append(entry.time, entry.realm, entry.kind, entry.payload)
                        .is_ok()
                    {
                        applied += 1;
                    }
                }
            }
        }
        applied
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn replays_patch_entries() {
        let mut journal = Journal::new(2);
        let entries = [Entry {
            seq: 0,
            time: 1,
            realm: 1,
            kind: 1,
            payload: b"set",
        }];
        assert_eq!(journal.replay_patches(&entries), 1);
        assert_eq!(journal.len(), 1);
    }
}
