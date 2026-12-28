//! One bounded, shared file source per open. During the lease the VMO is
//! authoritative. Only a PageDirty claim can copy resident data back to tmpfs.
use crate::writeback::{DirtyPages, WritebackWorker, drain};
use alloc::{vec, vec::Vec};
use axon_abi::{Handle, Instant, PacketKind, Status};
use axon_sys::OwnedHandle;
use axon_vfsd::Tmpfs;

const PAGE: u64 = 4096;
const PAGES: usize = 4;

pub struct TmpPager {
    source: OwnedHandle,
    port: OwnedHandle,
    key: u64,
    koid: u64,
    id: u64,
    len: u64,
    scratch: Vec<u8>,
    dirty: DirtyPages<PAGES>,
    resident: [bool; PAGES],
    worker: WritebackWorker,
}

impl TmpPager {
    pub fn new(group: Handle, id: u64, len: u64) -> Result<Self, Status> {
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
                source,
                port,
                key,
                koid,
                id,
                len,
                scratch: vec![0; PAGE as usize],
                dirty: DirtyPages::new(),
                resident: [false; PAGES],
                worker: WritebackWorker::new(),
            })
        }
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
                    self.worker.wake()?;
                }
                _ => return Err(Status::PROTOCOL_MISMATCH),
            }
        }
        Ok(())
    }
    fn flush(&mut self, tmp: &mut Tmpfs) -> Result<(), Status> {
        let source = self.source.as_handle();
        self.dirty.flush(|index, generation| {
            let offset = index as u64 * PAGE;
            let len = PAGE.min(self.len - offset);
            // SAFETY: begin revokes writable translations. A later write has
            // its own packet. Read only file bytes, never persist EOF padding.
            let attempt = unsafe { axon_sys::vmo_writeback_begin(source, offset, generation)? };
            let result = unsafe {
                axon_sys::vmo_read(source, offset, self.scratch.as_mut_ptr() as u64, len)
            }
            .and_then(|()| {
                match tmp.write_at(self.id, offset, &self.scratch[..len as usize]) {
                    Ok(written) if written == len as usize => Ok(()),
                    _ => Err(Status::BAD_STATE),
                }
            });
            unsafe {
                axon_sys::vmo_writeback_end(source, offset, attempt, u64::from(result.is_ok()))
                    .map_err(|error| {
                        if error == Status::SHOULD_WAIT {
                            Status::BAD_STATE
                        } else {
                            error
                        }
                    })?
            };
            result
        })
    }
    pub fn tick(&mut self, tmp: &mut Tmpfs) -> Result<(), Status> {
        self.collect(tmp)?;
        self.worker.run_once(|| {
            let result = self.flush(tmp).and_then(|_| self.collect(tmp));
            let dirty = self.dirty.pending();
            result.map(|_| dirty)
        })?;
        Ok(())
    }
    pub fn sync(&mut self, tmp: &mut Tmpfs) -> Result<(), Status> {
        self.collect(tmp)?;
        self.worker.wake()?;
        let result = drain(|| {
            self.collect(tmp)?;
            if !self.worker.run_once(|| {
                let result = self.flush(tmp).and_then(|_| self.collect(tmp));
                let dirty = self.dirty.pending();
                result.map(|_| dirty)
            })? {
                self.worker.wake()?;
                return Ok(true);
            }
            Ok(self.dirty.pending())
        });
        result
    }
    pub fn shutdown(&mut self, tmp: &mut Tmpfs) -> Result<(), Status> {
        self.collect(tmp)?;
        self.worker.wake()?;
        let result = drain(|| {
            self.collect(tmp)?;
            if !self.worker.run_once(|| {
                let result = self.flush(tmp).and_then(|_| self.collect(tmp));
                let dirty = self.dirty.pending();
                result.map(|_| dirty)
            })? {
                self.worker.wake()?;
                return Ok(true);
            }
            Ok(self.dirty.pending())
        });
        result?;
        self.worker.shutdown()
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
