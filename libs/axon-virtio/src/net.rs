//! Modern virtio-net device configuration, independent of the queue backend.
use crate::{DRIVER_READY, RegisterIo, Transport, drivers::NET_DEVICE_ID};

pub const VIRTIO_NET_F_MAC: u64 = 1 << 5;
pub const VIRTIO_NET_F_STATUS: u64 = 1 << 16;
const VIRTIO_NET_S_LINK_UP: u16 = 1;

/// Read all six MAC bytes in the same configuration generation.
pub fn mac<R: RegisterIo>(device: &Transport<R>) -> Option<[u8; 6]> {
    if device.info().device_id != NET_DEVICE_ID
        || device.negotiated_features() & VIRTIO_NET_F_MAC == 0
    {
        return None;
    }
    device.read_config_stable(|device| {
        let mut mac = [0; 6];
        mac[..4].copy_from_slice(&device.config32(0).to_le_bytes());
        mac[4..].copy_from_slice(&device.config32(4).to_le_bytes()[..2]);
        mac
    })
}

/// Sample carrier on a live NIC. Virtio specifies an always-up link without
/// negotiated STATUS. A stopped, failed or reset-required device is down even
/// in that case. `None` means no stable sample, not a link transition.
pub fn link_up<R: RegisterIo>(device: &Transport<R>) -> Option<bool> {
    if device.info().device_id != NET_DEVICE_ID || device.status() != DRIVER_READY {
        return Some(false);
    }
    if device.negotiated_features() & VIRTIO_NET_F_STATUS == 0 {
        return Some(true);
    }
    let up = device.read_config_stable(|device| {
        // The little-endian status field follows the six MAC bytes.
        let status = (device.config32(4) >> 16) as u16;
        status & VIRTIO_NET_S_LINK_UP != 0
    });
    if device.status() != DRIVER_READY {
        return Some(false);
    }
    up
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Error, STATUS_FAILED, mmio};
    use core::cell::Cell;

    #[derive(Default)]
    struct Nic {
        features_bank: u32,
        offered: u32,
        status: Cell<u32>,
        generation: Cell<u32>,
        changes: Cell<u32>,
        config_reads: Cell<u32>,
        link: Cell<u16>,
    }

    impl RegisterIo for Nic {
        fn read32(&self, offset: usize) -> u32 {
            match offset {
                mmio::MAGIC_VALUE => mmio::MAGIC,
                mmio::VERSION => mmio::VERSION_2,
                mmio::DEVICE_ID => NET_DEVICE_ID,
                mmio::VENDOR_ID => 0,
                mmio::DEVICE_FEATURES if self.features_bank == 0 => self.offered,
                mmio::DEVICE_FEATURES => 1, // VERSION_1
                mmio::STATUS => self.status.get(),
                mmio::CONFIG_GENERATION => self.generation.get(),
                mmio::CONFIG => 0x1200_5452 | (self.generation.get() << 24),
                0x104 => {
                    self.config_reads.set(self.config_reads.get() + 1);
                    let word = 0x5634 | (u32::from(self.link.get()) << 16);
                    if self.changes.get() != 0 {
                        self.changes.set(self.changes.get() - 1);
                        self.generation.set(self.generation.get() + 1);
                        self.link.set(self.link.get() ^ VIRTIO_NET_S_LINK_UP);
                    }
                    word
                }
                _ => panic!("unexpected read at {offset:#x}"),
            }
        }
        fn write32(&mut self, offset: usize, value: u32) {
            match offset {
                mmio::STATUS => self.status.set(value),
                mmio::DEVICE_FEATURES_SEL => self.features_bank = value,
                mmio::DRIVER_FEATURES | mmio::DRIVER_FEATURES_SEL => (),
                _ => panic!("unexpected write at {offset:#x}"),
            }
        }
    }

    fn ready(offered: u64, optional: u64) -> Transport<Nic> {
        let mut device = Transport::new(Nic {
            offered: (VIRTIO_NET_F_MAC | offered) as u32,
            ..Nic::default()
        })
        .unwrap();
        device.initialize(VIRTIO_NET_F_MAC, optional).unwrap();
        assert_eq!(link_up(&device), Some(false));
        device.driver_ready().unwrap();
        device
    }

    #[test]
    fn reads_live_link_bit_not_mac_or_announce() {
        let device = ready(VIRTIO_NET_F_STATUS, VIRTIO_NET_F_STATUS);
        for (status, up) in [(0, false), (1, true), (2, false), (3, true)] {
            device.io.link.set(status);
            assert_eq!(link_up(&device), Some(up));
        }
        device.io.status.set(DRIVER_READY | STATUS_FAILED);
        assert_eq!(link_up(&device), Some(false));
        assert_eq!(device.io.config_reads.get(), 4);
    }

    #[test]
    fn only_negotiated_status_allows_config_access() {
        for (offered, optional) in [(0, VIRTIO_NET_F_STATUS), (VIRTIO_NET_F_STATUS, 0)] {
            let device = ready(offered, optional);
            assert_eq!(link_up(&device), Some(true));
            device.io.status.set(DRIVER_READY | 64); // DEVICE_NEEDS_RESET
            assert_eq!(link_up(&device), Some(false));
            assert_eq!(device.io.config_reads.get(), 0);
        }
    }

    #[test]
    fn reset_and_failed_negotiation_clear_accepted_bits() {
        let mut device = ready(VIRTIO_NET_F_STATUS, VIRTIO_NET_F_STATUS);
        device.reset().unwrap();
        assert_eq!(device.negotiated_features(), 0);
        assert_eq!(link_up(&device), Some(false));
        device
            .initialize(VIRTIO_NET_F_MAC, VIRTIO_NET_F_STATUS)
            .unwrap();
        assert_eq!(device.initialize(1, 0), Err(Error::FeaturesRejected));
        assert_eq!(device.negotiated_features(), 0);
        assert_eq!(link_up(&device), Some(false));
    }

    #[test]
    fn retries_whole_snapshots_and_bounds_unstable_reads() {
        let device = ready(VIRTIO_NET_F_STATUS, VIRTIO_NET_F_STATUS);
        device.io.changes.set(1);
        assert_eq!(mac(&device), Some([0x52, 0x54, 0, 0x13, 0x34, 0x56]));
        device.io.changes.set(1);
        assert_eq!(link_up(&device), Some(false));
        assert_eq!(device.io.config_reads.get(), 4);
        device.io.changes.set(100);
        assert_eq!(link_up(&device), None);
        assert_eq!(mac(&device), None);
        device.io.changes.set(0);
        device.io.link.set(1);
        assert_eq!(link_up(&device), Some(true));
    }
}
