//! Trusted boot driver supervisor. Only this process gets the driver record.
use crate::{plugin_process::PluginProcess, rng_wire::*};
use axon_abi::{
    Handle, Instant, Status,
    bootstrap::{DriverMemory, VirtioLayout},
    ipc::MAX_FRAME,
};
use axon_devmgr::MatchedTransport;
use axon_virtio::{
    Error, Transport,
    dma::{Mmio, Queue},
    drivers::{BLOCK_DEVICE_ID, RNG_DEVICE_ID},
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
    Option<DmaWindow>,
);

struct DmaWindow {
    vmo: axon_sys::OwnedHandle,
    physical: u64,
    _pin: axon_sys::OwnedHandle,
}

impl DmaWindow {
    fn allocate(issuer: Handle, pages: u64) -> Result<Self, Status> {
        use axon_sys::OwnedHandle;
        if !(1..=2).contains(&pages) {
            return Err(Status::INVALID_ARGS);
        }
        let size = DriverMemory::PAGE * pages;
        let mut addresses = [0u64; 2];
        unsafe {
            let vmo = OwnedHandle::from_raw(axon_sys::vmo_create_contiguous(issuer, size, size)?);
            let (pin, count) = axon_sys::vmo_pin(
                issuer,
                vmo.as_handle(),
                0,
                size,
                addresses.as_mut_ptr() as u64,
                pages,
            )?;
            let pin = OwnedHandle::from_raw(pin);
            let physical = addresses[0];
            if count != pages
                || (pages == 2 && physical.checked_add(DriverMemory::PAGE) != Some(addresses[1]))
            {
                return Err(Status::BAD_STATE);
            }
            Ok(Self {
                vmo,
                physical,
                _pin: pin,
            })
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
    pub fn duplex_worker(
        &mut self,
        fs: &axon_boot::BootFs<'static>,
        mut device: Device,
        protocol: u32,
    ) -> Result<crate::duplex::Duplex, Status> {
        let (key, name) = match protocol {
            crate::duplex_wire::PROTOCOL => ("dev.console.0", "virtio-console"),
            crate::duplex_wire::NET => ("dev.net.0", "virtio-net"),
            _ => return Err(Status::INVALID_ARGS),
        };
        let image =
            axon_boot::elf::Elf::parse(fs.get(name).ok_or(Status::NOT_FOUND)?, 183, 0x6000_0000)
                .map_err(|_| Status::INVALID_ARGS)?;
        let issuer = unsafe {
            axon_sys::OwnedHandle::from_raw(axon_sys::dma_resource_restrict(
                self.dma_resource.as_handle(),
            )?)
        };
        let window = device.3.insert(DmaWindow::allocate(issuer.as_handle(), 2)?);
        Queue::configure(&mut device.0, 0, window.physical).map_err(driver_error)?;
        Queue::configure(&mut device.0, 1, window.physical + DriverMemory::PAGE)
            .map_err(driver_error)?;
        let process = PluginProcess::driver(
            self.scope,
            &image,
            name,
            protocol,
            window.vmo.as_handle(),
            window.physical,
            &device.1,
        )?;
        device.0.driver_ready().map_err(driver_error)?;
        device.0.notify_queue(0);
        axon_rt::println!("devmgr: {key} worker={name} queues=0,1 irq=bound");
        Ok(crate::duplex::Duplex::new(device, process, protocol))
    }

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
    process: Option<PluginProcess>,
    device: Device,
}

pub struct BlockWorker {
    protocol: u32,
    frame: alloc::vec::Vec<u8>,
    device: Device,
    process: Option<PluginProcess>,
    sectors: u64,
}

impl BlockWorker {
    pub fn sector_count(&self) -> u64 {
        self.sectors
    }
}

impl BlockWorker {
    pub fn open(devices: &mut Devices, fs: &axon_boot::BootFs<'static>) -> Result<Self, Status> {
        Self::start(devices, fs, crate::block_wire::PROTOCOL)
    }

    pub fn journal(devices: &mut Devices, fs: &axon_boot::BootFs<'static>) -> Result<Self, Status> {
        Self::start(devices, fs, crate::block_wire::JOURNAL)
    }

    fn start(
        devices: &mut Devices,
        fs: &axon_boot::BootFs<'static>,
        protocol: u32,
    ) -> Result<Self, Status> {
        const READ_ONLY: u64 = 1 << 5;
        const FLUSH: u64 = 1 << 9;
        let (name, required, optional) = match protocol {
            crate::block_wire::PROTOCOL => ("dev.blk.0", READ_ONLY, 0),
            crate::block_wire::JOURNAL => ("journal", FLUSH, READ_ONLY),
            _ => return Err(Status::INVALID_ARGS),
        };
        let image = axon_boot::elf::Elf::parse(
            fs.get("virtio-blk").ok_or(Status::NOT_FOUND)?,
            183,
            0x6000_0000,
        )
        .map_err(|_| Status::INVALID_ARGS)?;
        let mut device = devices.take(BLOCK_DEVICE_ID, required, optional)?;
        if device.0.negotiated_features() & optional != 0 {
            return Err(Status::NOT_SUPPORTED);
        }
        let issuer = unsafe {
            axon_sys::OwnedHandle::from_raw(axon_sys::dma_resource_restrict(
                devices.dma_resource.as_handle(),
            )?)
        };
        let page = device.3.insert(DmaWindow::allocate(issuer.as_handle(), 1)?);
        Queue::configure(&mut device.0, 0, page.physical).map_err(driver_error)?;
        let sectors = u64::from(device.0.config32(0)) | (u64::from(device.0.config32(4)) << 32);
        let process = PluginProcess::driver(
            devices.scope,
            &image,
            "virtio-blk",
            protocol,
            page.vmo.as_handle(),
            page.physical,
            &device.1,
        )?;
        device.0.driver_ready().map_err(driver_error)?;
        axon_rt::println!("devmgr: {name} worker=virtio-blk queue=0 irq=bound");
        Ok(Self {
            protocol,
            frame: alloc::vec![0; MAX_FRAME],
            device,
            process: Some(process),
            sectors,
        })
    }

    fn transfer(&mut self, method: u16, payload: &[u8], output: &mut [u8]) -> Result<(), Status> {
        use crate::block_wire::{COLLECT, header};
        if !crate::block_wire::permits(self.protocol, header(method, payload.len())) {
            return Err(Status::NOT_SUPPORTED);
        }
        let process = self.process.as_ref().ok_or(Status::BAD_STATE)?;
        let endpoint = process.endpoint.as_handle();
        let deadline = Instant(
            unsafe { axon_sys::clock_get()? }
                .0
                .saturating_add(10_000_000_000),
        );
        let ack = axon_sys::ipc::call(
            endpoint,
            header(method, payload.len()),
            payload,
            &mut self.frame,
            deadline,
        )?;
        if ack.header != header(method, 0) {
            return Err(Status::PROTOCOL_MISMATCH);
        }
        drop(ack);
        self.device.0.notify_queue(0);
        loop {
            let reply =
                axon_sys::ipc::call(endpoint, header(COLLECT, 0), &[], &mut self.frame, deadline)?;
            if reply.header != header(COLLECT, reply.payload.len()) {
                return Err(Status::PROTOCOL_MISMATCH);
            }
            let status = self.device.0.interrupt_status();
            if status != 0 {
                self.device.0.acknowledge_interrupt(status);
            }
            unsafe { axon_sys::irq_ack(self.device.1.as_handle())? };
            match reply.payload {
                [] => continue,
                [2] => return Err(Status::NOT_SUPPORTED),
                [1] => return Err(Status::BAD_STATE),
                [data @ .., 0] if data.len() == output.len() => {
                    output.copy_from_slice(data);
                    return Ok(());
                }
                _ => return Err(Status::PROTOCOL_MISMATCH),
            }
        }
    }

    pub fn get_id(&mut self) -> Result<alloc::string::String, Status> {
        let mut output = [0; axon_virtio::block::ID_LEN];
        self.transfer(crate::block_wire::GET_ID, &[], &mut output)?;
        let end = output[..axon_virtio::block::ID_LEN]
            .iter()
            .position(|&byte| byte == 0)
            .unwrap_or(axon_virtio::block::ID_LEN);
        core::str::from_utf8(&output[..end])
            .map(alloc::string::String::from)
            .map_err(|_| Status::INVALID_ARGS)
    }

    pub fn read_sectors(&mut self, sector: u64, output: &mut [u8]) -> Result<(), Status> {
        if output.is_empty()
            || !output.len().is_multiple_of(512)
            || output.len() > crate::block_wire::MAX_READ
            || (output.len() / 512) as u64 > self.sectors.saturating_sub(sector)
        {
            return Err(Status::INVALID_ARGS);
        }
        let mut payload = [0; 12];
        payload[..8].copy_from_slice(&sector.to_le_bytes());
        payload[8..].copy_from_slice(&(output.len() as u32).to_le_bytes());
        self.transfer(crate::block_wire::READ, &payload, output)
    }

    pub fn write_sector(&mut self, sector: u64, data: &[u8; 512]) -> Result<(), Status> {
        if sector >= self.sectors {
            return Err(Status::INVALID_ARGS);
        }
        let mut payload = [0; 520];
        payload[..8].copy_from_slice(&sector.to_le_bytes());
        payload[8..].copy_from_slice(data);
        self.transfer(crate::block_wire::WRITE, &payload, &mut [])
    }

    pub fn flush(&mut self) -> Result<(), Status> {
        self.transfer(crate::block_wire::FLUSH, &[], &mut [])
    }
}

impl Drop for BlockWorker {
    fn drop(&mut self) {
        if let Some(process) = self.process.take() {
            let _ = process.dispose_unbound();
        }
    }
}

impl Rng {
    pub fn open(devices: &mut Devices, fs: &axon_boot::BootFs<'static>) -> Result<Self, Status> {
        let image = axon_boot::elf::Elf::parse(
            fs.get("virtio-rng").ok_or(Status::NOT_FOUND)?,
            183,
            0x6000_0000,
        )
        .map_err(|_| Status::INVALID_ARGS)?;
        let mut device = devices.take(RNG_DEVICE_ID, 0, 0)?;
        let issuer = unsafe {
            axon_sys::OwnedHandle::from_raw(axon_sys::dma_resource_restrict(
                devices.dma_resource.as_handle(),
            )?)
        };
        let page = device.3.insert(DmaWindow::allocate(issuer.as_handle(), 1)?);
        Queue::configure(&mut device.0, 0, page.physical).map_err(driver_error)?;
        let process = PluginProcess::rng(
            devices.scope,
            &image,
            page.vmo.as_handle(),
            page.physical,
            &device.1,
        )?;
        device.0.driver_ready().map_err(driver_error)?;
        axon_rt::println!("devmgr: dev.rng.0 worker=virtio-rng queue=0 irq=bound");
        Ok(Self {
            device,
            process: Some(process),
        })
    }

    pub fn seed(&mut self) -> Result<u64, Status> {
        let mut bytes = [0; 16];
        self.fill(&mut bytes)?;
        axon_rt::println!("devmgr: dev.rng.0 returned {} bytes", bytes.len());
        Ok(u64::from_le_bytes(bytes[..8].try_into().unwrap()))
    }

    pub fn fill(&mut self, mut bytes: &mut [u8]) -> Result<(), Status> {
        if bytes.len() > axon_virtio::dma::CAPACITY {
            return Err(Status::INVALID_ARGS);
        }
        // Leave time for the IPC reply before the two-second client deadline.
        let deadline = Instant(
            unsafe { axon_sys::clock_get()? }
                .0
                .saturating_add(1_000_000_000),
        );
        let endpoint = self
            .process
            .as_ref()
            .ok_or(Status::BAD_STATE)?
            .endpoint
            .as_handle();
        let mut frame = alloc::vec![0; MAX_FRAME];
        while !bytes.is_empty() {
            let ack = axon_sys::ipc::call(
                endpoint,
                header(SUBMIT, 8),
                &(bytes.len() as u64).to_le_bytes(),
                &mut frame,
                deadline,
            )?;
            if ack.header != header(SUBMIT, 0) {
                return Err(Status::PROTOCOL_MISMATCH);
            }
            drop(ack);
            self.device.0.notify_queue(0);
            loop {
                let sample = axon_sys::ipc::call(
                    endpoint,
                    header(COLLECT, 8),
                    &deadline.0.to_le_bytes(),
                    &mut frame,
                    deadline,
                )?;
                let len = sample.payload.len();
                if sample.header != header(COLLECT, len) || len > bytes.len() {
                    return Err(Status::PROTOCOL_MISMATCH);
                }
                let status = self.device.0.interrupt_status();
                if status != 0 {
                    self.device.0.acknowledge_interrupt(status);
                }
                unsafe { axon_sys::irq_ack(self.device.1.as_handle())? };
                if len != 0 {
                    bytes[..len].copy_from_slice(sample.payload);
                    bytes = &mut bytes[len..];
                    break;
                }
            }
        }
        Ok(())
    }
}

impl Drop for Rng {
    fn drop(&mut self) {
        if let Some(process) = self.process.take() {
            let _ = process.dispose_unbound();
        }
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
