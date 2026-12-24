#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Grant {
    pub key: &'static str,
    pub plugin: &'static str,
    pub device: u8,
    pub slot: u8,
    pub irq: u8,
    pub dma_pages: u8,
}

impl Grant {
    pub fn record(self) -> [u8; 4] {
        [self.device, self.slot, self.irq, self.dma_pages]
    }
}

const SERVICE: [Grant; 5] = [
    Grant {
        key: "dev.rng.0",
        plugin: "virtio-rng",
        device: 4,
        slot: 30,
        irq: 78,
        dma_pages: 1,
    },
    Grant {
        key: "dev.blk.0",
        plugin: "virtio-blk",
        device: 2,
        slot: 29,
        irq: 77,
        dma_pages: 1,
    },
    Grant {
        key: "dev.console.0",
        plugin: "virtio-console",
        device: 3,
        slot: 28,
        irq: 76,
        dma_pages: 2,
    },
    Grant {
        key: "journal",
        plugin: "virtio-blk",
        device: 2,
        slot: 31,
        irq: 79,
        dma_pages: 1,
    },
    Grant {
        key: "dev.net.0",
        plugin: "virtio-net",
        device: 1,
        slot: 27,
        irq: 75,
        dma_pages: 2,
    },
];
const BOOT: [Grant; 1] = [Grant {
    slot: 31,
    irq: 79,
    ..SERVICE[0]
}];

pub fn ceiling(profile: &str) -> Option<&'static [Grant]> {
    match profile {
        "boot" => Some(&BOOT),
        "minimal" => Some(&SERVICE[..4]),
        "server" => Some(&SERVICE),
        _ => None,
    }
}

pub fn validate(profile: &str, bytes: &[u8]) -> Option<&'static [Grant]> {
    let grants = ceiling(profile)?;
    let (records, tail) = bytes.strip_prefix(b"DRV1")?.as_chunks::<4>();
    (tail.is_empty()
        && records
            .iter()
            .copied()
            .eq(grants.iter().copied().map(Grant::record)))
    .then_some(grants)
}

impl crate::BootFs<'_> {
    pub fn driver_grants(&self) -> Option<&'static [Grant]> {
        let manifest = core::str::from_utf8(self.get("profile")?).ok()?;
        let profile = manifest.split_once('\n')?.0.strip_prefix("profile=")?;
        validate(profile, self.get("drivers.bin")?)
    }
}

#[test]
fn block_roles_cannot_exchange_slots_even_with_matching_device_ids() {
    let mut policy = [0; 20];
    policy[..4].copy_from_slice(b"DRV1");
    for (record, grant) in policy[4..].as_chunks_mut::<4>().0.iter_mut().zip(SERVICE) {
        *record = grant.record();
    }
    assert!(validate("minimal", &policy).is_some());
    policy[4..].as_chunks_mut::<4>().0.swap(1, 3);
    assert!(validate("minimal", &policy).is_none());
}

#[test]
fn records_are_bound_to_a_profile_and_exact_device_limits() {
    let mut policy = *b"DRV1\x04\x1f\x4f\x01";
    assert_eq!(validate("boot", &policy), Some(BOOT.as_slice()));
    assert_eq!(validate("minimal", &policy), None);
    assert_eq!(validate("unknown", &policy), None);
    for index in 0..policy.len() {
        assert_eq!(validate("boot", &policy[..index]), None);
        policy[index] += 1;
        assert_eq!(validate("boot", &policy), None);
        policy[index] -= 1;
    }
    assert_eq!(validate("boot", b"DRV1\x04\x1f\x4f\x01\0"), None);
}
