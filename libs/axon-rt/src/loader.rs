//! Load a static image into a newly created, stopped process.
use axon_boot::elf::Elf;
use axon_sys::{Handle, Status};

/// # Safety
/// `region` must be the empty root VMAR of the process controlled by `scope`.
/// Dispose the entire child scope on any error (no partially loaded launch).
pub unsafe fn load(scope: Handle, region: Handle, image: &Elf<'_>) -> Result<(u64, u64), Status> {
    let map = |address: u64,
               len: u64,
               offset: u64,
               data: &[u8],
               permissions: u64|
     -> Result<(), Status> {
        // SAFETY: each temporary VMO is owned here. The kernel copies the
        // file range synchronously; untouched anonymous bytes are zero.
        unsafe {
            let vmo = axon_sys::vmo_create(scope, len)?;
            let result = (|| {
                if !data.is_empty() {
                    axon_sys::vmo_write(vmo, offset, data.as_ptr() as u64, data.len() as u64)?;
                }
                let actual = axon_sys::vmar_map(
                    region,
                    vmo,
                    address.checked_sub(4096).ok_or(Status::INVALID_ADDRESS)?,
                    0,
                    len,
                    16 | permissions,
                )?;
                if actual != address {
                    return Err(Status::INVALID_ADDRESS);
                }
                Ok(())
            })();
            axon_sys::handle_close(vmo)?;
            result
        }
    };
    for s in image.segments() {
        map(
            s.base,
            s.len,
            s.prefix as u64,
            s.data,
            u64::from(s.writable) | u64::from(s.executable) << 1,
        )?;
    }
    const TOP: u64 = 0x7000_0000;
    map(TOP - 65536, 65536, 0, &[], 1)?;
    Ok((image.entry(), TOP))
}
