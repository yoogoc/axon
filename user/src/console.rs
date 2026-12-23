//! Single-port virtio console. Keep one receive buffer posted while ash is idle.
use crate::devices::{Device, Devices, wait};
use axon_abi::Status;
use axon_virtio::{
    dma::{Buffer, CAPACITY, Queue},
    drivers::CONSOLE_DEVICE_ID,
};
use core::fmt;

pub const INPUT: usize = 256;
const RX: Buffer = Buffer {
    offset: 0,
    len: INPUT,
    writable: true,
};

pub struct Console {
    device: Device,
    rx: Queue,
    tx: Queue,
}

impl Console {
    pub fn open(devices: &mut Devices) -> Result<Self, Status> {
        let mut device = devices.take(CONSOLE_DEVICE_ID, 0, 0)?;
        let mut rx = devices.queue(&mut device, 0)?;
        let tx = devices.queue(&mut device, 1)?;
        device.0.driver_ready().map_err(|_| Status::BAD_STATE)?;
        rx.submit(&mut device.0, &[RX])
            .map_err(|_| Status::BAD_STATE)?;
        Ok(Self { device, rx, tx })
    }

    pub fn read(&mut self, data: &mut [u8; INPUT]) -> Result<usize, Status> {
        let Some(n) = self.rx.poll().map_err(|_| Status::BAD_STATE)? else {
            return Ok(0);
        };
        self.rx
            .read(0, &mut data[..n])
            .map_err(|_| Status::BAD_STATE)?;
        self.rx
            .submit(&mut self.device.0, &[RX])
            .map_err(|_| Status::BAD_STATE)?;
        Ok(n)
    }

    pub fn send(&mut self, data: &[u8]) -> Result<(), Status> {
        for part in data.chunks(CAPACITY) {
            let buf = Buffer {
                offset: 0,
                len: part.len(),
                writable: false,
            };
            self.tx.write(0, part).map_err(|_| Status::BAD_STATE)?;
            self.tx
                .submit(&mut self.device.0, &[buf])
                .map_err(|_| Status::BAD_STATE)?;
            wait(&mut self.tx)?;
        }
        Ok(())
    }
}

impl fmt::Write for Console {
    fn write_str(&mut self, value: &str) -> fmt::Result {
        self.send(value.as_bytes()).map_err(|_| fmt::Error)
    }
}
