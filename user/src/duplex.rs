use crate::{devices::DriverRef, duplex_wire::*};
use axon_abi::{Instant, Status, ipc::MAX_FRAME};
use axon_virtio::dma::CAPACITY;

pub struct Duplex {
    probe_rx: bool,
    pub driver: DriverRef,
    protocol: u32,
    frame: alloc::vec::Vec<u8>,
}

impl Duplex {
    pub fn new(driver: DriverRef, protocol: u32) -> Self {
        Self {
            probe_rx: true,
            driver,
            protocol,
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
        let endpoint = self.driver.borrow().endpoint()?;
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
        if self.protocol == NET
            && !self.probe_rx
            && self.driver.borrow().device.0.interrupt_status() == 0
        {
            return Ok(0);
        }
        self.probe_rx |= self.driver.borrow_mut().supervise()?;
        match self.read_once(data) {
            Ok(len) => Ok(len),
            Err(_) => {
                self.driver.borrow_mut().recover()?;
                self.probe_rx = true;
                Ok(0)
            }
        }
    }

    fn read_once(&mut self, data: &mut [u8]) -> Result<usize, Status> {
        self.probe_rx = false;
        let reply = self.call(READ, &[], Self::deadline()?)?;
        if reply.is_empty() {
            return Ok(0);
        }
        let len = reply.len() - 1;
        let flags = reply[0];
        if flags == 0
            || flags & !(COMPLETE | INTERRUPT) != 0
            || (flags & COMPLETE == 0 && len != 0)
            || len > data.len()
        {
            return Err(Status::PROTOCOL_MISMATCH);
        }
        data[..len].copy_from_slice(&reply[1..]);
        if flags & INTERRUPT != 0 {
            self.ack_interrupt()?;
        }
        if flags & COMPLETE != 0 {
            self.driver.borrow_mut().device.0.notify_queue(0);
        }
        Ok(len)
    }

    fn ack_interrupt(&mut self) -> Result<(), Status> {
        self.probe_rx = true;
        self.driver.borrow_mut().ack()
    }

    pub fn wait_input(&mut self, timeout: Instant) -> Result<(), Status> {
        if self.wait(WAIT, timeout).is_err() {
            self.driver.borrow_mut().recover()?;
            self.probe_rx = true;
        }
        Ok(())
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
                self.ack_interrupt()?;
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
            self.probe_rx |= self.driver.borrow_mut().supervise()?;
            if let Err(error) = self.send_once(part) {
                self.driver.borrow_mut().recover()?;
                self.probe_rx = true;
                if self.protocol == NET {
                    return Err(error);
                }
                axon_rt::println!("devmgr: console write completion unknown: {error:?}");
            }
        }
        Ok(())
    }

    fn send_once(&mut self, part: &[u8]) -> Result<(), Status> {
        let deadline = Self::deadline()?;
        if !self.call(WRITE, part, deadline)?.is_empty() {
            return Err(Status::PROTOCOL_MISMATCH);
        }
        self.driver.borrow_mut().device.0.notify_queue(1);
        self.wait(COLLECT, deadline)
    }
}
