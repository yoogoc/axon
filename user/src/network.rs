use crate::devices::{Device, Devices, now_ms, wait};
use axon_abi::Status;
use axon_netd::stack::{Ethernet, Stack};
use axon_virtio::{
    dma::{Buffer, Queue},
    drivers::NET_DEVICE_ID,
};

// VIRTIO_F_VERSION_1 includes num_buffers even without mergeable RX.
const HEADER: usize = 12;
const RECEIVE: Buffer = Buffer {
    offset: 0,
    len: HEADER + 1514,
    writable: true,
};

pub struct Nic {
    device: Device,
    rx: Queue,
    tx: Queue,
    mac: [u8; 6],
}

impl Nic {
    pub fn open(devices: &mut Devices) -> Result<Self, Status> {
        let mut device = devices.take(NET_DEVICE_ID, 1 << 5, 0)?; // VIRTIO_NET_F_MAC
        let mut rx = devices.queue(&mut device, 0)?;
        let tx = devices.queue(&mut device, 1)?;
        let mut mac = [0; 6];
        mac[..4].copy_from_slice(&device.0.config32(0).to_le_bytes());
        mac[4..].copy_from_slice(&device.0.config32(4).to_le_bytes()[..2]);
        if mac[0] & 1 != 0 || mac == [0; 6] {
            return Err(Status::INVALID_ARGS);
        }
        device.0.driver_ready().map_err(|_| Status::BAD_STATE)?;
        rx.submit(&mut device.0, &[RECEIVE])
            .map_err(|_| Status::BAD_STATE)?;
        Ok(Self {
            device,
            rx,
            tx,
            mac,
        })
    }

    pub fn configure(self, seed: u64) -> Result<Stack<Self>, Status> {
        let start = now_ms()?;
        let mut stack = Stack::new_with_seed(self, start, seed);
        loop {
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
    fn receive(&mut self, frame: &mut [u8]) -> Option<usize> {
        let size = self.rx.poll().expect("invalid virtio-net completion")?;
        let len = size
            .checked_sub(HEADER)
            .filter(|&n| n >= 14 && n <= frame.len());
        if let Some(len) = len {
            self.rx.read(HEADER, &mut frame[..len]).expect("bounded RX");
        }
        self.rx
            .submit(&mut self.device.0, &[RECEIVE])
            .expect("rearm RX");
        len
    }
    fn send(&mut self, frame: &[u8]) {
        let buf = Buffer {
            offset: 0,
            len: HEADER + frame.len(),
            writable: false,
        };
        self.tx.write(0, &[0; HEADER]).expect("TX header");
        self.tx.write(HEADER, frame).expect("TX frame");
        self.tx
            .submit(&mut self.device.0, &[buf])
            .expect("submit TX");
        wait(&mut self.tx).expect("complete TX");
    }
}
