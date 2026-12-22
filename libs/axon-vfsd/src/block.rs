use alloc::vec::Vec;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Block {
    pub device: u64,
    pub number: u64,
    pub data: &'static [u8],
    pub dirty: bool,
}
pub struct BlockCache {
    capacity: usize,
    blocks: Vec<Block>,
}
impl BlockCache {
    pub const fn new(capacity: usize) -> Self {
        Self {
            capacity,
            blocks: Vec::new(),
        }
    }
    pub fn insert(&mut self, block: Block) -> bool {
        if let Some(b) = self
            .blocks
            .iter_mut()
            .find(|b| b.device == block.device && b.number == block.number)
        {
            *b = block;
            true
        } else if self.blocks.len() < self.capacity {
            self.blocks.push(block);
            true
        } else {
            false
        }
    }
    pub fn get(&self, device: u64, number: u64) -> Option<Block> {
        self.blocks
            .iter()
            .copied()
            .find(|b| b.device == device && b.number == number)
    }
    pub fn len(&self) -> usize {
        self.blocks.len()
    }
    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn caches_blocks_by_device_and_number() {
        let mut c = BlockCache::new(1);
        assert!(c.insert(Block {
            device: 1,
            number: 2,
            data: b"block",
            dirty: false
        }));
        assert_eq!(c.get(1, 2).unwrap().data, b"block");
        assert!(!c.insert(Block {
            device: 1,
            number: 3,
            data: b"full",
            dirty: false
        }));
    }
}
