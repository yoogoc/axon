//! Trusted, colocated boot drivers. Only this process gets the driver record.
use axon_abi::{
    Handle, Instant, Status,
    bootstrap::{DriverMemory, VirtioLayout},
    ipc::MAX_FRAME,
};
use axon_virtio::{
    Error, Transport,
    dma::{Buffer, Mmio, Queue},
    drivers::RNG_DEVICE_ID,
};

pub struct Devices {
    memory: DriverMemory,
    layout: VirtioLayout,
    claimed: u32,
    pages: u8,
}
pub struct Device(pub Transport<Mmio>);
impl Drop for Device {
    fn drop(&mut self) {
        // Do not reclaim the driver's DMA pages while its queues are live.
        self.0.reset().expect("virtio reset");
    }
}

fn driver_error(error: Error) -> Status {
    axon_rt::println!("virtio: {error:?}");
    Status::BAD_STATE
}
impl Devices {
    /// # Safety
    /// Called once with the initial process's kernel-only bootstrap endpoint.
    /// Its VMAR mappings must be retained while any driver is live.
    pub unsafe fn receive(endpoint: Handle) -> Result<Self, Status> {
        let mut buf = alloc::vec![0; MAX_FRAME];
        let record = axon_sys::ipc::reply_recv(endpoint, None, &mut buf, Instant(0))?;
        let (memory, layout) = VirtioLayout::unpack(record.header, record.payload)?;
        Ok(Self {
            memory,
            layout,
            claimed: 0,
            pages: 0,
        })
    }
    pub fn take(&mut self, id: u32, required: u64, optional: u64) -> Result<Device, Status> {
        for i in 0..32 {
            if self.claimed & (1 << i) != 0 {
                continue;
            }
            // SAFETY: DTB-validated 16 KiB window. Each 512-byte transport is
            // handed out only once; inactive devices are never written.
            let regs = unsafe { Mmio::new(self.memory.mmio as usize + i * 512) };
            let Ok(mut transport) = Transport::new(regs) else {
                continue;
            };
            if transport.info().device_id != id {
                continue;
            }
            self.claimed |= 1 << i;
            transport
                .initialize(required, optional)
                .map_err(driver_error)?;
            let address = self.layout.base + i as u64 * VirtioLayout::STRIDE;
            axon_rt::println!(
                "devmgr: virtio-mmio[{i}] device={id} path=/virtio_mmio@{address:x} irq={}",
                self.layout.irqs[i]
            );
            return Ok(Device(transport));
        }
        Err(Status::NOT_FOUND)
    }
    pub fn queue(&mut self, device: &mut Device, index: u32) -> Result<Queue, Status> {
        let i = self.pages as usize;
        let physical = *self.memory.physical.get(i).ok_or(Status::NO_RESOURCES)?;
        self.pages += 1;
        let page = self.memory.dma + i as u64 * DriverMemory::PAGE;
        // SAFETY: each zeroed root-owned frame is granted once and remains
        // pinned across all calls until the boot driver host terminates.
        unsafe { Queue::attach(&mut device.0, index, page as usize, physical) }
            .map_err(driver_error)
    }
    pub fn entropy(&mut self) -> Result<[u8; 16], Status> {
        let mut device = self.take(RNG_DEVICE_ID, 0, 0)?;
        let mut queue = self.queue(&mut device, 0)?;
        device.0.driver_ready().map_err(driver_error)?;
        let mut bytes = [0; 16];
        let mut n = 0;
        while n < bytes.len() {
            let buf = Buffer {
                offset: 0,
                len: bytes.len() - n,
                writable: true,
            };
            queue.submit(&mut device.0, &[buf]).map_err(driver_error)?;
            let len = wait(&mut queue)?;
            if len == 0 {
                return Err(Status::BAD_STATE);
            }
            queue
                .read(0, &mut bytes[n..n + len])
                .map_err(driver_error)?;
            n += len;
        }
        // RNG is a synchronous boot-only probe. Reset the transport before
        // handing its page back, including zeroing the previous ring indices.
        drop(device);
        self.pages -= 1;
        let page = self.memory.dma + u64::from(self.pages) * DriverMemory::PAGE;
        // SAFETY: this exclusive queue has no pending DMA after device reset.
        // It was the last allocated page, and no other queue shares it.
        unsafe { core::ptr::write_bytes(page as *mut u8, 0, DriverMemory::PAGE as usize) };
        Ok(bytes)
    }
}

pub fn now_ms() -> Result<i64, Status> {
    // SAFETY: clock_get has no pointer or handle arguments.
    Ok((unsafe { axon_sys::clock_get()? }.0 / 1_000_000) as i64)
}
pub fn wait(queue: &mut Queue) -> Result<usize, Status> {
    let deadline = now_ms()? + 2000;
    loop {
        for _ in 0..128 {
            if let Some(n) = queue.poll().map_err(driver_error)? {
                return Ok(n);
            }
            core::hint::spin_loop();
        }
        if now_ms()? >= deadline {
            return Err(Status::TIMED_OUT);
        }
    }
}
