mod interface;
use crate::{
    devices::{Devices, now_ms},
    duplex::Duplex,
    duplex_wire::NET,
};
use axon_abi::Status;
use axon_netd::stack::{Ethernet, Stack};
use axon_virtio::{
    drivers::NET_DEVICE_ID,
    net::{self, VIRTIO_NET_F_MAC, VIRTIO_NET_F_STATUS},
};

pub struct Nic {
    worker: Duplex,
    mac: [u8; 6],
}

impl Nic {
    pub fn open(devices: &mut Devices, fs: &axon_boot::BootFs<'static>) -> Result<Self, Status> {
        let device = devices.take(NET_DEVICE_ID, VIRTIO_NET_F_MAC, VIRTIO_NET_F_STATUS)?;
        let mac = net::mac(&device.0).ok_or(Status::BAD_STATE)?;
        if mac[0] & 1 != 0 || mac == [0; 6] {
            return Err(Status::INVALID_ARGS);
        }
        Ok(Self {
            worker: devices.duplex_worker(fs, device, NET)?,
            mac,
        })
    }

    pub fn configure(self, seed: u64) -> Result<Stack<Self>, Status> {
        let start = now_ms()?;
        let mut stack = Stack::new_with_seed(self, start, seed);
        loop {
            // Keep the NIC available for link queries and subsequent DHCP
            // polling even when the cable is disconnected at boot.
            if stack.link_up() == Some(false) {
                return Ok(stack);
            }
            let now = now_ms()?;
            stack.poll(now);
            if let Some([a, b, c, d]) = stack.ipv4() {
                axon_rt::println!("netd: DHCPv4 lease {a}.{b}.{c}.{d}");
                return Ok(stack);
            }
            if now - start >= 8000 {
                return Err(Status::TIMED_OUT);
            }
        }
    }
}

impl Ethernet for Nic {
    fn mac(&self) -> [u8; 6] {
        self.mac
    }
    fn link_up(&self) -> Option<bool> {
        net::link_up(&self.worker.driver.borrow().device.0)
    }
    fn receive(&mut self, frame: &mut [u8]) -> Option<usize> {
        let len = self.worker.read(frame).ok()?;
        (len >= 14).then_some(len)
    }
    fn send(&mut self, frame: &[u8]) {
        if let Err(error) = self.worker.send(frame) {
            axon_rt::println!("netd: virtio-net TX failed: {error:?}");
        }
    }
}
