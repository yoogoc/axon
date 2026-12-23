use super::{Region, Scope, ScopedArc};
use axon_abi::{
    Handle, Rights, Status,
    channel::{Layout, Side},
};
use axon_hal::{data_frames::RamFrames, frame::PAGE_SIZE, paging::MapFlags, slab::SlabAllocator};
use axon_object::{
    capability::{CapTree, Grant},
    handle_table::HandleTable,
    scope_object::ScopeObject,
};
use axon_vm::{
    vmar::{MapRequest, Placement},
    vmo::Vmo,
};

type A = SlabAllocator;
pub(super) type End = axon_object::channel::Channel<A, ScopedArc<Vmo<A, RamFrames>, A>>;

pub(super) fn create(
    caller: &Scope<A>,
    table: &HandleTable<A>,
    scope: Handle,
    entries: u64,
    entry_size: u64,
) -> Result<(Handle, Handle), Status> {
    let now = crate::time::now();
    let layout = Layout::new(entries, entry_size)?;
    let controller = table.lookup_object::<ScopeObject<A>>(scope, now, Rights::MANAGE)?;
    controller.with_scope(|owner| {
        Vmo::anonymous_with(owner, layout.bytes() as u64, RamFrames, |vmo| {
            End::pair(owner, layout, vmo.clone(), |a, b| {
                let grant = Grant {
                    rights: Rights::MAP
                        | Rights::WAIT
                        | Rights::SIGNAL
                        | Rights::DUP
                        | Rights::TRANSFER
                        | Rights::INSPECT,
                    badge: 0,
                    expiry: None,
                };
                let left = CapTree::new(owner, a.clone(), grant, now)?;
                let right = CapTree::new(owner, b.clone(), grant, now)?;
                let [a, b] = table.insert_new_caps(caller, [left.root(), right.root()], now)?;
                Ok((a, b))
            })
        })
    })
}

pub(super) fn map(
    caller: &Scope<A>,
    table: &HandleTable<A>,
    root: &Region,
    handle: Handle,
) -> Result<(u64, u64, u64, u64, u64), Status> {
    let end = table.lookup_object::<End>(handle, crate::time::now(), Rights::MAP)?;
    let backing = end.backing();
    let layout = end.layout();
    // Channel MAP grants shared data access, never execution of peer-written bytes.
    let info = root.map_with_rights(
        caller,
        backing,
        Rights::MAP | Rights::READ | Rights::WRITE,
        MapRequest {
            placement: Placement::Anywhere {
                alignment: PAGE_SIZE as u64,
            },
            len: backing.size(),
            vmo_offset: 0,
            flags: MapFlags::USER_RW,
        },
        super::placement_sample,
    )?;
    Ok((
        info.range.start,
        backing.size(),
        layout.entries() as u64,
        layout.entry_size() as u64,
        u64::from(end.side() == Side::B),
    ))
}
