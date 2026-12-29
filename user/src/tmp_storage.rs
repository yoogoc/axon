use crate::plugin_process::{PluginProcess, deadline};
use crate::tmp_storage_wire::{MAX_DATA, PROTOCOL, READ, REGISTER, RELEASE, WRITE, header};
use alloc::{boxed::Box, sync::Arc, vec, vec::Vec};
use axon_abi::{Handle, Instant, Rights, Status, ipc::MAX_FRAME};
use axon_boot::{PAGE, elf::Elf};
use axon_sys::{OwnedHandle, ipc};
use axon_vfsd::tmpfs::{Error, Storage, StorageFactory};
use spin::Mutex;

pub const WRITE_UNCERTAIN: u32 = 0x5453_0001;

#[derive(Clone)]
pub struct VmoFactory {
    parent: Handle,
    image: &'static [u8],
    state: Arc<Mutex<State>>,
}

struct Entry {
    key: u64,
    remote: u32,
    len: usize,
    vmo: OwnedHandle,
}

struct State {
    worker: Option<Worker>,
    write_fault: Option<u16>,
    entries: Vec<Entry>,
    last_key: u64,
}

struct Worker {
    endpoint: OwnedHandle,
    child: Option<PluginProcess>,
    scope: OwnedHandle,
}

impl Worker {
    fn launch(parent: Handle, image: &[u8]) -> Result<Self, Status> {
        let image = Elf::parse(image, 183, 0x6000_0000).map_err(|_| Status::INVALID_ARGS)?;
        let scope = unsafe {
            OwnedHandle::from_raw(axon_sys::scope_create(parent, 2304 << 10, 30, 48, 160)?)
        };
        let parent = scope.as_handle();
        let endpoint =
            unsafe { OwnedHandle::from_raw(axon_sys::endpoint_create(parent, PROTOCOL.into())?) };
        let receiver = endpoint.restrict(Rights::READ | Rights::TRANSFER)?;
        let child = PluginProcess::client(parent, &image, "tmpfsd", PROTOCOL, receiver, &[])?;
        Ok(Self {
            endpoint,
            child: Some(child),
            scope,
        })
    }

    fn register(&self, vmo: &OwnedHandle, len: usize) -> Result<u32, Status> {
        let grant = vmo.restrict(Rights::READ | Rights::WRITE | Rights::TRANSFER)?;
        let mut id = [0; 4];
        self.request(REGISTER, &(len as u32).to_le_bytes(), Some(grant), &mut id)?;
        Ok(u32::from_le_bytes(id))
    }

    fn faulted(&self, until: Instant) -> Result<bool, Status> {
        let child = self.child.as_ref().ok_or(Status::BAD_STATE)?;
        if let Some(report) = child.exception(until)? {
            axon_rt::println!("tmpfsd: storage fault {:?}", report.kind);
            return Ok(true);
        }
        Ok(false)
    }
}

impl VmoFactory {
    pub fn start(parent: Handle, image: &'static [u8]) -> Result<Self, Status> {
        let worker = Worker::launch(parent, image)?;
        axon_rt::println!(
            "tmpfsd: storage process online slots={}",
            crate::tmp_storage_wire::LIMIT
        );
        Ok(Self {
            parent,
            image,
            state: Arc::new(Mutex::new(State {
                worker: Some(worker),
                write_fault: None,
                entries: Vec::with_capacity(crate::tmp_storage_wire::LIMIT),
                last_key: 0,
            })),
        })
    }

    fn restart(&self, state: &mut State) -> Result<(), Status> {
        drop(state.worker.take());
        let next = Worker::launch(self.parent, self.image)?;
        for entry in &mut state.entries {
            entry.remote = next.register(&entry.vmo, entry.len)?;
        }
        state.worker = Some(next);
        Ok(())
    }

    pub fn poll(&self) -> Result<(), Status> {
        let Some(mut state) = self.state.try_lock() else {
            return Ok(());
        };
        if let Some(worker) = &state.worker
            && worker.faulted(Instant(0))?
        {
            self.restart(&mut state)?;
        }
        Ok(())
    }

    pub fn fault(&self) -> Result<usize, Status> {
        let mut state = self.state.lock();
        let worker = state.worker.as_ref().ok_or(Status::BAD_STATE)?;
        if worker
            .request(crate::tmp_storage_wire::FAULT, &[], None, &mut [])
            .is_ok()
            || !worker.faulted(deadline()?)?
        {
            return Err(Status::BAD_STATE);
        }
        self.restart(&mut state)?;
        Ok(state.entries.len())
    }

    pub fn fault_write(
        &self,
        phase: &str,
        write: impl FnOnce() -> Result<usize, Error>,
    ) -> Result<(), Status> {
        let method = match phase {
            "before" => crate::tmp_storage_wire::WRITE_FAULT_BEFORE,
            "after" => crate::tmp_storage_wire::WRITE_FAULT_AFTER,
            _ => return Err(Status::INVALID_ARGS),
        };
        self.state.lock().write_fault = Some(method);
        let result = write();
        let mut state = self.state.lock();
        if state.write_fault.take().is_some() || result != Err(Error::WriteUncertain) {
            return Err(Status::BAD_STATE);
        }
        let worker = state.worker.as_ref().ok_or(Status::BAD_STATE)?;
        if !worker.faulted(deadline()?)? {
            return Err(Status::BAD_STATE);
        }
        self.restart(&mut state)
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        if let Some(child) = self.child.take() {
            let _ = child.dispose_unbound();
        }
        let _ = unsafe { axon_sys::scope_dispose(self.scope.as_handle(), Instant(0)) };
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
    state: Arc<Mutex<State>>,
    id: u64,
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
        let mut state = self.state.lock();
        if let Some(index) = state.entries.iter().position(|entry| entry.key == self.id) {
            let entry = state.entries.swap_remove(index);
            if let Some(worker) = &state.worker
                && let Err(error) =
                    worker.request(RELEASE, &entry.remote.to_le_bytes(), None, &mut [])
            {
                axon_rt::println!("tmpfsd: release failed: {error:?}");
            }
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
        let mut state = self.state.lock();
        let id = state.last_key.checked_add(1).ok_or(Error::Full)?;
        let remote = state
            .worker
            .as_ref()
            .ok_or(Error::Full)?
            .register(&vmo, bytes.len())
            .map_err(|error| {
                axon_rt::println!("tmpfsd: register failed: {error:?}");
                Error::Full
            })?;
        state.last_key = id;
        state.entries.push(Entry {
            key: id,
            remote,
            len: bytes.len(),
            vmo,
        });
        drop(state);
        let mut storage = VmoStorage {
            state: self.state.clone(),
            id,
            _scope: scope,
            len: bytes.len(),
        };
        storage.write(0, bytes)?;
        Ok(Box::new(storage))
    }
}

impl VmoStorage {
    fn transfer(&self, method: u16, body: &mut [u8], out: &mut [u8]) -> Result<(), Error> {
        let mut state = self.state.lock();
        let entry = state
            .entries
            .iter()
            .find(|entry| entry.key == self.id)
            .ok_or(Error::NotFound)?;
        body[..4].copy_from_slice(&entry.remote.to_le_bytes());
        let request = if method == WRITE {
            state.write_fault.take().unwrap_or(WRITE)
        } else {
            method
        };
        state
            .worker
            .as_ref()
            .ok_or(Error::Full)?
            .request(request, body, None, out)
            .map_err(|_| {
                if method == WRITE {
                    Error::WriteUncertain
                } else {
                    Error::Full
                }
            })
    }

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
            body[4..8].copy_from_slice(&((offset + index * MAX_DATA) as u32).to_le_bytes());
            body[8..].copy_from_slice(&(chunk.len() as u32).to_le_bytes());
            self.transfer(READ, &mut body, chunk)?;
        }
        Ok(())
    }

    fn write(&mut self, offset: usize, bytes: &[u8]) -> Result<(), Error> {
        self.check_range(offset, bytes.len())?;
        for (index, chunk) in bytes.chunks(MAX_DATA).enumerate() {
            let mut body = vec![0; 8 + chunk.len()];
            body[4..8].copy_from_slice(&((offset + index * MAX_DATA) as u32).to_le_bytes());
            body[8..].copy_from_slice(chunk);
            self.transfer(WRITE, &mut body, &mut [])?;
        }
        Ok(())
    }
}
