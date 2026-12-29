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
pub(crate) struct VirtioDevice {
    header: axon_object::ObjectHeader<A>,
    pub slot: axon_hal::devices::VirtioSlot,
    pub issuer: axon_abi::Koid,
    pub claims: ScopedArc<axon_object::resource::DriverClaims, A>,
    pub irq: u32,
    pub queues: u32,
    pub gate: axon_hal::sync::SpinLock<Option<axon_object::scope::ScopeControl<A>>>,
}

impl axon_object::KernelObject for VirtioDevice {
    fn base(&self) -> &axon_object::ObjectBase {
        self.header.base()
    }
}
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
    window: axon_hal::devices::VirtioWindow,
    irqs: [u16; 32],
    grants: &[axon_boot::drivers::Grant],
) -> Result<(axon_abi::bootstrap::DriverMemory, Handle, Handle), Status> {
    use axon_abi::bootstrap::DriverMemory;
    let mut devices = [Handle::INVALID; 32];
    let claims = root.allocate_arc(axon_object::resource::DriverClaims::default())?;
    for grant in grants {
        let index = usize::from(grant.slot);
        let slot = window.slot(index).ok_or(Status::INVALID_ARGS)?;
        if slot.read(8)? != u32::from(grant.device) || irqs[index] != u16::from(grant.irq) {
            return Err(Status::ACCESS_DENIED);
        }
        let device = child
            .scope
            .create_object(axon_abi::ObjKind::Resource, |header| {
                Ok(VirtioDevice {
                    header,
                    slot,
                    issuer: root.id(),
                    claims: claims.clone(),
                    irq: irqs[index].into(),
                    queues: grant.dma_pages.into(),
                    gate: axon_hal::sync::SpinLock::new(None),
                })
            })?;
        devices[index] = export(
            child,
            &child.scope,
            device,
            Rights::READ | Rights::WRITE | Rights::MANAGE,
        )?;
    }
    let dma_resource = axon_object::resource::DmaResource::for_drivers(root, claims.clone())?;
    let dma_handle = export(child, root, dma_resource, Rights::MANAGE)?;
    let irq_resource = axon_object::resource::IrqResource::for_drivers(root, irqs, claims)?;
    let irq_handle = export(child, root, irq_resource, Rights::MANAGE)?;
    Ok((DriverMemory { devices }, dma_handle, irq_handle))
}

pub fn run(
    image: &Elf<'_>,
    fuzz_seconds: u32,
    archive: &[u8],
    grants: &[axon_boot::drivers::Grant],
    virtio: Option<(
        axon_hal::devices::VirtioWindow,
        axon_abi::bootstrap::VirtioLayout,
    )>,
    cpus: u32,
    memory: u64,
) -> Result<bool, Status> {
    let archive_pages = archive.len().div_ceil(PAGE) as u64;
    const DRIVER_QUEUE_OBJECTS: u64 = 5 * 2;
    const TMP_MAPPING_OBJECTS: u64 = 2 * (1 + 8);
    const TMP_SOURCE_OBJECTS: u64 = 2 * 4;
    const TMP_SOURCE_HANDLES: u64 = 2 * 3;
    const TMP_STREAM_OBJECTS: u64 = 2 * 40;
    const TMP_STREAM_HANDLES: u64 = 2 * 8;
    const TMP_STORAGE_SLOTS: u64 = 16 + 1;
    const TMP_STORAGE_HANDLES: u64 = TMP_STORAGE_SLOTS * 2;
    const TMP_STORAGE_PAGES: u64 = 16 + 3 + 4;
    let quota = Quota {
        kernel_bytes: (36 << 20) + 3 * (2304 << 10) + TMP_STORAGE_SLOTS * (64 << 10),
        objects: 672
            + DRIVER_QUEUE_OBJECTS
            + TMP_MAPPING_OBJECTS
            + TMP_SOURCE_OBJECTS
            + TMP_STREAM_OBJECTS
            + TMP_STORAGE_SLOTS * 2
            + 30,
        handles: 608 + TMP_SOURCE_HANDLES + TMP_STREAM_HANDLES + 2 * 28 + TMP_STORAGE_HANDLES + 56,
        phys_pages: 2304 + archive_pages + 3 * 160 + TMP_STORAGE_PAGES,
    };
    let root = Scope::root(quota, SlabAllocator)?;
    let child = Proc::create(
        &root,
        Quota {
            kernel_bytes: 12 << 20,
            objects: 128 + TMP_SOURCE_OBJECTS,
            handles: 192 + TMP_SOURCE_HANDLES + TMP_STREAM_HANDLES + TMP_STORAGE_HANDLES + 8,
            phys_pages: 512 + archive_pages,
        },
        "init",
        17,
        |owner| {
            Ok(TablePages::new(
                ScopedTablePages::new(owner, RamTablePages),
                UserContext::default(),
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
            driver_memory(&child, &root, window, layout.irqs, grants)?;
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
        if !serving && crate::time::now().0 - start > Bootstrap::watchdog_ns(fuzz_seconds) {
            return Err(Status::TIMED_OUT);
        }
        // This only observes init exit; checkpoint IPC never needs the boot
        // thread. Avoid preempting EL0 and allocating a timer every millisecond.
        crate::sched::sleep(core::time::Duration::from_millis(100));
    }
}
