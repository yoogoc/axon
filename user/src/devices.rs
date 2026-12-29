//! Trusted boot driver supervisor. Only this process gets the driver record.
use crate::{plugin_process::PluginProcess, rng_wire::*};
use alloc::rc::{Rc, Weak};
use axon_abi::{
    Handle, Instant, Status,
    bootstrap::{DriverMemory, VirtioLayout},
    ipc::MAX_FRAME,
};
use axon_devmgr::MatchedTransport;
use axon_virtio::{Error, RegisterIo, Transport};
use core::cell::RefCell;

pub struct Registers(axon_sys::OwnedHandle);

impl RegisterIo for Registers {
    fn read32(&self, offset: usize) -> u32 {
        unsafe { axon_sys::virtio_read(self.0.as_handle(), offset as u64) }.expect("virtio read")
    }

    fn write32(&mut self, offset: usize, value: u32) {
        unsafe { axon_sys::virtio_write(self.0.as_handle(), offset as u64, value) }
            .expect("virtio write")
    }
}

pub struct Devices {
    grants: &'static [axon_boot::drivers::Grant],
    drivers: Drivers,
    scope: Handle,
    dma_resource: alloc::rc::Rc<axon_sys::OwnedHandle>,
    irq_resource: Rc<axon_sys::OwnedHandle>,
    layout: VirtioLayout,
    available: [Option<MatchedTransport<Registers>>; 32],
    inventory: axon_devmgr::DeviceTree,
    pending: Option<alloc::string::String>,
}
pub struct Device(
    pub Transport<Registers>,
    axon_boot::drivers::Grant,
    Option<DmaWindow>,
    Option<Rc<axon_sys::OwnedHandle>>,
);

struct DmaWindow {
    vmo: axon_sys::OwnedHandle,
    physical: u64,
    pin: axon_sys::OwnedHandle,
    _owner: Rc<axon_sys::OwnedHandle>,
}

impl DmaWindow {
    fn allocate(
        owner: &Rc<axon_sys::OwnedHandle>,
        issuer: Handle,
        pages: u64,
    ) -> Result<Self, Status> {
        use axon_sys::OwnedHandle;
        if !(1..=2).contains(&pages) {
            return Err(Status::INVALID_ARGS);
        }
        let size = DriverMemory::PAGE * pages;
        unsafe {
            let (vmo, pin, physical) =
                axon_sys::dma_queue_create_in(owner.as_handle(), issuer, pages)?;
            let vmo = OwnedHandle::from_raw(vmo);
            let pin = OwnedHandle::from_raw(pin);
            if physical == 0
                || !physical.is_multiple_of(size)
                || physical.checked_add(size).is_none()
            {
                return Err(Status::BAD_STATE);
            }
            Ok(Self {
                vmo,
                physical,
                pin,
                _owner: owner.clone(),
            })
        }
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        if self.3.is_none() {
            return;
        }
        // Do not reclaim the driver's DMA pages while its queues are live.
        if let Err(error) = self.0.reset() {
            if let Some(page) = self.2.take() {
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

pub type DriverRef = Rc<RefCell<Driver>>;
pub type Drivers = alloc::collections::BTreeMap<&'static str, Weak<RefCell<Driver>>>;

pub struct Driver {
    generation: u64,
    original: &'static [u8],
    candidate: Option<&'static [u8]>,
    supervisor: axon_realmd::Supervisor,
    features: u64,
    identity: u64,
    pub device: Device,
    process: Option<PluginProcess>,
    irq: Option<axon_sys::OwnedHandle>,
    irq_resource: Rc<axon_sys::OwnedHandle>,
    pub realm_scope: Rc<axon_sys::OwnedHandle>,
    authority: alloc::rc::Rc<axon_sys::OwnedHandle>,
    image: &'static [u8],
    protocol: u32,
    name: &'static str,
    key: &'static str,
    queues: u64,
}

impl Driver {
    pub fn generation(&self) -> Option<u64> {
        self.process.as_ref().map(|_| self.generation)
    }

    pub fn scope_handle(&self) -> Option<Handle> {
        self.process.as_ref().map(PluginProcess::scope_handle)
    }

    fn identity(device: &Device, protocol: u32) -> Result<u64, Status> {
        match protocol {
            crate::block_wire::PROTOCOL | crate::block_wire::JOURNAL => {
                Ok(u64::from(device.0.config32(0)) | (u64::from(device.0.config32(4)) << 32))
            }
            crate::duplex_wire::NET => {
                let mut bytes = [0; 8];
                bytes[..6]
                    .copy_from_slice(&axon_virtio::net::mac(&device.0).ok_or(Status::BAD_STATE)?);
                Ok(u64::from_le_bytes(bytes))
            }
            _ => Ok(0),
        }
    }

    fn open(
        devices: &mut Devices,
        fs: &axon_boot::BootFs<'static>,
        device: Device,
        protocol: u32,
    ) -> Result<DriverRef, Status> {
        let (key, name, queues) = match protocol {
            PROTOCOL => ("dev.rng.0", "virtio-rng", 1),
            crate::block_wire::PROTOCOL => ("dev.blk.0", "virtio-blk", 1),
            crate::block_wire::JOURNAL => ("journal", "virtio-blk", 1),
            crate::duplex_wire::PROTOCOL => ("dev.console.0", "virtio-console", 2),
            crate::duplex_wire::NET => ("dev.net.0", "virtio-net", 2),
            _ => return Err(Status::INVALID_ARGS),
        };
        if device.1.key != key || device.1.plugin != name || u64::from(device.1.dma_pages) != queues
        {
            return Err(Status::ACCESS_DENIED);
        }
        let realm_scope = device.3.clone().ok_or(Status::BAD_STATE)?;
        let original = fs.get(name).ok_or(Status::NOT_FOUND)?;
        let mut driver = Self {
            generation: 1,
            original,
            candidate: fs.get(&alloc::format!("{name}.next")),
            supervisor: axon_realmd::Supervisor::default(),
            features: device.0.negotiated_features(),
            identity: Self::identity(&device, protocol)?,
            device,
            process: None,
            irq: None,
            irq_resource: devices.irq_resource.clone(),
            realm_scope,
            authority: devices.dma_resource.clone(),
            image: original,
            protocol,
            name,
            key,
            queues,
        };
        driver.launch()?;
        let rings = if queues == 1 { "queue=0" } else { "queues=0,1" };
        axon_rt::println!(
            "devmgr: {key} worker={name} {rings} irq=bound dma_pages={queues} grant=one-shot"
        );
        let driver = Rc::new(RefCell::new(driver));
        devices.drivers.insert(key, Rc::downgrade(&driver));
        Ok(driver)
    }

    fn launch(&mut self) -> Result<(), Status> {
        if self.process.is_some() || self.device.2.is_some() || self.irq.is_some() {
            return Err(Status::BAD_STATE);
        }
        let image = axon_boot::elf::Elf::parse(self.image, 183, 0x6000_0000)
            .map_err(|_| Status::INVALID_ARGS)?;
        let irq = self.irq.insert(unsafe {
            axon_sys::OwnedHandle::from_raw(axon_sys::irq_create_in(
                self.realm_scope.as_handle(),
                self.irq_resource.as_handle(),
                u64::from(self.device.1.irq),
            )?)
        });
        let window = self.device.2.insert(DmaWindow::allocate(
            &self.realm_scope,
            self.authority.as_handle(),
            self.queues,
        )?);
        for index in 0..self.queues {
            unsafe {
                axon_sys::virtio_queue_bind(
                    self.device.0.registers().0.as_handle(),
                    irq.as_handle(),
                    window.pin.as_handle(),
                    index as u32,
                )?;
            }
        }
        self.process = Some(PluginProcess::driver(
            self.realm_scope.as_handle(),
            &image,
            self.name,
            self.protocol,
            window.vmo.as_handle(),
            window.physical,
            irq,
        )?);
        self.device.0.driver_ready().map_err(driver_error)?;
        if self.queues == 2 {
            self.device.0.notify_queue(0);
        }
        Ok(())
    }

    fn retire(&mut self) -> Result<(), Status> {
        let mut failure = None;
        if let Some(process) = self.process.take() {
            if let Err(error) = process.dispose_unbound() {
                failure = Some(error);
            }
        }
        if let Some(irq) = &self.irq {
            match unsafe { axon_sys::irq_ack(irq.as_handle()) } {
                Ok(()) | Err(Status::NOT_FOUND) => {}
                Err(error) => {
                    if failure.is_none() {
                        failure = Some(error);
                    }
                }
            };
        }
        drop(self.irq.take());
        if let Err(error) = self.device.0.reset().map_err(driver_error) {
            axon_rt::println!(
                "devmgr: {} reset failed; retaining DMA pin for retry",
                self.key
            );
            return Err(failure.unwrap_or(error));
        }
        drop(self.device.2.take());
        failure.map_or(Ok(()), Err)
    }

    pub fn shutdown(&mut self) -> Result<(), Status> {
        self.retire()?;
        self.device.3.take();
        let handle = self.device.0.registers().0.as_handle();
        unsafe {
            axon_sys::scope_dispose(self.realm_scope.as_handle(), Instant(0))?;
            if axon_sys::virtio_read(handle, 8) != Err(Status::BAD_STATE)
                || axon_sys::virtio_write(handle, 0x70, 0) != Err(Status::BAD_STATE)
            {
                return Err(Status::BAD_STATE);
            }
        }
        Ok(())
    }

    pub fn recover(&mut self) -> Result<(), Status> {
        use axon_realmd::{RestartLimits, RestartPolicy};
        self.retire()?;
        let now = unsafe { axon_sys::clock_get()? }.0;
        self.supervisor.report_exit(
            true,
            now,
            RestartLimits {
                policy: RestartPolicy::OnFailure,
                max_retries: 3,
                initial_delay: 0,
                max_delay: 0,
            },
        );
        if self.supervisor.take_due(now).is_none() {
            return Err(Status::NO_RESOURCES);
        }
        let generation = self.generation.checked_add(1).ok_or(Status::NO_RESOURCES)?;
        self.relaunch()?;
        self.generation = generation;
        axon_rt::println!(
            "devmgr: {} recovered generation={} irq=bound dma=fresh",
            self.key,
            generation
        );
        Ok(())
    }

    pub fn replace(&mut self, expected: u64, target: &str) -> Result<u64, Status> {
        if self.generation() != Some(expected) {
            return Err(Status::BAD_STATE);
        }
        let generation = expected.checked_add(1).ok_or(Status::NO_RESOURCES)?;
        let candidate = match target {
            "original" => self.original,
            "next" => self.candidate.ok_or(Status::NOT_FOUND)?,
            _ => return Err(Status::INVALID_ARGS),
        };
        axon_boot::elf::Elf::parse(candidate, 183, 0x6000_0000)
            .map_err(|_| Status::INVALID_ARGS)?;
        self.retire()?;
        let previous = core::mem::replace(&mut self.image, candidate);
        if let Err(error) = self.relaunch() {
            self.image = previous;
            self.retire()?;
            self.relaunch()?;
            axon_rt::println!("devmgr: {} rolled back generation={expected}", self.key);
            return Err(error);
        }
        self.generation = generation;
        Ok(generation)
    }

    fn relaunch(&mut self) -> Result<(), Status> {
        let optional = if self.protocol == crate::block_wire::JOURNAL {
            1 << 5
        } else {
            0
        };
        let features = self
            .device
            .0
            .initialize(self.features, optional)
            .map_err(driver_error)?;
        if features != self.features
            || Self::identity(&self.device, self.protocol)? != self.identity
        {
            return Err(Status::BAD_STATE);
        }
        if let Err(error) = self.launch() {
            self.retire()?;
            return Err(error);
        }
        Ok(())
    }

    pub fn supervise(&mut self) -> Result<bool, Status> {
        self.check_exception(Instant(0))
    }

    fn check_exception(&mut self, until: Instant) -> Result<bool, Status> {
        let process = self.process.as_ref().ok_or(Status::BAD_STATE)?;
        if process.exception(until)?.is_none() {
            return Ok(false);
        }
        self.recover()?;
        Ok(true)
    }

    pub fn endpoint(&self) -> Result<Handle, Status> {
        Ok(self
            .process
            .as_ref()
            .ok_or(Status::BAD_STATE)?
            .endpoint
            .as_handle())
    }

    pub fn ack(&mut self) -> Result<(), Status> {
        let status = self.device.0.interrupt_status();
        if status != 0 {
            self.device.0.acknowledge_interrupt(status);
        }
        let irq = self.irq.as_ref().ok_or(Status::BAD_STATE)?;
        unsafe { axon_sys::irq_ack(irq.as_handle()) }
    }
}

impl Drop for Driver {
    fn drop(&mut self) {
        if let Some(process) = self.process.take() {
            let _ = process.dispose_unbound();
        }
    }
}

impl Devices {
    pub fn duplex_worker(
        &mut self,
        fs: &axon_boot::BootFs<'static>,
        device: Device,
        protocol: u32,
    ) -> Result<crate::duplex::Duplex, Status> {
        Ok(crate::duplex::Duplex::new(
            Driver::open(self, fs, device, protocol)?,
            protocol,
        ))
    }

    /// # Safety
    /// Called once with the initial process's kernel-only bootstrap endpoint.
    pub unsafe fn receive(
        endpoint: Handle,
        scope: Handle,
        grants: &'static [axon_boot::drivers::Grant],
    ) -> Result<(Self, axon_sys::OwnedHandle), Status> {
        let mut buf = alloc::vec![0; MAX_FRAME];
        let record = axon_sys::ipc::reply_recv(endpoint, None, &mut buf, Instant(0))?;
        let (memory, layout, reader, dma_resource, irq_resource) =
            VirtioLayout::unpack(record.header, record.payload)?;
        // SAFETY: a distinct entry installed by the kernel for this one-shot receiver.
        let reader = unsafe { axon_sys::OwnedHandle::from_raw(reader) };
        let mut inventory = axon_devmgr::DeviceTree::new(layout.irqs.len());
        let mut available = core::array::from_fn(|_| None);
        for (i, slot) in available.iter_mut().enumerate() {
            let offset = i as u64 * VirtioLayout::STRIDE;
            let handle = memory.devices[i];
            let Some(grant) = grants.iter().find(|grant| usize::from(grant.slot) == i) else {
                if handle != Handle::INVALID {
                    return Err(Status::ACCESS_DENIED);
                }
                continue;
            };
            if handle == Handle::INVALID || layout.irqs[i] != u16::from(grant.irq) {
                return Err(Status::ACCESS_DENIED);
            }
            let regs = Registers(unsafe { axon_sys::OwnedHandle::from_raw(handle) });
            if unsafe { axon_sys::virtio_read(handle, VirtioLayout::STRIDE) }
                != Err(Status::ACCESS_DENIED)
                || unsafe { axon_sys::virtio_write(handle, 0x80, 0) } != Err(Status::ACCESS_DENIED)
            {
                return Err(Status::BAD_STATE);
            }
            match Transport::new(regs) {
                Ok(transport) => {
                    if transport.info().device_id != u32::from(grant.device) {
                        return Err(Status::ACCESS_DENIED);
                    }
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
                Err(error) => return Err(driver_error(error)),
            }
        }
        let dma_resource = unsafe { axon_sys::OwnedHandle::from_raw(dma_resource) };
        let irq_resource = unsafe { axon_sys::OwnedHandle::from_raw(irq_resource) };
        Ok((
            Self {
                grants,
                scope,
                drivers: Drivers::new(),
                dma_resource: alloc::rc::Rc::new(dma_resource),
                irq_resource: Rc::new(irq_resource),
                layout,
                available,
                inventory,
                pending: None,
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
    pub fn take_drivers(&mut self) -> Drivers {
        core::mem::take(&mut self.drivers)
    }

    pub fn finish_inventory(&mut self) -> axon_devmgr::DeviceTree {
        core::mem::replace(&mut self.inventory, axon_devmgr::DeviceTree::new(0))
    }
    pub fn take(&mut self, key: &str, required: u64, optional: u64) -> Result<Device, Status> {
        if self.pending.is_some() {
            return Err(Status::BAD_STATE);
        }
        let grant = *self
            .grants
            .iter()
            .find(|grant| grant.key == key)
            .ok_or(Status::ACCESS_DENIED)?;
        let i = usize::from(grant.slot);
        let id = u32::from(grant.device);
        let slot = &mut self.available[i];
        if slot
            .as_ref()
            .and_then(|probe| probe.plugin().strip_prefix("@axon/"))
            != Some(grant.plugin)
        {
            return Err(Status::ACCESS_DENIED);
        }
        let (_, mut transport) =
            MatchedTransport::take(core::slice::from_mut(slot), id).map_err(|e| match e {
                axon_devmgr::Error::NotFound => Status::NOT_FOUND,
                _ => Status::BAD_STATE,
            })?;
        let pages = if grant.dma_pages == 1 { 21 } else { 26 };
        let realm_scope = unsafe {
            let scope = axon_sys::OwnedHandle::from_raw(axon_sys::scope_create(
                self.scope,
                320 << 10,
                16,
                8,
                pages,
            )?);
            let handle = transport.registers().0.as_handle();
            let owner = scope.as_handle();
            let dma = self.dma_resource.as_handle();
            let irq = self.irq_resource.as_handle();
            let pages = u64::from(grant.dma_pages);
            if axon_sys::irq_create_in(owner, irq, grant.irq.into()) != Err(Status::ACCESS_DENIED)
                || axon_sys::dma_queue_create_in(owner, dma, pages) != Err(Status::ACCESS_DENIED)
                || axon_sys::dma_queue_grant(dma, pages) != Err(Status::ACCESS_DENIED)
                || axon_sys::dma_resource_restrict(dma) != Err(Status::ACCESS_DENIED)
            {
                return Err(Status::BAD_STATE);
            }
            if axon_sys::virtio_read(handle, 0x70) != Err(Status::ACCESS_DENIED)
                || axon_sys::virtio_write(handle, 0x70, 0) != Err(Status::ACCESS_DENIED)
                || axon_sys::virtio_claim(handle, self.scope) != Err(Status::ACCESS_DENIED)
            {
                return Err(Status::BAD_STATE);
            }
            axon_sys::virtio_claim(handle, scope.as_handle())?;
            let other_line = self.layout.irqs[i ^ 1];
            if axon_sys::irq_create_in(owner, irq, other_line.into()) != Err(Status::ACCESS_DENIED)
                || axon_sys::dma_queue_create_in(owner, dma, 3 - pages)
                    != Err(Status::ACCESS_DENIED)
            {
                return Err(Status::BAD_STATE);
            }
            if axon_sys::virtio_claim(handle, scope.as_handle()) != Err(Status::BAD_STATE)
                || axon_sys::virtio_read(handle, VirtioLayout::STRIDE) != Err(Status::ACCESS_DENIED)
                || axon_sys::virtio_write(handle, 0x80, 0) != Err(Status::ACCESS_DENIED)
            {
                return Err(Status::BAD_STATE);
            }
            Rc::new(scope)
        };
        transport
            .initialize(required, optional)
            .map_err(driver_error)?;
        let address = self.layout.base + i as u64 * VirtioLayout::STRIDE;
        self.pending = Some(alloc::format!("/virtio_mmio@{address:x}"));
        axon_rt::println!(
            "devmgr: virtio-mmio[{i}] device={id} path=/virtio_mmio@{address:x} irq={} service={key} dma_pages={}",
            self.layout.irqs[i],
            grant.dma_pages
        );
        Ok(Device(transport, grant, None, Some(realm_scope)))
    }
}

pub struct Rng {
    driver: DriverRef,
}

pub struct BlockWorker {
    protocol: u32,
    frame: alloc::vec::Vec<u8>,
    driver: DriverRef,
    sectors: u64,
}

impl BlockWorker {
    pub fn generation(&self) -> Option<u64> {
        self.driver.borrow().generation()
    }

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
        let (required, optional) = match protocol {
            crate::block_wire::PROTOCOL => (READ_ONLY, 0),
            crate::block_wire::JOURNAL => (FLUSH, READ_ONLY),
            _ => return Err(Status::INVALID_ARGS),
        };
        let key = if protocol == crate::block_wire::JOURNAL {
            "journal"
        } else {
            "dev.blk.0"
        };
        let device = devices.take(key, required, optional)?;
        if device.0.negotiated_features() & optional != 0 {
            return Err(Status::NOT_SUPPORTED);
        }
        let sectors = u64::from(device.0.config32(0)) | (u64::from(device.0.config32(4)) << 32);
        Ok(Self {
            protocol,
            frame: alloc::vec![0; MAX_FRAME],
            driver: Driver::open(devices, fs, device, protocol)?,
            sectors,
        })
    }

    fn transfer(&mut self, method: u16, payload: &[u8], output: &mut [u8]) -> Result<(), Status> {
        self.driver.borrow_mut().supervise()?;
        let result = self.transfer_once(method, payload, output);
        if matches!(
            result,
            Err(Status::TIMED_OUT
                | Status::PEER_CLOSED
                | Status::PROTOCOL_MISMATCH
                | Status::CANCELED)
        ) {
            self.driver.borrow_mut().recover()?;
        }
        result
    }

    fn transfer_once(
        &mut self,
        method: u16,
        payload: &[u8],
        output: &mut [u8],
    ) -> Result<(), Status> {
        use crate::block_wire::{COLLECT, header};
        if !crate::block_wire::permits(self.protocol, header(method, payload.len())) {
            return Err(Status::NOT_SUPPORTED);
        }
        let endpoint = self.driver.borrow().endpoint()?;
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
        self.driver.borrow_mut().device.0.notify_queue(0);
        loop {
            let reply =
                axon_sys::ipc::call(endpoint, header(COLLECT, 0), &[], &mut self.frame, deadline)?;
            if reply.header != header(COLLECT, reply.payload.len()) {
                return Err(Status::PROTOCOL_MISMATCH);
            }
            self.driver.borrow_mut().ack()?;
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

impl Driver {
    pub fn crash(&mut self) -> Result<u64, Status> {
        if self.protocol != PROTOCOL && self.supervisor.attempts() >= 3 {
            return Err(Status::NO_RESOURCES);
        }
        let endpoint = self.endpoint()?;
        let [lo, hi] = axon_abi::MsgHeader {
            protocol: self.protocol,
            flags: axon_abi::MsgHeader::ONEWAY,
            ..Default::default()
        }
        .words()?;
        unsafe { axon_sys::ipc_send(endpoint, lo, hi, 0)? };
        match self.check_exception(crate::plugin_process::deadline()?) {
            Ok(true) => Ok(self.generation),
            Ok(false) => Err(Status::TIMED_OUT),
            Err(Status::NO_RESOURCES)
                if self.supervisor.status() == axon_realmd::RestartStatus::CircuitOpen =>
            {
                Ok(0)
            }
            Err(error) => Err(error),
        }
    }
}

impl Rng {
    pub fn open(devices: &mut Devices, fs: &axon_boot::BootFs<'static>) -> Result<Self, Status> {
        let device = devices.take("dev.rng.0", 0, 0)?;
        Ok(Self {
            driver: Driver::open(devices, fs, device, PROTOCOL)?,
        })
    }

    pub fn seed(&mut self) -> Result<u64, Status> {
        let mut bytes = [0; 16];
        self.fill(&mut bytes)?;
        axon_rt::println!("devmgr: dev.rng.0 returned {} bytes", bytes.len());
        Ok(u64::from_le_bytes(bytes[..8].try_into().unwrap()))
    }

    pub fn supervise(&mut self) -> Result<(), Status> {
        self.driver.borrow_mut().supervise().map(|_| ())
    }

    pub fn fill(&mut self, bytes: &mut [u8]) -> Result<(), Status> {
        self.supervise()?;
        let result = self.fill_once(bytes);
        if matches!(
            result,
            Err(Status::TIMED_OUT
                | Status::PEER_CLOSED
                | Status::PROTOCOL_MISMATCH
                | Status::CANCELED)
        ) {
            bytes.fill(0);
            self.driver.borrow_mut().recover()?;
        }
        result
    }

    fn fill_once(&mut self, mut bytes: &mut [u8]) -> Result<(), Status> {
        if bytes.len() > axon_virtio::dma::CAPACITY {
            return Err(Status::INVALID_ARGS);
        }
        // Leave time for the IPC reply before the two-second client deadline.
        let deadline = Instant(
            unsafe { axon_sys::clock_get()? }
                .0
                .saturating_add(1_000_000_000),
        );
        let endpoint = self.driver.borrow().endpoint()?;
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
            self.driver.borrow_mut().device.0.notify_queue(0);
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
                self.driver.borrow_mut().ack()?;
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

pub fn now_ms() -> Result<i64, Status> {
    // SAFETY: clock_get has no pointer or handle arguments.
    Ok((unsafe { axon_sys::clock_get()? }.0 / 1_000_000) as i64)
}
