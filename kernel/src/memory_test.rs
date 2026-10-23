use alloc::{boxed::Box, collections::BTreeMap, vec, vec::Vec};

pub fn heap_stress() {
    let before = axon_hal::heap::stats();
    {
        let boxed = Box::new(0x6178_6f6e_u64);
        assert_eq!(*boxed, 0x6178_6f6e);
        let mut map = BTreeMap::new();
        for key in 0..1000 {
            map.insert(key, key * 3);
        }
        assert_eq!(map.get(&777), Some(&2331));
        let mut slots: Vec<Option<(Vec<u8>, u8)>> = (0..128).map(|_| None).collect();
        let mut seed = 0x6178_6f6e_u64;
        for _ in 0..10_000 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let slot = (seed >> 32) as usize % slots.len();
            if let Some((bytes, pattern)) = slots[slot].take() {
                assert!(bytes.iter().all(|&b| b == pattern));
            }
            let size = ((seed >> 16) as usize % 8192) + 1;
            let pattern = seed as u8;
            slots[slot] = Some((vec![pattern; size], pattern));
        }
    }
    let after = axon_hal::heap::stats();
    assert_eq!(after.used, before.used);
    assert_eq!(after.requested, before.requested);
    assert_eq!(after.live_allocations, before.live_allocations);
    crate::kprintln!("HEAP PASS: Box/Vec/BTreeMap, 10000 allocations, {after}");
}
