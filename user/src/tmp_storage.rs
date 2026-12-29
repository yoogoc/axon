use crate::plugin_process::{PluginProcess, deadline};
use crate::tmp_storage_wire::{MAX_DATA, PROTOCOL, READ, REGISTER, RELEASE, WRITE, header};
use alloc::{boxed::Box, sync::Arc, vec};
use axon_abi::{Handle, Rights, Status, ipc::MAX_FRAME};
use axon_boot::{PAGE, elf::Elf};
use axon_sys::{OwnedHandle, ipc};
use axon_vfsd::tmpfs::{Error, Storage, StorageFactory};

pub struct VmoFactory {
    parent: Handle,
    worker: Arc<Worker>,
}

struct Worker {
    endpoint: OwnedHandle,
    child: Option<PluginProcess>,
}

impl VmoFactory {
    pub fn start(parent: Handle, image: &[u8]) -> Result<Self, Status> {
        let image = Elf::parse(image, 183, 0x6000_0000).map_err(|_| Status::INVALID_ARGS)?;
        let endpoint =
            unsafe { OwnedHandle::from_raw(axon_sys::endpoint_create(parent, PROTOCOL.into())?) };
        let receiver = endpoint.restrict(Rights::READ | Rights::TRANSFER)?;
        let child = PluginProcess::client(parent, &image, "tmpfsd", PROTOCOL, receiver, &[])?;
        let worker = Arc::new(Worker {
            endpoint,
            child: Some(child),
        });
        axon_rt::println!(
            "tmpfsd: storage process online slots={}",
            crate::tmp_storage_wire::LIMIT
        );
        Ok(Self { parent, worker })
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        if let Some(child) = self.child.take() {
            let _ = child.dispose_unbound();
        }
    }
}

impl Worker {
    fn request(
        &self,
        method: u16,
        body: &[u8],
        grant: Option<OwnedHandle>,
        out: &mut [u8],
    ) -> Result<(), Status> {
        let mut frame = vec![0; MAX_FRAME];
        let target = self.endpoint.as_handle();
        let request = header(method, body.len());
        let reply = match grant {
            Some(handle) => {
                ipc::call_with_handles(target, request, body, [handle], &mut frame, deadline()?)?
            }
            None => ipc::call(target, request, body, &mut frame, deadline()?)?,
        };
        if reply.header == header(0, 8) {
            let raw = i64::from_le_bytes(
                reply
                    .payload
                    .try_into()
                    .map_err(|_| Status::PROTOCOL_MISMATCH)?,
            );
            return Err(Status::from_raw(raw)
                .filter(|status| *status != Status::OK)
                .unwrap_or(Status::PROTOCOL_MISMATCH));
        }
        if reply.header != header(method, out.len()) {
            return Err(Status::PROTOCOL_MISMATCH);
        }
        out.copy_from_slice(reply.payload);
        Ok(())
    }
}

struct VmoStorage {
    worker: Arc<Worker>,
    id: u32,
    _scope: OwnedHandle,
    len: usize,
}

impl core::fmt::Debug for VmoStorage {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter
            .debug_struct("VmoStorage")
            .field("id", &self.id)
            .field("len", &self.len)
            .finish()
    }
}

impl Drop for VmoStorage {
    fn drop(&mut self) {
        if let Err(error) = self
            .worker
            .request(RELEASE, &self.id.to_le_bytes(), None, &mut [])
        {
            axon_rt::println!("tmpfsd: release failed: {error:?}");
        }
    }
}

impl StorageFactory for VmoFactory {
    fn create(&self, bytes: &[u8]) -> Result<Box<dyn Storage>, Error> {
        if bytes.is_empty() {
            return Err(Error::Full);
        }
        let pages = bytes.len().div_ceil(PAGE) as u64;
        let scope = unsafe {
            OwnedHandle::from_raw(
                axon_sys::scope_create(self.parent, 64 << 10, 1, 0, pages)
                    .map_err(|_| Error::Full)?,
            )
        };
        let vmo = unsafe {
            OwnedHandle::from_raw(
                axon_sys::vmo_create(scope.as_handle(), bytes.len() as u64)
                    .map_err(|_| Error::Full)?,
            )
        };
        let grant = vmo
            .restrict(Rights::READ | Rights::WRITE | Rights::TRANSFER)
            .map_err(|_| Error::Full)?;
        let mut id = [0; 4];
        self.worker
            .request(
                REGISTER,
                &(bytes.len() as u32).to_le_bytes(),
                Some(grant),
                &mut id,
            )
            .map_err(|error| {
                axon_rt::println!("tmpfsd: register failed: {error:?}");
                Error::Full
            })?;
        let mut storage = VmoStorage {
            worker: self.worker.clone(),
            id: u32::from_le_bytes(id),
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
        for (index, chunk) in out.chunks_mut(MAX_DATA).enumerate() {
            let mut body = [0; 12];
            body[..4].copy_from_slice(&self.id.to_le_bytes());
            body[4..8].copy_from_slice(&((offset + index * MAX_DATA) as u32).to_le_bytes());
            body[8..].copy_from_slice(&(chunk.len() as u32).to_le_bytes());
            self.worker
                .request(READ, &body, None, chunk)
                .map_err(|_| Error::Full)?;
        }
        Ok(())
    }

    fn write(&mut self, offset: usize, bytes: &[u8]) -> Result<(), Error> {
        self.check_range(offset, bytes.len())?;
        for (index, chunk) in bytes.chunks(MAX_DATA).enumerate() {
            let mut body = vec![0; 8 + chunk.len()];
            body[..4].copy_from_slice(&self.id.to_le_bytes());
            body[4..8].copy_from_slice(&((offset + index * MAX_DATA) as u32).to_le_bytes());
            body[8..].copy_from_slice(chunk);
            self.worker
                .request(WRITE, &body, None, &mut [])
                .map_err(|_| Error::Full)?;
        }
        Ok(())
    }
}
