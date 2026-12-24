pub use crate::duplex_wire::INPUT;
use crate::{devices::Devices, duplex::Duplex, duplex_wire::PROTOCOL};
use axon_abi::{Instant, Status};
use core::fmt;

pub struct Console(Duplex);

impl Console {
    pub fn crash(&mut self) -> Result<u32, Status> {
        self.0.driver.crash()
    }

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

    fn write_fmt(&mut self, args: fmt::Arguments<'_>) -> fmt::Result {
        if let Some(text) = args.as_str() {
            return self.write_str(text);
        }
        let mut batch = Batch {
            console: self,
            bytes: [0; 512],
            used: 0,
        };
        fmt::write(&mut batch, args)?;
        batch.flush()
    }
}

struct Batch<'a> {
    console: &'a mut Console,
    bytes: [u8; 512],
    used: usize,
}

impl Batch<'_> {
    fn flush(&mut self) -> fmt::Result {
        self.console
            .send(&self.bytes[..self.used])
            .map_err(|_| fmt::Error)?;
        self.used = 0;
        Ok(())
    }
}

impl fmt::Write for Batch<'_> {
    fn write_str(&mut self, value: &str) -> fmt::Result {
        if value.len() > self.bytes.len() - self.used {
            self.flush()?;
            if value.len() > self.bytes.len() {
                return self.console.write_str(value);
            }
        }
        self.bytes[self.used..][..value.len()].copy_from_slice(value.as_bytes());
        self.used += value.len();
        Ok(())
    }
}
