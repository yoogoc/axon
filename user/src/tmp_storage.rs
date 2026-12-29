use alloc::boxed::Box;
use axon_abi::Handle;
use axon_boot::PAGE;
use axon_sys::OwnedHandle;
use axon_vfsd::tmpfs::{Error, Storage, StorageFactory};

pub struct VmoFactory(pub Handle);

#[derive(Debug)]
struct VmoStorage {
    vmo: OwnedHandle,
    _scope: OwnedHandle,
    len: usize,
}

impl StorageFactory for VmoFactory {
    fn create(&self, bytes: &[u8]) -> Result<Box<dyn Storage>, Error> {
        if bytes.is_empty() {
            return Err(Error::Full);
        }
        let pages = bytes.len().div_ceil(PAGE) as u64;
        let scope = unsafe {
            OwnedHandle::from_raw(
                axon_sys::scope_create(self.0, 64 << 10, 1, 0, pages).map_err(|_| Error::Full)?,
            )
        };
        let vmo = unsafe {
            OwnedHandle::from_raw(
                axon_sys::vmo_create(scope.as_handle(), bytes.len() as u64)
                    .map_err(|_| Error::Full)?,
            )
        };
        let mut storage = VmoStorage {
            vmo,
            _scope: scope,
            len: bytes.len(),
        };
        storage.write(0, bytes)?;
        Ok(Box::new(storage))
    }
}

impl VmoStorage {
    fn check_range(&self, offset: usize, count: usize) -> Result<(), Error> {
        if offset > self.len || count > self.len - offset {
            return Err(Error::Full);
        }
        Ok(())
    }
}

impl Storage for VmoStorage {
    fn read(&self, offset: usize, out: &mut [u8]) -> Result<(), Error> {
        self.check_range(offset, out.len())?;
        unsafe {
            axon_sys::vmo_read(
                self.vmo.as_handle(),
                offset as u64,
                out.as_mut_ptr() as u64,
                out.len() as u64,
            )
        }
        .map_err(|_| Error::Full)
    }

    fn write(&mut self, offset: usize, bytes: &[u8]) -> Result<(), Error> {
        self.check_range(offset, bytes.len())?;
        unsafe {
            axon_sys::vmo_write(
                self.vmo.as_handle(),
                offset as u64,
                bytes.as_ptr() as u64,
                bytes.len() as u64,
            )
        }
        .map_err(|_| Error::Full)
    }
}
