//! Each pager has a private Port. The read cache requests pages with a
//! nonblocking VMO read; mapped files use a separate source per open and
//! service faults from another process. The host never faults on itself.
use crate::directory_cursor::{DirectoryCursor, PAGE_LIMIT};
use crate::files::FileReader;
use crate::root_stream::{MAX_RPC_READ, root};
use alloc::{rc::Rc, string::String, vec::Vec};
use axon_abi::{Handle, Instant, PacketKind, Status};
use axon_axi::{message::HandleIndex, rpc::Packet};
use axon_rt::axi::Slot;
use axon_rt::channel::MappedChannel;
use axon_sys::OwnedHandle;
use axon_vfsd::{BlockDevice, BlockError, Ext4Error, FilesystemProvider, Inode, ResolveError};
use core::cell::Cell;
use core::fmt::Write;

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

struct RemoteRoot {
    provider: (u64, u64),
    leases: Vec<RemoteLease>,
    pages: Rc<Cell<u64>>,
    client: root::RootClient<Slot>,
    path: String,
}

struct RemoteLease {
    cache: OwnedHandle,
    events: MappedChannel,
    range: core::ops::Range<u64>,
}

trait PageSource {
    fn fill(&mut self, number: u32, offset: u64, out: &mut [u8]) -> Result<(), ResolveError>;
}

impl<D: BlockDevice> PageSource for FilesystemProvider<D> {
    fn fill(&mut self, number: u32, offset: u64, out: &mut [u8]) -> Result<(), ResolveError> {
        if self.read_at(number, offset, out)? != out.len() {
            return Err(IO);
        }
        Ok(())
    }
}

struct OpenSource<'a> {
    host: &'a mut crate::services::Services,
    remote: Option<&'a RemoteRoot>,
}

impl PageSource for OpenSource<'_> {
    fn fill(&mut self, number: u32, offset: u64, out: &mut [u8]) -> Result<(), ResolveError> {
        let Some(remote) = self.remote else {
            return self.host.files.root.fill(number, offset, out);
        };
        remote
            .load(&mut self.host.runtime, offset, out)
            .map_err(|_| IO)
    }
}

impl RemoteRoot {
    fn connect(
        processes: &crate::process_group::Group<'_>,
        runtime: &axon_rt::executor::Runtime,
        pages: Rc<Cell<u64>>,
        path: String,
    ) -> Result<Self, Status> {
        use axon_abi::Rights;
        let slot = processes.slot("vfs.root").ok_or(Status::PEER_CLOSED)?;
        if axon_rt::axi::protocol_id(slot)? != root::PROTOCOL_ID {
            return Err(Status::PROTOCOL_MISMATCH);
        }
        Ok(Self {
            provider: processes
                .active_generation("vfs.root")
                .ok_or(Status::PEER_CLOSED)?,
            leases: Vec::new(),
            pages,
            client: root::RootClient {
                slot: Slot::new(
                    runtime.reactor(),
                    slot.restrict(Rights::WRITE | Rights::INSPECT)?,
                ),
            },
            path,
        })
    }

    fn validate(&self, host: &crate::services::Services) -> Result<(), Status> {
        if host.processes.active_generation("vfs.root") != Some(self.provider) {
            return Err(Status::PEER_CLOSED);
        }
        Ok(())
    }

    fn directory_page(
        &self,
        host: &mut crate::services::Services,
        cursor: &mut DirectoryCursor,
        deadline: Instant,
    ) -> Result<Vec<root::Entry>, ResolveError> {
        self.validate(host).map_err(|_| IO)?;
        if unsafe { axon_sys::clock_get() }.map_err(|_| IO)?.0 >= deadline.0 {
            return Err(IO);
        }
        let call = self.client.readdir(root::ReaddirRequest {
            path: self.path.clone(),
            cookie: cursor.cookie(),
            limit: PAGE_LIMIT,
        });
        let response = host
            .runtime
            .block_on(host.runtime.reactor().timeout(call, deadline))
            .flatten()
            .map_err(|_| IO)?
            .map_err(|_| IO)?;
        self.validate(host).map_err(|_| IO)?;
        let entries = response.map_err(|error| match error {
            root::RootError::NotFound => ResolveError::NotFound,
            root::RootError::NotDirectory => ResolveError::NotDirectory,
            root::RootError::InvalidPath => ResolveError::InvalidPath,
            _ => IO,
        })?;
        cursor.advance(&entries).map_err(|_| IO)?;
        Ok(entries)
    }

    fn load(
        &self,
        runtime: &mut axon_rt::executor::Runtime,
        offset: u64,
        out: &mut [u8],
    ) -> Result<(), Status> {
        let reactor = runtime.reactor();
        let deadline = crate::plugin_process::deadline()?;
        for (index, chunk) in out.chunks_mut(MAX_RPC_READ as usize).enumerate() {
            let call = self.client.read(root::ReadRequest {
                path: self.path.clone(),
                offset: offset + index as u64 * u64::from(MAX_RPC_READ),
                len: chunk.len() as u32,
            });
            let bytes = runtime
                .block_on(reactor.timeout(call, deadline))
                .flatten()?
                .map_err(|error| match error {
                    axon_axi::rpc::CallError::Transport(status) => status,
                    _ => Status::PROTOCOL_MISMATCH,
                })?
                .map_err(|_| Status::BAD_STATE)?;
            if bytes.0.len() != chunk.len() {
                return Err(Status::PROTOCOL_MISMATCH);
            }
            chunk.copy_from_slice(&bytes.0);
        }
        self.pages.set(self.pages.get().saturating_add(1));
        Ok(())
    }
}

pub struct FilePager {
    // MRU last. Each mount has its own cache, so bind aliases share pages
    // but an inode number from another device can never select this VMO.
    windows: Vec<Window>,
    generation: Option<(u64, u64)>,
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
            generation: None,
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

    fn load(
        &mut self,
        root: &mut impl PageSource,
        file: Inode,
        offset: u64,
    ) -> Result<(), ResolveError> {
        self.scratch.fill(0);
        let expected = (file.size - offset).min(PAGE) as usize;
        root.fill(file.number, offset, &mut self.scratch[..expected])
    }

    fn serve(
        &mut self,
        root: &mut impl PageSource,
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

    fn read_page(
        &mut self,
        root: &mut impl PageSource,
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
    remote: Option<RemoteRoot>,
    window: Window,
    file: Inode,
    pager: FilePager,
}

impl MappedFile {
    pub fn open(
        scope: Handle,
        file: Inode,
        path: String,
        host: &crate::services::Services,
    ) -> Result<Self, Status> {
        let pager = FilePager::new(scope)?;
        let remote = if host.processes.supervision("vfs.root").is_some() {
            Some(RemoteRoot::connect(
                &host.processes,
                &host.runtime,
                host.remote_pages.clone(),
                path,
            )?)
        } else {
            None
        };
        let window = pager.source(file.number, 0, file.size)?;
        Ok(Self {
            remote,
            window,
            file,
            pager,
        })
    }

    pub fn view(
        &mut self,
        host: &mut crate::services::Services,
        offset: u64,
        length: u64,
    ) -> Result<OwnedHandle, Status> {
        let Some(remote) = &mut self.remote else {
            return unsafe {
                Ok(OwnedHandle::from_raw(axon_sys::vmo_pager_view(
                    self.window.vmo.as_handle(),
                    offset,
                    length,
                )?))
            };
        };
        remote.validate(host)?;
        let call = remote.client.open_pager_resources(Packet {
            body: root::OpenPagerRequest {
                path: remote.path.clone(),
                offset,
                length,
            },
            handles: Vec::new(),
        });
        let reactor = host.runtime.reactor();
        let reply = host
            .runtime
            .block_on(reactor.timeout(call, crate::plugin_process::deadline()?))??
            .map_err(|error| match error {
                axon_axi::rpc::CallError::Transport(status) => status,
                _ => Status::PROTOCOL_MISMATCH,
            })?;
        match reply.body {
            Ok(root::PagerGrant {
                view: HandleIndex(0),
                cache: HandleIndex(1),
                events: HandleIndex(2),
            }) => (),
            Err(root::RootError::InvalidRange) => return Err(Status::INVALID_ARGS),
            Err(_) => return Err(Status::BAD_STATE),
            _ => return Err(Status::PROTOCOL_MISMATCH),
        }
        let [view, cache, end] = reply
            .handles
            .try_into()
            .map_err(|_| Status::PROTOCOL_MISMATCH)?;
        let events = unsafe {
            MappedChannel::map(
                host.region,
                end,
                crate::root_stream::event_layout()?,
                axon_abi::channel::Side::B,
            )?
        };
        remote.leases.push(RemoteLease {
            cache,
            events,
            range: offset..offset + length,
        });
        Ok(view)
    }

    /// Node.read and mmap share this open's resident pages. A miss is
    /// serviced synchronously, never by blocking on our own mapping.
    pub fn read(
        &mut self,
        host: &mut crate::services::Services,
        offset: u64,
        out: &mut [u8],
    ) -> Result<(), ResolveError> {
        if out.len() as u64 > self.file.size.saturating_sub(offset) {
            return Err(IO);
        }
        if let Some(remote) = &self.remote {
            remote.validate(host).map_err(|_| IO)?;
        }
        let mut done = 0;
        while done < out.len() {
            let pos = offset + done as u64;
            let count = (out.len() - done).min((PAGE - pos % PAGE) as usize);
            if let Some(lease) = self.remote.as_ref().and_then(|remote| {
                remote
                    .leases
                    .iter()
                    .find(|lease| lease.range.contains(&pos))
            }) {
                let result = unsafe {
                    axon_sys::vmo_read(
                        lease.cache.as_handle(),
                        pos - lease.range.start,
                        out[done..].as_mut_ptr() as u64,
                        count as u64,
                    )
                };
                match result {
                    Ok(()) => {
                        done += count;
                        continue;
                    }
                    Err(Status::SHOULD_WAIT) => (),
                    Err(_) => return Err(IO),
                }
            }
            self.pager.read_page(
                &mut OpenSource {
                    host,
                    remote: self.remote.as_ref(),
                },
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

    pub fn poll(&mut self, host: &mut crate::services::Services) -> Result<Option<u64>, Status> {
        if let Some(remote) = &mut self.remote {
            remote.validate(host)?;
            for lease in &mut remote.leases {
                match unsafe { axon_sys::chan_take(lease.events.end().as_handle()) } {
                    Ok(bits) if bits & axon_abi::signals::PEER_CLOSED != 0 => {
                        return Err(Status::PEER_CLOSED);
                    }
                    Ok(_) | Err(Status::SHOULD_WAIT) => (),
                    Err(error) => return Err(error),
                }
                match lease
                    .events
                    .ring_buffer()?
                    .pop_message::<root::PageEvent>(&mut [0; crate::root_stream::EVENT_BYTES])
                {
                    Ok(event)
                        if lease.range.contains(&event.offset)
                            && event.offset.is_multiple_of(PAGE) =>
                    {
                        remote.pages.set(remote.pages.get().saturating_add(1));
                        self.pager.supplied += 1;
                        return Ok(Some(event.offset));
                    }
                    Ok(_) => return Err(Status::PROTOCOL_MISMATCH),
                    Err(Status::SHOULD_WAIT) => (),
                    Err(error) => return Err(error),
                }
            }
        }
        self.pager
            .serve(
                &mut OpenSource {
                    host,
                    remote: self.remote.as_ref(),
                },
                self.file,
                &self.window,
                None,
            )
            .map_err(|_| Status::BAD_STATE)
    }
}

struct ShellSource<'a> {
    runtime: &'a mut axon_rt::executor::Runtime,
    remote: RemoteRoot,
}

impl PageSource for ShellSource<'_> {
    fn fill(&mut self, _: u32, offset: u64, out: &mut [u8]) -> Result<(), ResolveError> {
        self.remote.load(self.runtime, offset, out).map_err(|_| IO)
    }
}

pub fn cat(host: &mut crate::services::Services, arg: &str) -> core::fmt::Result {
    if host.processes.supervision("vfs.root").is_none() {
        return host.files.command("cat", arg, &mut host.console);
    }
    host.files.command_with(
        "cat",
        arg,
        &mut host.console,
        |files, number, path, offset, out| {
            let file = files.root.inode(number)?;
            let path = String::from_utf8(path).map_err(|_| ResolveError::InvalidPath)?;
            let remote = RemoteRoot::connect(
                &host.processes,
                &host.runtime,
                host.remote_pages.clone(),
                path,
            )
            .map_err(|_| IO)?;
            let generation = remote.provider;
            let mut source = ShellSource {
                runtime: &mut host.runtime,
                remote,
            };
            files
                .reader
                .read_cached(&mut source, file, Some(generation), offset, out)
        },
    )
}

pub fn ls(host: &mut crate::services::Services, arg: &str) -> core::fmt::Result {
    let resolved = match host.files.resolve(if arg.is_empty() { "." } else { arg }) {
        Ok(path) => path,
        Err(error) => return write_error(&mut host.console, "ls", arg, error),
    };
    if resolved.mount.filesystem == crate::files::TMP_DEVICE {
        return host.files.command("ls", arg, &mut host.console);
    }
    let path = match String::from_utf8(resolved.local_path) {
        Ok(path) if path.starts_with('/') => path,
        Ok(path) => alloc::format!("/{path}"),
        Err(_) => return write_error(&mut host.console, "ls", arg, ResolveError::InvalidPath),
    };
    let remote = match RemoteRoot::connect(
        &host.processes,
        &host.runtime,
        host.remote_pages.clone(),
        path,
    ) {
        Ok(remote) => remote,
        Err(_) => return write_error(&mut host.console, "ls", arg, IO),
    };
    let Ok(deadline) = crate::plugin_process::deadline() else {
        return write_error(&mut host.console, "ls", arg, IO);
    };
    let mut cursor = DirectoryCursor::default();
    loop {
        let entries = match remote.directory_page(host, &mut cursor, deadline) {
            Ok(entries) => entries,
            Err(error) => return write_error(&mut host.console, "ls", arg, error),
        };
        if entries.is_empty() {
            break;
        }
        for entry in entries {
            writeln!(host.console, "{:>8}  {}\r", entry.inode, entry.name)
                .map_err(|_| core::fmt::Error)?;
        }
    }
    Ok(())
}

fn write_error(
    out: &mut impl core::fmt::Write,
    cmd: &str,
    arg: &str,
    error: ResolveError,
) -> core::fmt::Result {
    writeln!(out, "{cmd}: {arg}: {error:?}\r")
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
        self.read_cached(root, file, None, offset, out)
    }
}

impl FilePager {
    fn read_cached(
        &mut self,
        root: &mut impl PageSource,
        file: Inode,
        generation: Option<(u64, u64)>,
        offset: u64,
        out: &mut [u8],
    ) -> Result<usize, ResolveError> {
        if !file.is_file() {
            return Err(Ext4Error::NotFile.into());
        }
        if self.generation != generation {
            self.windows.clear();
            self.generation = generation;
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
