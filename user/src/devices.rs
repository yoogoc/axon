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
    available: [Option<Transport<Mmio>>; 32],
    inventory: axon_devmgr::DeviceTree,
    pending: Option<alloc::string::String>,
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
        let mut inventory = axon_devmgr::DeviceTree::new(layout.irqs.len());
        let mut available = core::array::from_fn(|_| None);
        for (i, slot) in available.iter_mut().enumerate() {
            let offset = i as u64 * VirtioLayout::STRIDE;
            // SAFETY: the kernel validated the complete aperture. Construct each
            // exclusive register view once; probing only reads identification.
            let regs = unsafe { Mmio::new((memory.mmio + offset) as usize) };
            match Transport::new(regs) {
                Ok(transport) => {
                    let path = alloc::format!("/virtio_mmio@{:x}", layout.base + offset);
                    inventory
                        .enumerate(axon_devmgr::Device {
                            name: &path,
                            compatible: "virtio,mmio",
                            irq: Some(layout.irqs[i].into()),
                        })
                        .map_err(|_| Status::BAD_STATE)?;
                    *slot = Some(transport);
                }
                Err(Error::NoDevice) => (),
                Err(error) => return Err(driver_error(error)),
            }
        }
        Ok(Self {
            memory,
            layout,
            available,
            inventory,
            pending: None,
            pages: 0,
        })
    }
    pub fn bind_pending(&mut self, instance: u64) -> Result<(), Status> {
        if let Some(path) = self.pending.take() {
            self.inventory
                .bind_driver(&path, instance)
                .map_err(|_| Status::BAD_STATE)?;
        }
        Ok(())
    }
    pub fn finish_inventory(&mut self) -> axon_devmgr::DeviceTree {
        core::mem::replace(&mut self.inventory, axon_devmgr::DeviceTree::new(0))
    }
    pub fn take(&mut self, id: u32, required: u64, optional: u64) -> Result<Device, Status> {
        if self.pending.is_some() {
            return Err(Status::BAD_STATE);
        }
        for (i, slot) in self.available.iter_mut().enumerate() {
            if slot.as_ref().is_none_or(|dev| dev.info().device_id != id) {
                continue;
            }
            let mut transport = slot.take().unwrap();
            transport
                .initialize(required, optional)
                .map_err(driver_error)?;
            let address = self.layout.base + i as u64 * VirtioLayout::STRIDE;
            if id != RNG_DEVICE_ID {
                self.pending = Some(alloc::format!("/virtio_mmio@{address:x}"));
            }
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
