use alloc::vec::Vec;

pub struct BootRing {
    capacity: usize,
    entries: Vec<&'static [u8]>,
}
impl BootRing {
    pub const fn new(capacity: usize) -> Self {
        Self {
            capacity,
            entries: Vec::new(),
        }
    }
    pub fn push(&mut self, bytes: &'static [u8]) {
        if self.capacity == 0 {
            return;
        } else if self.entries.len() == self.capacity {
            self.entries.remove(0);
        }
        self.entries.push(bytes);
    }
    pub fn drain(&mut self, output: &mut Vec<&'static [u8]>) {
        output.append(&mut self.entries);
    }
    pub fn len(&self) -> usize {
        self.entries.len()
    }
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn retains_boot_entries_until_drain() {
        let mut r = BootRing::new(2);
        r.push(b"a");
        r.push(b"b");
        r.push(b"c");
        let mut out = Vec::new();
        r.drain(&mut out);
        assert_eq!(out, alloc::vec![b"b".as_slice(), b"c".as_slice()]);
        assert_eq!(r.len(), 0);
    }
}
