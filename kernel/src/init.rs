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
    let start = child.root_vmar.vmar_info().range.start;
    child.root_vmar.map(
        &child.scope,
        &vmo,
        MapRequest {
            placement: Placement::At(base.checked_sub(start).ok_or(Status::INVALID_ADDRESS)?),
            len,
            vmo_offset: 0,
            flags,
        },
        || Err(Status::BAD_STATE),
    )?;
    Ok(vmo)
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
pub fn run(
    image: &Elf<'_>,
    fuzz_seconds: u32,
    archive: &[u8],
    cpus: u64,
    memory: u64,
) -> Result<(), Status> {
    let quota = Quota {
        kernel_bytes: 32 << 20,
        objects: 512,
        handles: 512,
        phys_pages: 2048,
    };
    let root = Scope::root(quota, SlabAllocator)?;
    let child = Proc::create(
        &root,
        Quota {
            kernel_bytes: 12 << 20,
            objects: 128,
            handles: 128,
            phys_pages: 512,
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
    for s in image.segments() {
        let flags = if s.executable {
            MapFlags::USER_RX
        } else if s.writable {
            MapFlags::USER_RW
        } else {
            MapFlags::USER_RO
        };
        map(&child, s.base, s.len, s.prefix, s.data, flags)?;
    }
    const SP: u64 = 0x7000_0000;
    const FS: u64 = 0x8000_0000;
    map(&child, SP - 65536, 65536, 0, &[], MapFlags::USER_RW)?;
    let fs = map(
        &child,
        FS,
        archive.len() as u64,
        0,
        archive,
        MapFlags::USER_RO,
    )?;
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
    let log = export(&child, &root, logger, Rights::WRITE)?;
    let words = [
        scope.as_raw() as u64 | ((fuzz_seconds as u64) << 32),
        FS,
        archive.len() as u64,
        cpus,
        memory,
        fs_handle.as_raw() as u64 | ((log.as_raw() as u64) << 32),
        process.as_raw() as u64 | ((region.as_raw() as u64) << 32),
        own.as_raw() as u64 | ((report_handle.as_raw() as u64) << 32),
    ];
    let mut payload = [0; 64];
    for (dst, w) in payload.as_chunks_mut::<8>().0.iter_mut().zip(words) {
        dst.copy_from_slice(&w.to_le_bytes());
    }
    Endpoint::submit(
        &endpoint,
        0,
        Message::new(
            MsgHeader {
                flags: MsgHeader::ONEWAY,
                len: 64,
                ..Default::default()
            },
            &payload,
        )?,
    )?;
    let call = Endpoint::submit(&completion, 0, Message::new(MsgHeader::default(), &[])?)?
        .ok_or(Status::BAD_STATE)?;
    thread.start(State::new(
        image.entry(),
        SP,
        boot.as_raw() as u64,
        report_handle.as_raw() as u64,
    ))?;
    let start = crate::time::now().0;
    loop {
        if let Some(code) = thread.thread_info().exit_code {
            let report = call.try_reply()?;
            let payload = report.bytes();
            if payload.len() != 16 {
                return Err(Status::BAD_STATE);
            }
            let bytes = payload[..8].try_into().unwrap();
            log::info!(
                "init stage={} status={} exit={code}",
                u64::from_le_bytes(payload[8..].try_into().unwrap()),
                i64::from_le_bytes(bytes)
            );
            let status = Status::from_raw(i64::from_le_bytes(bytes)).ok_or(Status::BAD_STATE)?;
            if status != Status::OK {
                return Err(status);
            }
            return if code == 0 {
                Ok(())
            } else {
                Err(Status::BAD_STATE)
            };
        }
        if crate::time::now().0 - start > 20_000_000_000 + u64::from(fuzz_seconds) * 1_000_000_000 {
            return Err(Status::TIMED_OUT);
        }
        crate::sched::sleep(core::time::Duration::from_millis(1));
    }
}
