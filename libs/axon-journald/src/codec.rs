use super::{Entry, Error};
use alloc::vec::Vec;

impl super::Journal {
    pub fn encode_entry(entry: Entry, output: &mut Vec<u8>) {
        output.extend_from_slice(&entry.seq.to_le_bytes());
        output.extend_from_slice(&entry.time.to_le_bytes());
        output.extend_from_slice(&entry.realm.to_le_bytes());
        output.extend_from_slice(&entry.kind.to_le_bytes());
        output.extend_from_slice(&(entry.payload.len() as u32).to_le_bytes());
        output.extend_from_slice(entry.payload);
    }

    pub fn decode_entry(input: &[u8]) -> Result<Entry, Error> {
        if input.len() < 30 {
            return Err(Error::Full);
        }
        let seq = u64::from_le_bytes(input[0..8].try_into().map_err(|_| Error::Full)?);
        let time = u64::from_le_bytes(input[8..16].try_into().map_err(|_| Error::Full)?);
        let realm = u64::from_le_bytes(input[16..24].try_into().map_err(|_| Error::Full)?);
        let kind = u16::from_le_bytes(input[24..26].try_into().map_err(|_| Error::Full)?);
        let len = u32::from_le_bytes(input[26..30].try_into().map_err(|_| Error::Full)?) as usize;
        if input.len() < 30 + len {
            return Err(Error::Full);
        }
        let payload = &input[30..30 + len];
        let payload = alloc::boxed::Box::leak(payload.to_vec().into_boxed_slice());
        Ok(Entry {
            seq,
            time,
            realm,
            kind,
            payload,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Journal;
    #[test]
    fn round_trips_encoded_entry() {
        let entry = Entry {
            seq: 4,
            time: 9,
            realm: 2,
            kind: 7,
            payload: b"patch",
        };
        let mut bytes = Vec::new();
        Journal::encode_entry(entry, &mut bytes);
        assert_eq!(Journal::decode_entry(&bytes).unwrap(), entry);
    }
}
