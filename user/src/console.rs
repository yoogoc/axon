pub use crate::duplex_wire::INPUT;
use crate::{devices::Devices, duplex::Duplex, duplex_wire::PROTOCOL};
use axon_abi::{Instant, Status};
use core::fmt;

pub struct Console(Duplex);

impl Console {
    pub fn open(devices: &mut Devices, fs: &axon_boot::BootFs<'static>) -> Result<Self, Status> {
        let device = devices.take(axon_virtio::drivers::CONSOLE_DEVICE_ID, 0, 0)?;
        devices.duplex_worker(fs, device, PROTOCOL).map(Self)
    }

    pub fn read(&mut self, data: &mut [u8; INPUT]) -> Result<usize, Status> {
        self.0.read(data)
    }

    pub fn wait_input(&mut self, timeout: Instant) -> Result<(), Status> {
        self.0.wait_input(timeout)
    }

    pub fn send(&mut self, data: &[u8]) -> Result<(), Status> {
        self.0.send(data)
    }
}

impl fmt::Write for Console {
    fn write_str(&mut self, value: &str) -> fmt::Result {
        self.send(value.as_bytes()).map_err(|_| fmt::Error)
    }
}
