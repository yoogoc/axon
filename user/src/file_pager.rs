//! A private Port serves the read-only root. Only one page request can be
//! outstanding: the cooperative host issues a nonblocking VMO read, services
//! the packet synchronously and retries, never faulting on its own mapping.
use crate::files::FileReader;
use alloc::vec::Vec;
use axon_abi::{Handle, Instant, PacketKind, Status};
use axon_sys::OwnedHandle;
use axon_vfsd::{BlockDevice, BlockError, Ext4Error, Ext4Fs, Inode};

const PAGE: u64 = 4096;
const WINDOW: u64 = PAGE * 4;
const WINDOWS: usize = 2;
const IO: Ext4Error = Ext4Error::Device(BlockError::Io);

struct Window {
    number: u32,
    start: u64,
    vmo: OwnedHandle,
    koid: u64,
}

pub struct FilePager {
    // MRU last. Each mount has its own cache, so bind aliases share pages
    // but an inode number from another device can never select this VMO.
    windows: Vec<Window>,
    scratch: Vec<u8>,
    factory: OwnedHandle,
    key: u64,
    port: OwnedHandle,
    pub supplied: u64,
    pub prefetched: u64,
    pub hits: u64,
}

impl FilePager {
    pub fn new(scope: Handle) -> Result<Self, Status> {
        // SAFETY: these calls take no pointers and each successful constructor
        // transfers a fresh handle table entry to exactly one owner.
        let (port, factory, key) = unsafe {
            let port = OwnedHandle::from_raw(axon_sys::port_create(scope, 1)?);
            let factory = OwnedHandle::from_raw(axon_sys::pager_create(port.as_handle())?);
            let key = axon_sys::obj_koid(factory.as_handle())?;
            (port, factory, key)
        };
        Ok(Self {
            windows: Vec::with_capacity(WINDOWS),
            scratch: alloc::vec![0; PAGE as usize],
            factory,
            key,
            port,
            supplied: 0,
            prefetched: 0,
            hits: 0,
        })
    }

    fn window(&mut self, file: Inode, start: u64) -> Result<Window, Status> {
        if let Some(i) = self
            .windows
            .iter()
            .position(|w| w.number == file.number && w.start == start)
        {
            return Ok(self.windows.remove(i));
        }
        if self.windows.len() == WINDOWS {
            self.windows.remove(0);
        }
        let size = (file.size - start).min(WINDOW);
        // SAFETY: no pointers. Only this cache owns the newly created entry.
        let vmo = unsafe {
            OwnedHandle::from_raw(axon_sys::vmo_create_paged(self.factory.as_handle(), size)?)
        };
        let koid = unsafe { axon_sys::obj_koid(vmo.as_handle())? };
        Ok(Window {
            number: file.number,
            start,
            vmo,
            koid,
        })
    }

    fn load<D: BlockDevice>(
        &mut self,
        root: &mut Ext4Fs<D>,
        file: Inode,
        offset: u64,
    ) -> Result<(), Ext4Error> {
        self.scratch.fill(0);
        let expected = (file.size - offset).min(PAGE) as usize;
        if root.read_at(file.number, offset, &mut self.scratch)? != expected {
            return Err(IO);
        }
        Ok(())
    }

    fn read_page<D: BlockDevice>(
        &mut self,
        root: &mut Ext4Fs<D>,
        file: Inode,
        window: &Window,
        offset: u64,
        out: &mut [u8],
    ) -> Result<(), Ext4Error> {
        let vmo = window.vmo.as_handle();
        let pos = offset - window.start;
        // SAFETY: out stays exclusively borrowed for each synchronous copy.
        let mut read =
            || unsafe { axon_sys::vmo_read(vmo, pos, out.as_mut_ptr() as u64, out.len() as u64) };
        match read() {
            Ok(()) => {
                self.hits = self.hits.saturating_add(1);
                return Ok(());
            }
            Err(Status::SHOULD_WAIT) => (),
            Err(_) => return Err(IO),
        }
        // The kernel publishes the request before returning SHOULD_WAIT. Do
        // not park the console/network thread if the packet is absent.
        let (key, kind, signals, object, page, size, token) =
            unsafe { axon_sys::port_wait(self.port.as_handle(), Instant(0)) }.map_err(|_| IO)?;
        if key != self.key
            || PacketKind::from_raw(kind) != Some(PacketKind::PageRequest)
            || signals != 0
            || object != window.koid
            || page != pos / PAGE * PAGE
            || size != PAGE
            || token == 0
        {
            return Err(IO);
        }
        let disk_offset = window.start + page;
        let result = self.load(root, file, disk_offset).and_then(|()| {
            // SAFETY: scratch is a full initialized page, including EOF padding.
            unsafe { axon_sys::vmo_supply(vmo, page, token, self.scratch.as_ptr() as u64) }
                .map_err(|_| IO)
        });
        if let Err(error) = result {
            // Never leave a consumed request pending. The caller also drops
            // this window, allowing a subsequent open to retry the device.
            unsafe { axon_sys::vmo_fail(vmo, page, token) }.map_err(|_| IO)?;
            return Err(error);
        }
        self.supplied = self.supplied.saturating_add(1);
        read().map_err(|_| IO)?;
        // Read ahead at most one page after a full sequential miss. Never
        // allocate another window or fail the completed read for speculation.
        let next = page + PAGE;
        if out.len() == PAGE as usize && next < WINDOW && next < file.size - window.start
            && self.load(root, file, window.start + next).is_ok()
            // SAFETY: load initialized the entire page, including the EOF tail.
            && unsafe { axon_sys::vmo_prefetch(vmo, next, self.scratch.as_ptr() as u64) }.is_ok()
        {
            self.prefetched = self.prefetched.saturating_add(1);
        }
        Ok(())
    }
}

impl<D: BlockDevice> FileReader<D> for FilePager {
    fn read(
        &mut self,
        root: &mut Ext4Fs<D>,
        number: u32,
        offset: u64,
        out: &mut [u8],
    ) -> Result<usize, Ext4Error> {
        let file = root.inode(number)?;
        if !file.is_file() {
            return Err(Ext4Error::NotFile);
        }
        let len = file.size.saturating_sub(offset).min(out.len() as u64) as usize;
        let mut done = 0;
        while done < len {
            let cursor = offset + done as u64;
            let count = (len - done).min((PAGE - cursor % PAGE) as usize);
            let window = self
                .window(file, cursor / WINDOW * WINDOW)
                .map_err(|_| IO)?;
            self.read_page(root, file, &window, cursor, &mut out[done..done + count])?;
            self.windows.push(window);
            done += count;
        }
        Ok(len)
    }
}
