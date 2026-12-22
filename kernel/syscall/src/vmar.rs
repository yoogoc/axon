use axon_abi::{Handle, Instant, Rights, Status};
use axon_hal::{
    frame::{FrameSource, PAGE_SIZE},
    paging::{MapFlags, MemoryType, PageTable},
};
use axon_kmem::accounted::BlockAllocator;
use axon_object::{handle_table::HandleTable, scope::Scope};
use axon_vm::{
    vmar::{MapRequest, Placement, Vmar},
    vmo::Vmo,
};
use core::marker::PhantomData;

/// Bit layout for the flags word in vmar_map and vmar_protect syscalls.
///
/// | Bit | Meaning                                              |
/// |-----|------------------------------------------------------|
/// |  0  | writable                                             |
/// |  1  | executable (W^X: mutually exclusive with writable)   |
/// | 2-3 | memory type: 0 = Normal, 1 = Device, 2 = Uncached   |
/// |  4  | fixed placement (vmar_map only)                      |
///
/// All other bits are reserved and must be zero.
const FLAG_WRITABLE: u64 = 1 << 0;
const FLAG_EXECUTABLE: u64 = 1 << 1;
const FLAG_MEM_SHIFT: u32 = 2;
const FLAG_MEM_MASK: u64 = 0b11 << FLAG_MEM_SHIFT;
const FLAG_FIXED: u64 = 1 << 4;
const FLAG_MAP_ALL: u64 = FLAG_WRITABLE | FLAG_EXECUTABLE | FLAG_MEM_MASK | FLAG_FIXED;
const FLAG_PROT_ALL: u64 = FLAG_WRITABLE | FLAG_EXECUTABLE | FLAG_MEM_MASK;

fn decode_memory(raw: u64) -> Result<MemoryType, Status> {
    match (raw & FLAG_MEM_MASK) >> FLAG_MEM_SHIFT {
        0 => Ok(MemoryType::Normal),
        1 => Ok(MemoryType::Device),
        2 => Ok(MemoryType::Uncached),
        _ => Err(Status::INVALID_ARGS),
    }
}

fn decode_map_flags(raw: u64) -> Result<(MapFlags, bool), Status> {
    if raw & !FLAG_MAP_ALL != 0 {
        return Err(Status::INVALID_ARGS);
    }
    Ok((
        MapFlags {
            writable: raw & FLAG_WRITABLE != 0,
            executable: raw & FLAG_EXECUTABLE != 0,
            user: true,
            memory: decode_memory(raw)?,
        },
        raw & FLAG_FIXED != 0,
    ))
}

fn decode_protect_flags(raw: u64) -> Result<MapFlags, Status> {
    if raw & !FLAG_PROT_ALL != 0 {
        return Err(Status::INVALID_ARGS);
    }
    Ok(MapFlags {
        writable: raw & FLAG_WRITABLE != 0,
        executable: raw & FLAG_EXECUTABLE != 0,
        user: true,
        memory: decode_memory(raw)?,
    })
}

pub struct VmarCalls<'a, A: BlockAllocator, S, P> {
    table: &'a HandleTable<A>,
    now: Instant,
    _marker: PhantomData<fn() -> (S, P)>,
}

impl<'a, A, S, P> VmarCalls<'a, A, S, P>
where
    A: BlockAllocator + Send + Sync + 'static,
    S: FrameSource,
    P: PageTable + Send + 'static,
{
    pub fn new(table: &'a HandleTable<A>, now: Instant) -> Self {
        Self {
            table,
            now,
            _marker: PhantomData,
        }
    }

    /// Create a lazy mapping of `len` bytes from a VMO into the VMAR.
    ///
    /// When `FLAG_FIXED` is set, `offset` is the byte offset from the start of
    /// the VMAR; otherwise it is the minimum alignment (0 selects PAGE_SIZE)
    /// and the kernel chooses the address using `entropy`.
    #[allow(clippy::too_many_arguments)]
    pub fn map(
        &self,
        caller: &Scope<A>,
        vmar: Handle,
        vmo: Handle,
        offset: u64,
        vmo_offset: u64,
        len: u64,
        raw_flags: u64,
        entropy: impl FnMut() -> Result<u64, Status>,
    ) -> Result<u64, Status> {
        if caller.id() != self.table.info().scope {
            return Err(Status::INVALID_ARGS);
        }
        let (flags, fixed) = decode_map_flags(raw_flags)?;
        let placement = if fixed {
            Placement::At(offset)
        } else {
            Placement::Anywhere {
                alignment: if offset == 0 {
                    PAGE_SIZE as u64
                } else {
                    offset
                },
            }
        };
        let vmar_obj = self
            .table
            .lookup_object::<Vmar<A, S, P>>(vmar, self.now, Rights::MAP)?;
        let (vmo_obj, grant) =
            self.table
                .lookup_granted::<Vmo<A, S>>(vmo, self.now, Rights::MAP | Rights::READ)?;
        let request = MapRequest {
            placement,
            len,
            vmo_offset,
            flags,
        };
        let info = vmar_obj.map_with_rights(caller, &vmo_obj, grant.rights, request, entropy)?;
        Ok(info.range.start)
    }

    /// Unmap an absolute, page-aligned range within the VMAR.
    pub fn unmap(&self, vmar: Handle, address: u64, len: u64) -> Result<(), Status> {
        let vmar_obj = self
            .table
            .lookup_object::<Vmar<A, S, P>>(vmar, self.now, Rights::MAP)?;
        vmar_obj.unmap(address, len)
    }

    /// Change permissions over a fully mapped range within the VMAR.
    pub fn protect(
        &self,
        vmar: Handle,
        address: u64,
        len: u64,
        raw_flags: u64,
    ) -> Result<(), Status> {
        let flags = decode_protect_flags(raw_flags)?;
        let vmar_obj = self
            .table
            .lookup_object::<Vmar<A, S, P>>(vmar, self.now, Rights::MAP)?;
        vmar_obj.protect(address, len, flags)
    }
}
