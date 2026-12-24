//! Only the first process is loaded by the kernel. Its child ELF is loaded
//! through the ordinary user VM and process syscall interfaces.
use crate::user::{Proc, Table};
use axon_abi::{Handle, MsgHeader, Rights, Status};
use axon_boot::{PAGE, elf::Elf};
use axon_hal::{
    data_frames::RamFrames,
    paging::MapFlags,
    slab::SlabAllocator,
    table_pages::TablePages,
    user_context::State,
    user_tables::{RamTablePages, UserContext},
};
use axon_object::{
    ObjectRef,
    capability::{CapTree, Grant},
    endpoint::{Endpoint, Message},
    quota::Quota,
    scope::{Scope, ScopedArc},
    scope_object::ScopeObject,
};
use axon_vm::{
    table_pages::ScopedTablePages,
    vmar::{MapRequest, Placement},
    vmo::Vmo,
};
type A = SlabAllocator;
pub(crate) struct DebugLog(axon_object::ObjectHeader<A>);
impl axon_object::KernelObject for DebugLog {
    fn base(&self) -> &axon_object::ObjectBase {
        self.0.base()
    }
}
type Created = axon_process::CreatedProcess<A, RamFrames, Table>;
fn map(
    child: &Created,
    base: u64,
    len: u64,
    prefix: usize,
    data: &[u8],
    flags: MapFlags,
) -> Result<ScopedArc<Vmo<A, RamFrames>, A>, Status> {
    let vmo = Vmo::anonymous(&child.scope, len, RamFrames)?;
    let mut offset = prefix;
    let mut rest = data;
    while !rest.is_empty() {
        let n = rest.len().min(PAGE - offset % PAGE);
        vmo.write_page(offset as u64, &rest[..n])?;
        offset += n;
        rest = &rest[n..];
    }
    attach_segment(child, &vmo, base, len, 0, flags)?;
    Ok(vmo)
}

fn attach_segment(
    child: &Created,
    vmo: &ScopedArc<Vmo<A, RamFrames>, A>,
    base: u64,
    len: u64,
    vmo_offset: u64,
    flags: MapFlags,
) -> Result<(), Status> {
    let start = child.root_vmar.vmar_info().range.start;
    // Init receives its own root VMAR, not permission to turn the archive
    // writable or change the access class of an ELF segment with protect.
    let mut rights = Rights::READ | Rights::MAP;
    if flags.writable {
        rights |= Rights::WRITE;
    }
    if flags.executable {
        rights |= Rights::EXEC;
    }
    child.root_vmar.map_with_rights(
        &child.scope,
        vmo,
        rights,
        MapRequest {
            placement: Placement::At(base.checked_sub(start).ok_or(Status::INVALID_ADDRESS)?),
            len,
            vmo_offset,
            flags,
        },
        || Err(Status::BAD_STATE),
    )?;
    Ok(())
}
fn export(
    child: &Created,
    owner: &Scope<A>,
    object: ObjectRef<A>,
    rights: Rights,
) -> Result<Handle, Status> {
    let now = crate::time::now();
    let cap = CapTree::new(
        owner,
        object,
        Grant {
            rights,
            badge: 0,
            expiry: None,
        },
        now,
    )?;
    child
        .process
        .resources()?
        .handles
        .insert_cap(&child.scope, cap.root(), now)
}
fn driver_memory(
    child: &Created,
    root: &Scope<A>,
    window: axon_hal::devices::Region,
    irqs: [u16; 32],
) -> Result<(axon_abi::bootstrap::DriverMemory, Handle, Handle), Status> {
    use axon_abi::bootstrap::DriverMemory;
    use axon_hal::paging::MemoryType;
    use axon_object::resource::MmioResource;

    if window.size as u64 != DriverMemory::MMIO_SIZE {
        return Err(Status::INVALID_ARGS);
    }
    let range = window.base as u64..(window.base + window.size) as u64;
    let resource = MmioResource::bootstrap(root, range.clone())?;
    let now = crate::time::now();
    let cap = CapTree::new(
        root,
        resource.clone(),
        Grant {
            rights: Rights::MANAGE,
            badge: 0,
            expiry: None,
        },
        now,
    )?;
    let registers = Vmo::physical(root, &resource, cap.root(), now, range)?;
    let attach = |vmo: &ScopedArc<Vmo<A, RamFrames>, A>, address, flags| {
        child.root_vmar.map(
            &child.scope,
            vmo,
            MapRequest {
                placement: Placement::At(address - child.root_vmar.vmar_info().range.start),
                vmo_offset: 0,
                len: vmo.size(),
                flags,
            },
            || Err(Status::BAD_STATE),
        )
    };
    let mmio = attach(
        &registers,
        axon_hal::devices::VirtioWindow::USER_BASE,
        MapFlags {
            memory: MemoryType::Device,
            ..MapFlags::USER_RW
        },
    )?;
    // Neither the DMA issuer nor a VMO handle leaves the kernel. Init gets
    // only its fixed queue mapping and the corresponding device addresses.
    let dma_resource = axon_object::resource::DmaResource::bootstrap(root)?;
    let authority = CapTree::new(
        root,
        dma_resource.clone(),
        Grant {
            rights: Rights::MANAGE,
            badge: 0,
            expiry: None,
        },
        now,
    )?;
    let pages = Vmo::contiguous_with(
        root,
        authority.root(),
        now,
        DriverMemory::DMA_SIZE,
        DriverMemory::DMA_SIZE.next_power_of_two(),
        RamFrames,
        |vmo| Ok(vmo.clone()),
    )?;
    let pin = pages.pin_dma(root, authority.root(), now, 0, DriverMemory::DMA_SIZE)?;
    let mut physical = [0; DriverMemory::PAGES];
    for (addr, page) in physical.iter_mut().zip(pin.addresses()) {
        *addr = page;
    }
    let dma = attach(&pages, 0x9001_0000u64, MapFlags::USER_RW)?;
    // Init is launched once, then the machine powers off. A fault or watchdog
    // exit need not reset the hardware, so even root teardown must not recycle
    // these frames. Only verified device reset could allow earlier reuse.
    static QUEUES: axon_hal::sync::Once<
        axon_vm::vmo::PinnedPages<A, axon_hal::data_frames::RamFrame>,
    > = axon_hal::sync::Once::new();
    QUEUES.set(pin).map_err(|_| Status::BAD_STATE)?;
    let dma_handle = export(child, root, dma_resource, Rights::MANAGE)?;
    let irq_resource = axon_object::resource::IrqResource::bootstrap(root, irqs)?;
    let irq_handle = export(child, root, irq_resource, Rights::MANAGE)?;
    Ok((
        DriverMemory {
            mmio: mmio.range.start,
            dma: dma.range.start,
            physical,
        },
        dma_handle,
        irq_handle,
    ))
}

pub fn run(
    image: &Elf<'_>,
    fuzz_seconds: u32,
    archive: &[u8],
    virtio: Option<(
        axon_hal::devices::VirtioWindow,
        axon_abi::bootstrap::VirtioLayout,
    )>,
    cpus: u32,
    memory: u64,
) -> Result<bool, Status> {
    let archive_pages = archive.len().div_ceil(PAGE) as u64;
    let quota = Quota {
        kernel_bytes: 36 << 20,
        objects: 672,
        handles: 608,
        phys_pages: 2304 + archive_pages,
    };
    let root = Scope::root(quota, SlabAllocator)?;
    let child = Proc::create(
        &root,
        Quota {
            kernel_bytes: 12 << 20,
            objects: 128,
            handles: 176,
            phys_pages: 512 + archive_pages,
        },
        "init",
        17,
        |owner| {
            Ok(TablePages::new(
                ScopedTablePages::new(owner, RamTablePages),
                virtio.map_or_else(UserContext::default, |(window, _)| {
                    UserContext::driver(window)
                }),
                owner.allocator(),
            ))
        },
    )?;
    const SP: u64 = 0x7000_0000;
    const FS: u64 = 0x8000_0000;
    let fs = map(
        &child,
        FS,
        archive.len() as u64,
        0,
        archive,
        MapFlags::USER_RO,
    )?;
    let mut shared = 0;
    for s in image.segments() {
        let flags = if s.executable {
            MapFlags::USER_RX
        } else if s.writable {
            MapFlags::USER_RW
        } else {
            MapFlags::USER_RO
        };
        // Reuse complete, immutable ELF pages from the validated BootFS VMO.
        // Copy partial pages so alignment padding and BSS remain zero, never
        // adjacent ELF bytes. Writable segments always have private backing.
        let mut skip = 0;
        if !s.writable && s.prefix == 0 && s.data.len() >= PAGE {
            let offset = s
                .data
                .as_ptr()
                .addr()
                .checked_sub(archive.as_ptr().addr())
                .ok_or(Status::INVALID_ADDRESS)?;
            if offset.is_multiple_of(PAGE) && s.data.len() <= archive.len().saturating_sub(offset) {
                skip = s.data.len() / PAGE * PAGE;
                attach_segment(&child, &fs, s.base, skip as u64, offset as u64, flags)?;
                shared += skip / PAGE;
            }
        }
        if s.len > skip as u64 {
            map(
                &child,
                s.base + skip as u64,
                s.len - skip as u64,
                s.prefix,
                &s.data[skip..],
                flags,
            )?;
        }
    }
    log::info!(target: "kernel.logd", "init: {shared} immutable ELF pages shared with bootfs");
    map(&child, SP - 65536, 65536, 0, &[], MapFlags::USER_RW)?;
    let thread = crate::user::create(&child.scope, &child.process, "init", 20)?;
    let endpoint = Endpoint::new(&child.scope)?;
    let boot = export(&child, &child.scope, endpoint.clone(), Rights::READ)?;
    let completion = Endpoint::new(&child.scope)?;
    let report_handle = export(&child, &child.scope, completion.clone(), Rights::READ)?;
    let scope = ScopeObject::bootstrap_with(&root, |s| {
        export(&child, &root, s.clone(), Rights::MANAGE | Rights::INSPECT)
    })?;
    let fs_handle = export(&child, &child.scope, fs, Rights::READ | Rights::INSPECT)?;
    let process = export(
        &child,
        &child.scope,
        child.process.clone(),
        Rights::MANAGE | Rights::INSPECT,
    )?;
    let region = export(
        &child,
        &child.scope,
        child.root_vmar.clone(),
        Rights::MAP | Rights::INSPECT,
    )?;
    let own = export(
        &child,
        &child.scope,
        thread.clone(),
        Rights::MANAGE | Rights::INSPECT,
    )?;
    let logger = root.create_object(axon_abi::ObjKind::DebugLog, |header| Ok(DebugLog(header)))?;
    let log = export(&child, &root, logger.clone(), Rights::WRITE)?;
    use axon_abi::bootstrap::Bootstrap;
    let mut payload = [0; 64];
    let drivers = if let Some((window, layout)) = virtio {
        let (memory, dma_resource, irq_resource) =
            driver_memory(&child, &root, window.region(), layout.irqs)?;
        let drivers = Endpoint::new(&child.scope)?;
        let handle = export(&child, &child.scope, drivers.clone(), Rights::READ)?;
        let reader = export(&child, &root, logger, Rights::READ)?;
        let record = Message::snapshot(
            &child.scope,
            axon_abi::bootstrap::VirtioLayout::HEADER,
            |body| layout.pack(memory, reader, dma_resource, irq_resource, body),
        )?;
        Endpoint::submit(&drivers, 0, record)?;
        handle
    } else {
        Handle::INVALID
    };
    let words = Bootstrap {
        scope,
        drivers,
        fuzz_seconds,
        base: FS,
        len: archive.len() as u64,
        cpus,
        memory,
        bootfs: fs_handle,
        log,
        process,
        region,
        thread: own,
        completion: report_handle,
    }
    .words();
    for (dst, w) in payload.as_chunks_mut::<8>().0.iter_mut().zip(words) {
        dst.copy_from_slice(&w.to_le_bytes());
    }
    Endpoint::submit(&endpoint, 0, Message::new(Bootstrap::HEADER, &payload)?)?;
    let call = Endpoint::submit(&completion, 0, Message::new(MsgHeader::default(), &[])?)?
        .ok_or(Status::BAD_STATE)?;
    thread.start(State::new(
        image.entry(),
        SP,
        boot.as_raw() as u64,
        report_handle.as_raw() as u64,
    ))?;
    let start = crate::time::now().0;
    let mut startup = None;
    loop {
        let exit = thread.thread_info().exit_code;
        if startup.is_none() {
            match call.try_reply() {
                Ok(report) => {
                    let payload = report.bytes();
                    if payload.len() != 16 {
                        return Err(Status::BAD_STATE);
                    }
                    let status = i64::from_le_bytes(payload[..8].try_into().unwrap());
                    let stage = u64::from_le_bytes(payload[8..].try_into().unwrap());
                    startup = Some((stage, Status::from_raw(status).ok_or(Status::BAD_STATE)?));
                }
                Err(Status::SHOULD_WAIT) if exit.is_none() => {}
                Err(error) => return Err(error),
            }
        }
        // Only a successful service handshake disables the startup watchdog.
        let serving = startup == Some((Bootstrap::SERVICE_READY, Status::OK)) && fuzz_seconds == 0;
        if let Some(code) = exit {
            let (stage, status) = startup.ok_or(Status::BAD_STATE)?;
            log::info!("init stage={stage} status={} exit={code}", status.as_raw());
            if status != Status::OK {
                return Err(status);
            }
            return if code == 0 {
                Ok(serving)
            } else {
                Err(Status::BAD_STATE)
            };
        }
        if !serving
            && crate::time::now().0 - start
                > 20_000_000_000 + u64::from(fuzz_seconds) * 1_000_000_000
        {
            return Err(Status::TIMED_OUT);
        }
        // This only observes init exit; checkpoint IPC never needs the boot
        // thread. Avoid preempting EL0 and allocating a timer every millisecond.
        crate::sched::sleep(core::time::Duration::from_millis(100));
    }
}
