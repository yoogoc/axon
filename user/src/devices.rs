//! Trusted, colocated boot drivers. Only this process gets the driver record.
use axon_abi::{
    Handle, Instant, Status,
    bootstrap::{DriverMemory, VirtioLayout},
    ipc::MAX_FRAME,
};
use axon_devmgr::MatchedTransport;
use axon_virtio::{
    Error, Transport,
    dma::{Mmio, Queue},
    drivers::RNG_DEVICE_ID,
    rng::{self, ReadError},
};

pub struct Devices {
    scope: Handle,
    memory: DriverMemory,
    dma_resource: axon_sys::OwnedHandle,
    irq_resource: axon_sys::OwnedHandle,
    layout: VirtioLayout,
    available: [Option<MatchedTransport<Mmio>>; 32],
    inventory: axon_devmgr::DeviceTree,
    pending: Option<alloc::string::String>,
    pages: u8,
}
pub struct Device(
    pub Transport<Mmio>,
    pub axon_sys::OwnedHandle,
    pub usize,
    Option<DmaPage>,
);

struct DmaPage {
    region: Handle,
    address: u64,
    physical: u64,
    _pin: axon_sys::OwnedHandle,
}

impl DmaPage {
    fn allocate(region: Handle, issuer: Handle) -> Result<Self, Status> {
        use axon_sys::OwnedHandle;
        let size = DriverMemory::PAGE;
        let mut physical = 0u64;
        unsafe {
            let vmo = OwnedHandle::from_raw(axon_sys::vmo_create_contiguous(issuer, size, size)?);
            let (pin, count) = axon_sys::vmo_pin(
                issuer,
                vmo.as_handle(),
                0,
                size,
                core::ptr::addr_of_mut!(physical) as u64,
                1,
            )?;
            let pin = OwnedHandle::from_raw(pin);
            if count != 1 {
                return Err(Status::BAD_STATE);
            }
            let address = axon_sys::vmar_map(region, vmo.as_handle(), 0, 0, size, 1)?;
            Ok(Self {
                region,
                address,
                physical,
                _pin: pin,
            })
        }
    }
}

impl Drop for DmaPage {
    fn drop(&mut self) {
        if let Err(error) =
            unsafe { axon_sys::vmar_unmap(self.region, self.address, DriverMemory::PAGE) }
        {
            axon_rt::println!("virtio: DMA unmap failed: {error:?}");
        }
    }
}
pub struct DeviceCaps {
    pub mmio: u64,
    pub irq: u16,
    pub dma: axon_sys::OwnedHandle,
    pub irq_handle: axon_sys::OwnedHandle,
}
impl Drop for Device {
    fn drop(&mut self) {
        // Do not reclaim the driver's DMA pages while its queues are live.
        if let Err(error) = self.0.reset() {
            if let Some(page) = self.3.take() {
                core::mem::forget(page);
            }
            axon_rt::println!("virtio: reset during device cleanup failed: {error:?}");
        }
    }
}

fn driver_error(error: Error) -> Status {
    axon_rt::println!("virtio: {error:?}");
    Status::BAD_STATE
}
impl Devices {
    pub fn resource_authority(&self, key: &str) -> Option<&axon_sys::OwnedHandle> {
        match key {
            "resource.dma" => Some(&self.dma_resource),
            "resource.irq" => Some(&self.irq_resource),
            _ => None,
        }
    }
    /// # Safety
    /// Called once with the initial process's kernel-only bootstrap endpoint.
    /// Its VMAR mappings must be retained while any driver is live.
    pub unsafe fn receive(
        endpoint: Handle,
        scope: Handle,
    ) -> Result<(Self, axon_sys::OwnedHandle), Status> {
        let mut buf = alloc::vec![0; MAX_FRAME];
        let record = axon_sys::ipc::reply_recv(endpoint, None, &mut buf, Instant(0))?;
        let (memory, layout, reader, dma_resource, irq_resource) =
            VirtioLayout::unpack(record.header, record.payload)?;
        // SAFETY: a distinct entry installed by the kernel for this one-shot receiver.
        let reader = unsafe { axon_sys::OwnedHandle::from_raw(reader) };
        let align = DriverMemory::DMA_SIZE.next_power_of_two();
        if !memory.physical[0].is_multiple_of(align)
            || memory
                .physical
                .windows(2)
                .any(|pair| pair[0] + DriverMemory::PAGE != pair[1])
        {
            return Err(Status::INVALID_ADDRESS);
        }
        axon_rt::println!(
            "devmgr: {} contiguous DMA pages, alignment {align}",
            DriverMemory::PAGES
        );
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
                    let device = axon_devmgr::Device {
                        name: &path,
                        compatible: "virtio,mmio",
                        irq: Some(layout.irqs[i].into()),
                    };
                    *slot = inventory
                        .preprobe(device, transport)
                        .map_err(|_| Status::BAD_STATE)?;
                }
                Err(Error::NoDevice) => (),
                Err(error) => return Err(driver_error(error)),
            }
        }
        let _dma_resource = unsafe { axon_sys::OwnedHandle::from_raw(dma_resource) };
        let irq_resource = unsafe { axon_sys::OwnedHandle::from_raw(irq_resource) };
        Ok((
            Self {
                scope,
                memory,
                dma_resource: _dma_resource,
                irq_resource,
                layout,
                available,
                inventory,
                pending: None,
                pages: 0,
            },
            reader,
        ))
    }
    pub fn bind_pending(&mut self, instance: u64) -> Result<(), Status> {
        if let Some(path) = self.pending.as_deref() {
            self.inventory
                .bind_driver(path, instance)
                .map_err(|_| Status::BAD_STATE)?;
            self.pending = None;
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
        let (i, mut transport) =
            MatchedTransport::take(&mut self.available, id).map_err(|e| match e {
                axon_devmgr::Error::NotFound => Status::NOT_FOUND,
                _ => Status::BAD_STATE,
            })?;
        transport
            .initialize(required, optional)
            .map_err(driver_error)?;
        let address = self.layout.base + i as u64 * VirtioLayout::STRIDE;
        let irq = unsafe {
            axon_sys::OwnedHandle::from_raw(axon_sys::irq_create(
                self.irq_resource.as_handle(),
                u64::from(self.layout.irqs[i]),
            )?)
        };
        self.pending = Some(alloc::format!("/virtio_mmio@{address:x}"));
        axon_rt::println!(
            "devmgr: virtio-mmio[{i}] device={id} path=/virtio_mmio@{address:x} irq={}",
            self.layout.irqs[i]
        );
        Ok(Device(transport, irq, i, None))
    }

    pub fn bind_irq(
        &self,
        device: &Device,
        port: &axon_sys::OwnedHandle,
        key: u64,
    ) -> Result<(), Status> {
        unsafe { axon_sys::irq_bind(device.1.as_handle(), port.as_handle(), key) }
    }
    pub fn capabilities(&self, device: &Device) -> Result<DeviceCaps, Status> {
        let mmio = self
            .layout
            .base
            .checked_add(device.2 as u64 * VirtioLayout::STRIDE)
            .ok_or(Status::INVALID_ADDRESS)?;
        let irq = *self.layout.irqs.get(device.2).ok_or(Status::NOT_FOUND)?;
        Ok(DeviceCaps {
            mmio,
            irq,
            dma: self.dma_resource.restrict(axon_abi::Rights::MANAGE)?,
            irq_handle: device.1.try_clone()?,
        })
    }
    pub fn irq_port(&self, device: &Device, key: u64) -> Result<axon_sys::OwnedHandle, Status> {
        let port =
            unsafe { axon_sys::OwnedHandle::from_raw(axon_sys::port_create(self.scope, 4)?) };
        self.bind_irq(device, &port, key)?;
        Ok(port)
    }
    pub fn queue(&mut self, device: &mut Device, index: u32) -> Result<Queue, Status> {
        self.queue_window(device, index, 1)
    }
    pub fn queue_window(
        &mut self,
        device: &mut Device,
        index: u32,
        pages: usize,
    ) -> Result<Queue, Status> {
        let i = self.pages as usize;
        let end = i.checked_add(pages).ok_or(Status::NO_RESOURCES)?;
        if end > u8::MAX as usize {
            return Err(Status::NO_RESOURCES);
        }
        let physical = *self
            .memory
            .physical
            .get(i..end)
            .and_then(|p| p.first())
            .ok_or(Status::NO_RESOURCES)?;
        let page = self.memory.dma + i as u64 * DriverMemory::PAGE;
        // SAFETY: each zeroed root-owned frame is granted once and remains
        // pinned across all calls until the boot driver host terminates.
        // The receive path checked physical adjacency for the entire window.
        let queue =
            unsafe { Queue::attach_window(&mut device.0, index, page as usize, physical, pages) }
                .map_err(driver_error)?;
        self.pages = end as u8;
        Ok(queue)
    }
}

pub struct Rng {
    device: Device,
    queue: Queue,
    irq_port: axon_sys::OwnedHandle,
}

impl Rng {
    pub fn open(devices: &mut Devices, region: Handle) -> Result<Self, Status> {
        let mut device = devices.take(RNG_DEVICE_ID, 0, 0)?;
        let irq_port = devices.irq_port(&device, 1)?;
        let issuer = unsafe {
            axon_sys::OwnedHandle::from_raw(axon_sys::dma_resource_restrict(
                devices.dma_resource.as_handle(),
            )?)
        };
        let page = DmaPage::allocate(region, issuer.as_handle())?;
        let queue =
            unsafe { Queue::attach(&mut device.0, 0, page.address as usize, page.physical) }
                .map_err(driver_error)?;
        device.3 = Some(page);
        device.0.driver_ready().map_err(driver_error)?;
        Ok(Self {
            device,
            queue,
            irq_port,
        })
    }

    pub fn seed(&mut self) -> Result<u64, Status> {
        let mut bytes = [0; 16];
        self.fill(&mut bytes)?;
        axon_rt::println!("devmgr: dev.rng.0 returned {} bytes", bytes.len());
        Ok(u64::from_le_bytes(bytes[..8].try_into().unwrap()))
    }

    pub fn fill(&mut self, bytes: &mut [u8]) -> Result<(), Status> {
        // Leave time for the IPC reply before the two-second client deadline.
        let deadline = Instant(
            unsafe { axon_sys::clock_get()? }
                .0
                .saturating_add(1_000_000_000),
        );
        let result = rng::fill_with_wait(
            &mut self.device.0,
            &mut self.queue,
            bytes,
            || !matches!(unsafe { axon_sys::clock_get() }, Ok(now) if now.0 < deadline.0),
            |transport| {
                unsafe { axon_sys::port_wait(self.irq_port.as_handle(), deadline)? };
                let status = transport.interrupt_status();
                if status != 0 {
                    transport.acknowledge_interrupt(status);
                }
                unsafe { axon_sys::irq_ack(self.device.1.as_handle()) }
            },
        );
        result.map_err(|error| match error {
            ReadError::Wait(error) => error,
            ReadError::Timeout => Status::TIMED_OUT,
            ReadError::Device(Error::QueueUnavailable) => Status::SHOULD_WAIT,
            ReadError::Device(error) => driver_error(error),
        })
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
