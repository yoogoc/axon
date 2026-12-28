//! Each pager has a private Port. The read cache requests pages with a
//! nonblocking VMO read; mapped files use a separate source per open and
//! service faults from another process. The host never faults on itself.
use crate::files::FileReader;
use alloc::vec::Vec;
use axon_abi::{Handle, Instant, PacketKind, Status};
use axon_sys::OwnedHandle;
use axon_vfsd::{BlockDevice, BlockError, Ext4Error, FilesystemProvider, Inode, ResolveError};

const PAGE: u64 = 4096;
const WINDOW: u64 = PAGE * 4;
const WINDOWS: usize = 2;
const IO: ResolveError = ResolveError::Io(BlockError::Io);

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
        self.source(file.number, start, (file.size - start).min(WINDOW))
    }

    fn source(&self, number: u32, start: u64, size: u64) -> Result<Window, Status> {
        // SAFETY: no pointers. Only this pager owns the newly created entry.
        let vmo = unsafe {
            OwnedHandle::from_raw(axon_sys::vmo_create_paged(self.factory.as_handle(), size)?)
        };
        let koid = unsafe { axon_sys::obj_koid(vmo.as_handle())? };
        Ok(Window {
            number,
            start,
            vmo,
            koid,
        })
    }

    fn load<D: BlockDevice>(
        &mut self,
        root: &mut FilesystemProvider<D>,
        file: Inode,
        offset: u64,
    ) -> Result<(), ResolveError> {
        self.scratch.fill(0);
        let expected = (file.size - offset).min(PAGE) as usize;
        if root.read_at(file.number, offset, &mut self.scratch)? != expected {
            return Err(IO);
        }
        Ok(())
    }

    fn serve<D: BlockDevice>(
        &mut self,
        root: &mut FilesystemProvider<D>,
        file: Inode,
        window: &Window,
        expected: Option<u64>,
    ) -> Result<Option<u64>, ResolveError> {
        // SAFETY: only this pager consumes its private Port.
        let (key, kind, signals, object, page, size, token) =
            match unsafe { axon_sys::port_wait(self.port.as_handle(), Instant(0)) } {
                Err(Status::TIMED_OUT) => return Ok(None),
                result => result.map_err(|_| IO)?,
            };
        if key != self.key
            || PacketKind::from_raw(kind) != Some(PacketKind::PageRequest)
            || signals != 0
            || object != window.koid
            || !page.is_multiple_of(PAGE)
            || page >= file.size.saturating_sub(window.start)
            || expected.is_some_and(|pos| pos != page)
            || size != PAGE
            || token == 0
        {
            return Err(IO);
        }
        let vmo = window.vmo.as_handle();
        let disk_offset = window.start + page;
        let result = self.load(root, file, disk_offset).and_then(|()| {
            // SAFETY: scratch is a full initialized page, including EOF padding.
            unsafe { axon_sys::vmo_supply(vmo, page, token, self.scratch.as_ptr() as u64) }
                .map_err(|_| IO)
        });
        if let Err(error) = result {
            unsafe { axon_sys::vmo_fail(vmo, page, token) }.map_err(|_| IO)?;
            return Err(error);
        }
        self.supplied = self.supplied.saturating_add(1);
        Ok(Some(disk_offset))
    }

    fn read_page<D: BlockDevice>(
        &mut self,
        root: &mut FilesystemProvider<D>,
        file: Inode,
        window: &Window,
        offset: u64,
        out: &mut [u8],
    ) -> Result<(), ResolveError> {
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
        let page = pos / PAGE * PAGE;
        if self.serve(root, file, window, Some(page))?.is_none() {
            return Err(IO);
        }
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

/// The open file owns a sparse source independently of the read cache's MRU.
pub struct MappedFile {
    window: Window,
    file: Inode,
    pager: FilePager,
}

impl MappedFile {
    pub fn open(scope: Handle, file: Inode) -> Result<Self, Status> {
        let pager = FilePager::new(scope)?;
        let window = pager.source(file.number, 0, file.size)?;
        Ok(Self {
            window,
            file,
            pager,
        })
    }

    pub fn source(&self) -> Handle {
        self.window.vmo.as_handle()
    }

    /// Node.read and mmap share this open's resident pages. A miss is
    /// serviced synchronously, never by blocking on our own mapping.
    pub fn read<D: BlockDevice>(
        &mut self,
        root: &mut FilesystemProvider<D>,
        offset: u64,
        out: &mut [u8],
    ) -> Result<(), ResolveError> {
        if out.len() as u64 > self.file.size.saturating_sub(offset) {
            return Err(IO);
        }
        let mut done = 0;
        while done < out.len() {
            let pos = offset + done as u64;
            let count = (out.len() - done).min((PAGE - pos % PAGE) as usize);
            self.pager.read_page(
                root,
                self.file,
                &self.window,
                pos,
                &mut out[done..done + count],
            )?;
            done += count;
        }
        Ok(())
    }

    pub fn supplied(&self) -> u64 {
        self.pager.supplied
    }

    pub fn poll<D: BlockDevice>(
        &mut self,
        root: &mut FilesystemProvider<D>,
    ) -> Result<Option<u64>, ResolveError> {
        self.pager.serve(root, self.file, &self.window, None)
    }
}

impl<D: BlockDevice> FileReader<D> for FilePager {
    fn read(
        &mut self,
        root: &mut FilesystemProvider<D>,
        number: u32,
        offset: u64,
        out: &mut [u8],
    ) -> Result<usize, ResolveError> {
        let file = root.inode(number)?;
        if !file.is_file() {
            return Err(Ext4Error::NotFile.into());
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
