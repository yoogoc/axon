use crate::{Entry, Journal};

impl Journal {
    pub fn replay(entries: &[Entry], capacity: usize) -> Self {
        let mut journal = Journal::new(capacity);
        for entry in entries.iter().copied() {
            if journal
                .append(entry.time, entry.realm, entry.kind, entry.payload)
                .is_err()
            {
                break;
            }
        }
        journal
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn replays_entries_into_new_journal() {
        let entries = [Entry {
            seq: 4,
            time: 1,
            realm: 2,
            kind: 3,
            payload: b"patch",
        }];
        let journal = Journal::replay(&entries, 2);
        assert_eq!(journal.len(), 1);
        assert_eq!(journal.entries()[0].payload, b"patch");
    }
}
