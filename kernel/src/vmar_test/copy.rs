use super::*;
use axon_hal::{
    data_frames::RamFrame,
    paging::{PageTable, PageTableCopy, UserCopyError, UserRunError},
    sync,
    user_access::UserPtr,
};
type Result<T = ()> = core::result::Result<T, &'static str>;
const DATA: u64 = 0x4000_0000;

fn stopped() -> bool {
    sync::preempt_count() == 0
        && !sync::interrupts_enabled()
        && axon_hal::managed_asid::info().is_some_and(|info| info.active_root.is_none())
}
fn unowned(owner: &Scope<SlabAllocator>) -> Result {
    let mut table = Table::new_user(TablePages::new(
        ScopedTablePages::new(owner, RamTablePages),
        UserContext::default(),
        owner.allocator(),
    ))
    .map_err(|_| "copy unowned root")?;
    table
        .map(DATA, 0xdead_0000, 4096, MapFlags::USER_RW)
        .map_err(|_| "copy unowned mapping")?;
    let mut bytes = [0xcc; 8];
    let expected = Err(UserCopyError::Context(UserRunError::InvalidBacking));
    if table.copy_from_owned(&mut bytes, UserPtr::new(DATA), |_| None::<&RamFrame>) != expected
        || table.copy_to_owned(UserPtr::new(DATA), &[1; 8], |_| None::<&RamFrame>) != expected
        || bytes != [0xcc; 8]
        || !stopped()
    {
        return Err("unowned copy installed or accessed a foreign leaf");
    }
    Ok(())
}
fn exercise(owner: &Scope<SlabAllocator>) -> Result {
    let space = Region::root(
        owner,
        TablePages::new(
            ScopedTablePages::new(owner, RamTablePages),
            UserContext::default(),
            owner.allocator(),
        ),
    )
    .map_err(|_| "copy root")?;
    let child = space
        .allocate(owner, Placement::At(DATA - 4096), 8192, no_entropy)
        .map_err(|_| "copy child")?;
    let data = Vmo::anonymous(owner, 8192, RamFrames).map_err(|_| "copy VMO")?;
    data.write_page(4088, &[0x31; 8])
        .map_err(|_| "copy first page")?;
    data.write_page(4096, &[0x42; 8])
        .map_err(|_| "copy second page")?;
    let snapshot = data
        .clone_cow(owner, 0, 8192)
        .map_err(|_| "copy COW snapshot")?;
    child
        .map(
            owner,
            &data,
            MapRequest {
                len: 8192,
                ..request(0)
            },
            no_entropy,
        )
        .map_err(|_| "copy mapping")?;
    let pointer = UserPtr::new(DATA + 4088);
    let mut bytes = [0xcc; 16];
    if space.copy_from_user(&mut bytes, pointer) != Err(Status::INVALID_ADDRESS)
        || bytes != [0xcc; 16]
        || !stopped()
    {
        return Err("nonresident copy bypassed user fault handling");
    }
    for address in [DATA, DATA + 4096] {
        space
            .fault(address, FaultAccess::Read)
            .map_err(|_| "copy read fault")?;
    }
    space
        .copy_from_user(&mut bytes, pointer)
        .map_err(|_| "copy cross-page read")?;
    if bytes[..8] != [0x31; 8] || bytes[8..] != [0x42; 8] || !stopped() {
        return Err("copy read bytes or root lifetime");
    }
    if space.copy_to_user(pointer, &[0x55; 16]) != Err(Status::INVALID_ADDRESS) || !stopped() {
        return Err("copy bypassed COW read-only PTE");
    }
    for address in [DATA, DATA + 4096] {
        space
            .fault(address, FaultAccess::Write)
            .map_err(|_| "copy write fault")?;
    }
    space
        .copy_to_user(pointer, &[0x55; 16])
        .map_err(|_| "copy cross-page write")?;
    space
        .copy_from_user(&mut bytes, pointer)
        .map_err(|_| "copy verify write")?;
    if bytes != [0x55; 16] || !stopped() {
        return Err("copy write result");
    }
    snapshot
        .commit_page(0)
        .map_err(|_| "copy snapshot first")?
        .read(4088, &mut bytes[..8])
        .map_err(|_| "copy snapshot read first")?;
    snapshot
        .commit_page(4096)
        .map_err(|_| "copy snapshot second")?
        .read(0, &mut bytes[8..])
        .map_err(|_| "copy snapshot read second")?;
    if bytes[..8] != [0x31; 8] || bytes[8..] != [0x42; 8] {
        return Err("copy changed COW snapshot");
    }
    child
        .protect(DATA + 4096, 4096, MapFlags::USER_RO)
        .map_err(|_| "copy protect")?;
    space
        .fault(DATA + 4096, FaultAccess::Read)
        .map_err(|_| "copy protected read fault")?;
    if space.copy_to_user(pointer, &[0x66; 16]) != Err(Status::INVALID_ADDRESS) || !stopped() {
        return Err("copy protection fault did not stop root");
    }
    space
        .copy_from_user(&mut bytes, pointer)
        .map_err(|_| "copy partial write observation")?;
    if bytes[..8] != [0x66; 8] || bytes[8..] != [0x55; 8] {
        return Err("copy partial write contract");
    }
    child.unmap(DATA + 4096, 4096).map_err(|_| "copy unmap")?;
    bytes.fill(0xcc);
    if space.copy_from_user(&mut bytes, pointer) != Err(Status::INVALID_ADDRESS)
        || bytes[..8] != [0x66; 8]
        || bytes[8..] != [0xcc; 8]
        || !stopped()
    {
        return Err("copy partial read contract");
    }
    if child.copy_from_user(&mut bytes, pointer) != Err(Status::BAD_STATE) {
        return Err("copy accepted child root");
    }
    {
        let lock = sync::SpinLock::new(());
        let _guard = lock.lock();
        if space.copy_from_user(&mut bytes, pointer) != Err(Status::BAD_STATE) {
            return Err("copy accepted caller lock");
        }
    }
    for address in [0, u64::MAX, (1 << 48) - 4] {
        bytes.fill(0xaa);
        if space.copy_from_user(&mut bytes, UserPtr::new(address)) != Err(Status::INVALID_ADDRESS)
            || space.copy_to_user(UserPtr::new(address), &[1; 16]) != Err(Status::INVALID_ADDRESS)
            || bytes != [0xaa; 16]
            || !stopped()
        {
            return Err("copy range validation");
        }
    }
    for address in [0, 1 << 48] {
        space
            .copy_from_user(&mut [], UserPtr::new(address))
            .map_err(|_| "copy empty read")?;
        space
            .copy_to_user(UserPtr::new(address), &[])
            .map_err(|_| "copy empty write")?;
    }
    space.destroy();
    if space.copy_to_user(pointer, &[1]) != Err(Status::BAD_STATE) || !stopped() {
        return Err("copy accepted destroyed root");
    }
    Ok(())
}
pub fn run() {
    let frames = axon_hal::mmu::frame_stats().free_pages;
    let slabs = axon_hal::slab::stats(0).unwrap();
    let tables = axon_hal::mmu::table_count();
    let owner = Scope::root(quota(), SlabAllocator).unwrap();
    let irq = sync::disable_interrupts();
    let result = unowned(&owner).and_then(|()| exercise(&owner));
    owner.begin_dispose();
    let disposed = owner.try_finish_dispose();
    let idle = stopped();
    drop(owner);
    sync::restore_interrupts(irq);
    if let Err(error) = result {
        crate::kprintln!("owned copy failed: {error}");
    }
    assert_eq!(result, Ok(()));
    assert_eq!(disposed, Ok(()));
    assert!(idle);
    assert_eq!(axon_hal::mmu::frame_stats().free_pages, frames);
    assert_eq!(axon_hal::slab::stats(0).unwrap(), slabs);
    assert_eq!(axon_hal::mmu::table_count(), tables);
}
