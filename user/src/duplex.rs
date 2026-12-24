use crate::{devices::Device, duplex_wire::*, plugin_process::PluginProcess};
use axon_abi::{Instant, Status, ipc::MAX_FRAME};
use axon_virtio::dma::CAPACITY;

pub struct Duplex {
    pub device: Device,
    protocol: u32,
    process: Option<PluginProcess>,
    frame: alloc::vec::Vec<u8>,
}

impl Drop for Duplex {
    fn drop(&mut self) {
        if let Some(process) = self.process.take() {
            let _ = process.dispose_unbound();
        }
    }
}

impl Duplex {
    pub fn new(device: Device, process: PluginProcess, protocol: u32) -> Self {
        Self {
            device,
            protocol,
            process: Some(process),
            frame: alloc::vec![0; MAX_FRAME],
        }
    }

    fn deadline() -> Result<Instant, Status> {
        Ok(Instant(
            unsafe { axon_sys::clock_get()? }
                .0
                .saturating_add(2_000_000_000),
        ))
    }

    fn call(&mut self, method: u16, data: &[u8], deadline: Instant) -> Result<&[u8], Status> {
        let endpoint = self
            .process
            .as_ref()
            .ok_or(Status::BAD_STATE)?
            .endpoint
            .as_handle();
        let request = header_for(self.protocol, method, data.len());
        if !valid_request(request, data.len()) {
            return Err(Status::INVALID_ARGS);
        }
        let reply = axon_sys::ipc::call(
            endpoint,
            request,
            data,
            &mut self.frame,
            Instant(deadline.0.saturating_add(500_000_000)),
        )?;
        if reply.header != header_for(self.protocol, method, reply.payload.len()) {
            return Err(Status::PROTOCOL_MISMATCH);
        }
        Ok(reply.payload)
    }

    pub fn read(&mut self, data: &mut [u8]) -> Result<usize, Status> {
        let reply = self.call(READ, &[], Self::deadline()?)?;
        if reply.is_empty() {
            return Ok(0);
        }
        let len = reply.len() - 1;
        if reply[0] != COMPLETE || len > data.len() {
            return Err(Status::PROTOCOL_MISMATCH);
        }
        data[..len].copy_from_slice(&reply[1..]);
        self.device.0.notify_queue(0);
        Ok(len)
    }

    pub fn wait_input(&mut self, timeout: Instant) -> Result<(), Status> {
        self.wait(WAIT, timeout)
    }

    fn wait(&mut self, method: u16, deadline: Instant) -> Result<(), Status> {
        loop {
            let &[flags] = self.call(method, &deadline.0.to_le_bytes(), deadline)? else {
                return Err(Status::PROTOCOL_MISMATCH);
            };
            if flags & !(INTERRUPT | COMPLETE) != 0 || (method == WAIT && flags & COMPLETE != 0) {
                return Err(Status::PROTOCOL_MISMATCH);
            }
            if flags & INTERRUPT != 0 {
                let status = self.device.0.interrupt_status();
                if status != 0 {
                    self.device.0.acknowledge_interrupt(status);
                }
                unsafe { axon_sys::irq_ack(self.device.1.as_handle())? };
            }
            if method == WAIT || flags & COMPLETE != 0 {
                return Ok(());
            }
            if flags == 0 || unsafe { axon_sys::clock_get()? }.0 >= deadline.0 {
                return Err(Status::TIMED_OUT);
            }
        }
    }

    pub fn send(&mut self, data: &[u8]) -> Result<(), Status> {
        if self.protocol == NET && !(14..=MAX_FRAME_LEN).contains(&data.len()) {
            return Err(Status::INVALID_ARGS);
        }
        for part in data.chunks(CAPACITY) {
            let deadline = Self::deadline()?;
            if !self.call(WRITE, part, deadline)?.is_empty() {
                return Err(Status::PROTOCOL_MISMATCH);
            }
            self.device.0.notify_queue(1);
            self.wait(COLLECT, deadline)?;
        }
        Ok(())
    }
}
