use crate::plugin_process::{PluginProcess, deadline};
use crate::tmp_storage_wire::{MAX_DATA, PROTOCOL, READ, REGISTER, RELEASE, WRITE, header};
use alloc::{boxed::Box, sync::Arc, vec, vec::Vec};
use axon_abi::{Handle, Instant, Rights, Status, ipc::MAX_FRAME};
use axon_boot::{PAGE, elf::Elf};
use axon_sys::{OwnedHandle, ipc};
use axon_vfsd::tmpfs::{Error, Storage, StorageFactory};
use spin::Mutex;

pub const WRITE_UNCERTAIN: u32 = 0x5453_0001;
pub const UNAVAILABLE: u32 = 0x5453_0002;
const ATTEMPTS: u8 = 3;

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
    attempts: u8,
    write_fault: Option<u16>,
    writeback_fault: Option<u16>,
    verified: usize,
    repaired: usize,
    entries: Vec<Entry>,
    last_key: u64,
}

struct Worker {
    endpoint: OwnedHandle,
    child: Option<PluginProcess>,
    _scope: GenerationScope,
}

struct GenerationScope(OwnedHandle);

impl Drop for GenerationScope {
    fn drop(&mut self) {
        let _ = unsafe { axon_sys::scope_dispose(self.0.as_handle(), Instant(0)) };
    }
}

impl Worker {
    fn handles(&self) -> Result<u64, Status> {
        let child = self.child.as_ref().ok_or(Status::BAD_STATE)?;
        Ok(crate::services::scope_info(child.scope_handle())?
            .used
            .handles)
    }

    fn launch(parent: Handle, image: &[u8]) -> Result<Self, Status> {
        let image = Elf::parse(image, 183, 0x6000_0000).map_err(|_| Status::INVALID_ARGS)?;
        let scope = unsafe {
            OwnedHandle::from_raw(axon_sys::scope_create(parent, 2304 << 10, 30, 48, 160)?)
        };
        let scope = GenerationScope(scope);
        let parent = scope.0.as_handle();
        let endpoint =
            unsafe { OwnedHandle::from_raw(axon_sys::endpoint_create(parent, PROTOCOL.into())?) };
        let receiver = endpoint.restrict(Rights::READ | Rights::TRANSFER)?;
        let child = PluginProcess::client(parent, &image, "tmpfsd", PROTOCOL, receiver, &[])?;
        Ok(Self {
            endpoint,
            child: Some(child),
            _scope: scope,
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
    pub fn handle_pressure(&self) -> Result<(), Status> {
        let state = self.state.lock();
        let worker = state.worker.as_ref().ok_or(Status::PEER_CLOSED)?;
        let entry = state.entries.first().ok_or(Status::BAD_STATE)?;
        if state.entries.len() >= crate::tmp_storage_wire::LIMIT {
            return Err(Status::NO_RESOURCES);
        }
        let scope = worker
            .child
            .as_ref()
            .ok_or(Status::BAD_STATE)?
            .scope_handle();
        let before = crate::services::scope_info(scope)?;
        if before.available.handles == 0 {
            return Err(Status::NO_RESOURCES);
        }
        let reservation = GenerationScope(unsafe {
            OwnedHandle::from_raw(axon_sys::scope_create(
                scope,
                0,
                0,
                before.available.handles,
                0,
            )?)
        });
        if crate::services::scope_info(scope)?.available.handles != 0 {
            return Err(Status::BAD_STATE);
        }
        let rejected = worker.register(&entry.vmo, entry.len);
        drop(reservation);
        match rejected {
            Err(Status::CANCELED) => (),
            Err(error) => return Err(error),
            Ok(id) => {
                worker.request(RELEASE, &id.to_le_bytes(), None, &mut [])?;
                return Err(Status::BAD_STATE);
            }
        }
        let id = worker.register(&entry.vmo, entry.len)?;
        worker.request(RELEASE, &id.to_le_bytes(), None, &mut [])?;
        let after = crate::services::scope_info(scope)?;
        if after.koid != before.koid
            || after.used.handles != before.used.handles
            || after.delegated != before.delegated
            || after.children != before.children
            || after.quota_children != before.quota_children
        {
            return Err(Status::BAD_STATE);
        }
        Ok(())
    }

    pub fn registration_pressure(&self) -> Result<usize, Status> {
        use crate::tmp_storage_wire::LIMIT;
        let (count, baseline) = {
            let state = self.state.lock();
            let worker = state.worker.as_ref().ok_or(Status::PEER_CLOSED)?;
            (state.entries.len(), worker.handles()?)
        };
        if count >= LIMIT {
            return Err(Status::NO_RESOURCES);
        }
        let check = |extra: usize| {
            let state = self.state.lock();
            let worker = state.worker.as_ref().ok_or(Status::PEER_CLOSED)?;
            if state.entries.len() != count + extra || worker.handles()? != baseline + extra as u64
            {
                return Err(Status::BAD_STATE);
            }
            Ok(())
        };
        let mut grants = Vec::with_capacity(LIMIT - count);
        for index in 0..LIMIT - count {
            grants.push(
                self.create(&[index as u8])
                    .map_err(|_| Status::NO_RESOURCES)?,
            );
        }
        check(grants.len())?;
        {
            let state = self.state.lock();
            let worker = state.worker.as_ref().ok_or(Status::PEER_CLOSED)?;
            let entry = state.entries.last().ok_or(Status::BAD_STATE)?;
            match worker.register(&entry.vmo, entry.len) {
                Err(Status::NO_RESOURCES) => (),
                Err(error) => return Err(error),
                Ok(id) => {
                    worker.request(RELEASE, &id.to_le_bytes(), None, &mut [])?;
                    return Err(Status::BAD_STATE);
                }
            }
        }
        check(grants.len())?;
        drop(grants.pop());
        check(grants.len())?;
        let replacement = self.create(&[0xff]).map_err(|_| Status::NO_RESOURCES)?;
        check(grants.len() + 1)?;
        let mut value = [0];
        for (index, grant) in grants.iter().chain([&replacement]).enumerate() {
            grant.read(0, &mut value).map_err(|_| Status::BAD_STATE)?;
            let expected = if index == grants.len() {
                0xff
            } else {
                index as u8
            };
            if value != [expected] {
                return Err(Status::BAD_STATE);
            }
        }
        drop((grants, replacement));
        check(0)?;
        Ok(LIMIT)
    }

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
                attempts: 0,
                write_fault: None,
                writeback_fault: None,
                verified: 0,
                repaired: 0,
                entries: Vec::with_capacity(crate::tmp_storage_wire::LIMIT),
                last_key: 0,
            })),
        })
    }

    fn restore(&self, state: &mut State, fail_registration: bool) -> Result<(), Status> {
        let next = Worker::launch(self.parent, self.image)?;
        let mut ids = Vec::with_capacity(state.entries.len());
        for entry in &state.entries {
            ids.push(next.register(&entry.vmo, entry.len)?);
            if fail_registration {
                return Err(Status::NO_RESOURCES);
            }
        }
        for (entry, remote) in state.entries.iter_mut().zip(ids) {
            entry.remote = remote;
        }
        state.worker = Some(next);
        Ok(())
    }

    fn restart(&self, state: &mut State, failures: u8) -> Result<(), Status> {
        drop(state.worker.take());
        for attempt in 1..=ATTEMPTS {
            state.attempts = attempt;
            match self.restore(state, attempt <= failures) {
                Ok(()) => return Ok(()),
                Err(error) => {
                    axon_rt::println!("tmpfsd: restart {attempt} failed: {error:?}");
                    if attempt == ATTEMPTS {
                        return Err(error);
                    }
                }
            }
        }
        unreachable!()
    }

    pub fn status(&self) -> (bool, u8) {
        let state = self.state.lock();
        (state.worker.is_some(), state.attempts)
    }

    pub fn resume(&self) -> Result<(), Status> {
        let mut state = self.state.lock();
        if state.worker.is_some() {
            return Err(Status::BAD_STATE);
        }
        self.restart(&mut state, 0)
    }

    pub fn poll(&self) -> Result<(), Status> {
        let Some(mut state) = self.state.try_lock() else {
            return Ok(());
        };
        if let Some(worker) = &state.worker
            && worker.faulted(Instant(0))?
            && let Err(error) = self.restart(&mut state, 0)
        {
            axon_rt::println!("tmpfsd: offline: {error:?}");
        }
        Ok(())
    }

    pub fn fault(&self, failures: u8) -> Result<usize, Status> {
        let mut state = self.state.lock();
        if failures > ATTEMPTS || (failures > 0 && state.entries.is_empty()) {
            return Err(Status::INVALID_ARGS);
        }
        let worker = state.worker.as_ref().ok_or(Status::BAD_STATE)?;
        if worker
            .request(crate::tmp_storage_wire::FAULT, &[], None, &mut [])
            .is_ok()
            || !worker.faulted(deadline()?)?
        {
            return Err(Status::BAD_STATE);
        }
        self.restart(&mut state, failures)?;
        Ok(state.entries.len())
    }

    fn fault_method(phase: &str) -> Result<u16, Status> {
        match phase {
            "before" => Ok(crate::tmp_storage_wire::WRITE_FAULT_BEFORE),
            "after" => Ok(crate::tmp_storage_wire::WRITE_FAULT_AFTER),
            _ => Err(Status::INVALID_ARGS),
        }
    }

    pub fn fault_writeback(
        &self,
        phase: &str,
        write: impl FnOnce() -> Result<(), Status>,
    ) -> Result<(), Status> {
        {
            let mut state = self.state.lock();
            if state.worker.is_none() {
                return Err(Status::PEER_CLOSED);
            }
            state.writeback_fault = Some(Self::fault_method(phase)?);
            state.verified = 0;
            state.repaired = 0;
        }
        let result = write();
        let mut state = self.state.lock();
        if state.writeback_fault.take().is_some() || result != Err(Status::PEER_CLOSED) {
            return Err(result.err().unwrap_or(Status::BAD_STATE));
        }
        let worker = state.worker.as_ref().ok_or(Status::BAD_STATE)?;
        if !worker.faulted(deadline()?)? {
            return Err(Status::BAD_STATE);
        }
        self.restart(&mut state, 0)
    }

    pub fn take_recovery_counts(&self) -> (usize, usize) {
        let mut state = self.state.lock();
        (
            core::mem::take(&mut state.verified),
            core::mem::take(&mut state.repaired),
        )
    }

    pub fn fault_write<T>(
        &self,
        phase: &str,
        write: impl FnOnce() -> Result<T, Status>,
    ) -> Result<T, Status> {
        let method = Self::fault_method(phase)?;
        {
            let mut state = self.state.lock();
            if state.worker.is_none() || state.write_fault.is_some() {
                return Err(Status::BAD_STATE);
            }
            state.write_fault = Some(method);
        }
        let result = write();
        let mut state = self.state.lock();
        if state.write_fault.take().is_some() {
            return Err(result.err().unwrap_or(Status::BAD_STATE));
        }
        let worker = state.worker.as_ref().ok_or(Status::BAD_STATE)?;
        if !worker.faulted(deadline()?)? {
            return Err(Status::BAD_STATE);
        }
        self.restart(&mut state, 0)?;
        result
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
    state: Arc<Mutex<State>>,
    id: u64,
    _scope: OwnedHandle,
    len: usize,
    uncertain: [bool; crate::writeback_thread::PAGES],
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
            .ok_or(Error::Unavailable)?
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
            uncertain: [false; crate::writeback_thread::PAGES],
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
            .ok_or(Error::Unavailable)?
            .request(request, body, None, out)
            .map_err(|_| {
                if method != READ {
                    Error::WriteUncertain
                } else {
                    Error::Unavailable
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

    fn writeback(&mut self, offset: usize, bytes: &[u8]) -> Result<(), Error> {
        self.check_range(offset, bytes.len())?;
        let index = offset / PAGE;
        if !offset.is_multiple_of(PAGE)
            || index >= self.uncertain.len()
            || bytes.len() != PAGE.min(self.len - offset)
        {
            return Err(Error::Full);
        }
        let reconcile = self.uncertain[index];
        for (part, chunk) in bytes.chunks(MAX_DATA).enumerate() {
            let at = offset + part * MAX_DATA;
            if reconcile {
                let mut current = vec![0; chunk.len()];
                self.read(at, &mut current)?;
                if current == chunk {
                    self.state.lock().verified += 1;
                    continue;
                }
            }
            let method = if at + chunk.len() == offset + bytes.len() {
                self.state.lock().writeback_fault.take().unwrap_or(WRITE)
            } else {
                WRITE
            };
            let mut body = vec![0; 8 + chunk.len()];
            body[4..8].copy_from_slice(&(at as u32).to_le_bytes());
            body[8..].copy_from_slice(chunk);
            if let Err(error) = self.transfer(method, &mut body, &mut []) {
                self.uncertain[index] |= error == Error::WriteUncertain;
                return Err(error);
            }
            if reconcile {
                self.state.lock().repaired += 1;
            }
        }
        self.uncertain[index] = false;
        Ok(())
    }
}
