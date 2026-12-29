//! One bounded, shared file source per open. During the lease the VMO is
//! authoritative. Only a PageDirty claim can copy resident data back to tmpfs.
use crate::writeback::{DirtyPages, drain};
use crate::writeback_thread::{Batch, PAGE, PAGES, Queue};
use alloc::rc::{Rc, Weak};
use alloc::{sync::Arc, vec, vec::Vec};
use axon_abi::{Handle, Instant, PacketKind, Status};
use axon_sys::OwnedHandle;
use axon_vfsd::Tmpfs;
use core::cell::RefCell;

#[derive(Default)]
pub struct Mappings(Vec<Weak<Lease>>);

pub struct Lease {
    pub pager: RefCell<Option<TmpPager>>,
    pub scope: OwnedHandle,
    data: axon_vfsd::tmpfs::FileData,
}

impl Mappings {
    pub fn active(&self) -> bool {
        self.0.iter().any(|lease| lease.strong_count() != 0)
    }

    pub fn find(&self, file: &axon_vfsd::File) -> Option<Rc<Lease>> {
        self.0
            .iter()
            .filter_map(Weak::upgrade)
            .find(|lease| lease.data.same_storage(&file.data))
    }

    pub fn acquire(&mut self, parent: Handle, file: &axon_vfsd::File) -> Result<Rc<Lease>, Status> {
        if let Some(lease) = self.find(file) {
            return Ok(lease);
        }
        self.0.retain(|lease| lease.strong_count() != 0);
        let scope = unsafe {
            OwnedHandle::from_raw(axon_sys::scope_create(
                parent,
                256 << 10,
                8,
                8,
                PAGES as u64,
            )?)
        };
        let lease = Rc::new(Lease {
            pager: RefCell::default(),
            scope,
            data: file.data.clone(),
        });
        self.0.push(Rc::downgrade(&lease));
        Ok(lease)
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.pager.get_mut().take();
        let _ = unsafe { axon_sys::scope_dispose(self.scope.as_handle(), Instant(0)) };
    }
}

pub struct TmpPager {
    source: Arc<OwnedHandle>,
    port: OwnedHandle,
    key: u64,
    koid: u64,
    id: u64,
    len: u64,
    scratch: Vec<u8>,
    dirty: DirtyPages<PAGES>,
    resident: [bool; PAGES],
    queue: Queue,
    active: bool,
    offline: bool,
    failure: Option<Status>,
}

impl TmpPager {
    pub fn new(group: Handle, id: u64, len: u64, queue: Queue) -> Result<Self, Status> {
        if len == 0 || len > PAGES as u64 * PAGE {
            return Err(Status::INVALID_ARGS);
        }
        // SAFETY: adopt fresh local entries. The source retains its factory
        // binding. No client gets either the Port or source handle.
        unsafe {
            let port = OwnedHandle::from_raw(axon_sys::port_create(group, PAGES as u64)?);
            let factory = OwnedHandle::from_raw(axon_sys::pager_create(port.as_handle())?);
            let key = axon_sys::obj_koid(factory.as_handle())?;
            let source =
                OwnedHandle::from_raw(axon_sys::vmo_create_shared_paged(factory.as_handle(), len)?);
            let koid = axon_sys::obj_koid(source.as_handle())?;
            Ok(Self {
                source: Arc::new(source),
                port,
                key,
                koid,
                id,
                len,
                scratch: vec![0; PAGE as usize],
                dirty: DirtyPages::new(),
                resident: [false; PAGES],
                queue,
                active: false,
                offline: false,
                failure: None,
            })
        }
    }
    pub fn resident_range(&self, offset: u64, len: usize) -> bool {
        len > 0
            && len as u64 <= self.len.saturating_sub(offset)
            && (offset / PAGE..=(offset + len as u64 - 1) / PAGE)
                .all(|index| self.resident[index as usize])
    }
    pub fn view(&self, offset: u64, span: u64, writable: bool) -> Result<OwnedHandle, Status> {
        // SAFETY: only the new bounded view leaves the host.
        unsafe {
            let source = self.source.as_handle();
            let raw = if writable {
                axon_sys::vmo_pager_write_view(source, offset, span)?
            } else {
                axon_sys::vmo_pager_view(source, offset, span)?
            };
            Ok(OwnedHandle::from_raw(raw))
        }
    }
    fn collect(&mut self, tmp: &Tmpfs) -> Result<(), Status> {
        // Each page can have at most one pending supply or dirty packet.
        for _ in 0..PAGES {
            let (key, kind, signals, koid, offset, size, token) =
                match unsafe { axon_sys::port_wait(self.port.as_handle(), Instant(0)) } {
                    Err(Status::TIMED_OUT) => break,
                    other => other?,
                };
            if key != self.key
                || koid != self.koid
                || signals != 0
                || token == 0
                || size != PAGE
                || !offset.is_multiple_of(PAGE)
                || offset >= self.len
            {
                return Err(Status::PROTOCOL_MISMATCH);
            }
            let i = (offset / PAGE) as usize;
            match PacketKind::from_raw(kind) {
                Some(PacketKind::PageRequest) if !self.resident[i] => {
                    self.scratch.fill(0);
                    let n = tmp
                        .read_at(self.id, offset, &mut self.scratch)
                        .map_err(|_| Status::NOT_FOUND)?;
                    if n as u64 != PAGE.min(self.len - offset) {
                        return Err(Status::BAD_STATE);
                    }
                    let source = self.source.as_handle();
                    // SAFETY: the entire page, including any EOF padding, is initialized.
                    if let Err(e) = unsafe {
                        axon_sys::vmo_supply(source, offset, token, self.scratch.as_ptr() as u64)
                    } {
                        unsafe { axon_sys::vmo_fail(source, offset, token)? };
                        return Err(e);
                    }
                    self.resident[i] = true;
                }
                Some(PacketKind::PageDirty) if self.resident[i] => {
                    self.dirty.mark(i, token);
                }
                _ => return Err(Status::PROTOCOL_MISMATCH),
            }
        }
        Ok(())
    }
    fn finish(&mut self, wait: bool) -> Result<(), Status> {
        match self.queue.finish(wait, &mut self.dirty) {
            Ok(false) if wait => return Err(Status::TIMED_OUT),
            Ok(done) => self.active = !done,
            Err(Status::PEER_CLOSED) if self.dirty.pending() => {
                self.active = false;
                self.offline = true;
                if wait {
                    return Err(Status::PEER_CLOSED);
                }
            }
            Err(error) => {
                self.failure = Some(error);
                return Err(error);
            }
        }
        Ok(())
    }
    fn advance(&mut self, tmp: &Tmpfs, wait: bool) -> Result<bool, Status> {
        if let Some(error) = self.failure {
            return Err(error);
        }
        if self.active {
            self.finish(wait)?;
            if self.active {
                return Ok(true);
            }
        }
        self.collect(tmp)?;
        if self.offline && !wait {
            return Ok(true);
        }
        self.offline = false;
        if !self.dirty.pending() {
            return Ok(false);
        }
        let file = tmp
            .file(self.id)
            .map_err(|_| Status::NOT_FOUND)?
            .data
            .clone();
        let submitted = self
            .queue
            .try_submit(|| Batch {
                source: self.source.clone(),
                file,
                len: self.len,
                dirty: core::mem::replace(&mut self.dirty, DirtyPages::new()),
            })
            .inspect_err(|error| self.failure = Some(*error))?;
        if !submitted {
            return Ok(true);
        }
        self.active = true;
        if wait {
            self.finish(true)?;
            self.collect(tmp)?;
        }
        Ok(self.active || self.dirty.pending())
    }
    pub fn tick(&mut self, tmp: &mut Tmpfs) -> Result<(), Status> {
        if self.active {
            self.collect(tmp)?;
        }
        self.advance(tmp, false)?;
        Ok(())
    }
    pub fn sync(&mut self, tmp: &mut Tmpfs) -> Result<(), Status> {
        drain(|| self.advance(tmp, true))
    }
    pub fn shutdown(&mut self, tmp: &mut Tmpfs) -> Result<(), Status> {
        self.sync(tmp)
    }
    pub fn read(&mut self, tmp: &Tmpfs, offset: u64, out: &mut [u8]) -> Result<usize, Status> {
        self.collect(tmp)?;
        let n = self.len.saturating_sub(offset).min(out.len() as u64) as usize;
        let mut pos = 0;
        while pos < n {
            let at = offset + pos as u64;
            let size = (n - pos).min((PAGE - at % PAGE) as usize);
            let part = &mut out[pos..pos + size];
            if self.resident[(at / PAGE) as usize] {
                // SAFETY: exclusive destination and a synchronous copy.
                unsafe {
                    axon_sys::vmo_read(
                        self.source.as_handle(),
                        at,
                        part.as_mut_ptr() as u64,
                        size as u64,
                    )?
                };
            } else {
                tmp.read_at(self.id, at, part)
                    .map_err(|_| Status::NOT_FOUND)?;
            }
            pos += size;
        }
        Ok(n)
    }
    pub fn write(&mut self, tmp: &mut Tmpfs, offset: u64, data: &[u8]) -> Result<usize, Status> {
        if data.is_empty() {
            return Ok(0);
        }
        if data.len() as u64 > self.len.saturating_sub(offset) {
            return Err(Status::NO_RESOURCES);
        }
        self.collect(tmp)?;
        let mut pos = 0;
        while pos < data.len() {
            let at = offset + pos as u64;
            let size = (data.len() - pos).min((PAGE - at % PAGE) as usize);
            let part = &data[pos..pos + size];
            if self.resident[(at / PAGE) as usize] {
                // SAFETY: the borrowed bytes remain live for the synchronous copy.
                unsafe {
                    axon_sys::vmo_write(
                        self.source.as_handle(),
                        at,
                        part.as_ptr() as u64,
                        size as u64,
                    )?
                };
            } else {
                tmp.write_at(self.id, at, part)
                    .map_err(|_| Status::BAD_STATE)?;
            }
            pos += size;
        }
        Ok(pos)
    }
}
