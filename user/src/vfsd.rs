#![no_std]
#![no_main]
extern crate alloc;

use alloc::{rc::Rc, vec, vec::Vec};
use axon_abi::{Instant, Status, channel::Side, signals};
use axon_axi::{
    message::{Bytes, HandleIndex},
    rpc::Packet,
};
use axon_plugin::{Ctx, Error, Plugin};
use axon_rt::channel::MappedChannel;
use axon_sys::OwnedHandle;
use axon_vfsd::{BlockDevice, BlockError, FilesystemProvider, ROOT_INODE, SECTOR_SIZE};
use core::cell::{Cell, RefCell};

mod fs_directory;
mod root_backend;
use fs_directory::{Publication, dir};
mod root_stream;
use alloc::boxed::Box;
use axon_abi::{Handle, Rights};
use axon_rt::executor::Reactor;
use core::{
    future::{Future, poll_fn},
    pin::Pin,
    task::{Poll, Waker},
};
use root_stream::{ENTRY, LIMIT, MAX_READ, layout, root};

#[allow(dead_code)]
mod block {
    include!(concat!(env!("OUT_DIR"), "/axon_dev_block.rs"));
}

#[allow(dead_code)]
mod vfs {
    include!(concat!(env!("OUT_DIR"), "/axon_vfs_supervisor.rs"));
}

#[allow(dead_code)]
mod volume {
    include!(concat!(env!("OUT_DIR"), "/axon_fs_filesystem.rs"));
}

#[axon_plugin::plugin(
    name = "vfsd",
    manifest = "vfsd/plugin.toml",
    inject = ["dev.blk.0"],
    provide = ["supervisor", "vfs.root", "vfs.volume"]
)]
struct Vfsd;

type Mount = Rc<RefCell<FilesystemProvider<RootDisk>>>;
type Stream = Pin<Box<dyn Future<Output = Result<(), Status>>>>;

struct RootServer {
    directory: Publication,
    fs: Mount,
    stats: Cell<Option<axon_vfsd::ProviderStats>>,
    failed: Rc<Cell<bool>>,
    scope: Handle,
    region: Handle,
    reactor: Reactor,
    streams: RefCell<Vec<Stream>>,
    driver: RefCell<Option<Waker>>,
    pagers: RefCell<Vec<PagerSession>>,
}

const PAGE: u64 = 4096;

struct PagerSession {
    events: MappedChannel,
    source: OwnedHandle,
    port: OwnedHandle,
    key: u64,
    koid: u64,
    file: root_backend::File,
    file_size: u64,
    range: core::ops::Range<u64>,
    scratch: [u8; PAGE as usize],
    _owner: OwnedHandle,
}

impl PagerSession {
    fn new(
        scope: Handle,
        fs: &mut FilesystemProvider<RootDisk>,
        region: Handle,
        request: &root::OpenPagerRequest,
    ) -> Result<(Self, OwnedHandle), Status> {
        let file = root_backend::open(fs, &request.path).map_err(|_| Status::NOT_FOUND)?;
        let file_size = root_backend::size(fs, &file).map_err(|_| Status::BAD_STATE)?;
        let end = request
            .offset
            .checked_add(request.length)
            .ok_or(Status::INVALID_ARGS)?;
        if !request.offset.is_multiple_of(PAGE)
            || !request.length.is_multiple_of(PAGE)
            || request.length == 0
            || request.length > root_stream::PAGE_EVENTS * PAGE
            || end
                > file_size
                    .checked_next_multiple_of(PAGE)
                    .ok_or(Status::INVALID_ARGS)?
        {
            return Err(Status::INVALID_ARGS);
        }
        unsafe {
            let layout = root_stream::event_layout()?;
            let owner = OwnedHandle::from_raw(axon_sys::scope_create(
                scope,
                128 << 10,
                root_stream::PAGER_OBJECTS,
                0,
                1,
            )?);
            let scope = owner.as_handle();
            let (left, right) =
                axon_sys::chan_create(scope, layout.entries().into(), layout.entry_size() as u64)?;
            let left = OwnedHandle::from_raw(left);
            let right = OwnedHandle::from_raw(right);
            let events = MappedChannel::map(region, left, layout, Side::A)?;
            let grant =
                right.restrict(Rights::MAP | Rights::WAIT | Rights::SIGNAL | Rights::TRANSFER)?;
            let port = OwnedHandle::from_raw(axon_sys::port_create(scope, 1)?);
            let factory = OwnedHandle::from_raw(axon_sys::pager_create(port.as_handle())?);
            let key = axon_sys::obj_koid(factory.as_handle())?;
            let source =
                OwnedHandle::from_raw(axon_sys::vmo_create_paged(factory.as_handle(), end)?);
            let koid = axon_sys::obj_koid(source.as_handle())?;
            Ok((
                Self {
                    events,
                    source,
                    port,
                    key,
                    koid,
                    file,
                    file_size,
                    range: request.offset..end,
                    scratch: [0; PAGE as usize],
                    _owner: owner,
                },
                grant,
            ))
        }
    }

    fn view(&self) -> Result<OwnedHandle, Status> {
        unsafe {
            Ok(OwnedHandle::from_raw(axon_sys::vmo_pager_view(
                self.source.as_handle(),
                self.range.start,
                self.range.end - self.range.start,
            )?))
        }
    }

    fn live(&self) -> bool {
        match unsafe { axon_sys::chan_take(self.events.end().as_handle()) } {
            Ok(bits) => bits & signals::PEER_CLOSED == 0,
            Err(error) => error == Status::SHOULD_WAIT,
        }
    }

    fn poll(&mut self, fs: &mut FilesystemProvider<RootDisk>) -> Result<(), Status> {
        let (key, kind, signals, object, page, size, token) =
            match unsafe { axon_sys::port_wait(self.port.as_handle(), Instant(0)) } {
                Err(Status::TIMED_OUT) => return Ok(()),
                result => result?,
            };
        if key != self.key
            || axon_abi::PacketKind::from_raw(kind) != Some(axon_abi::PacketKind::PageRequest)
            || signals != 0
            || object != self.koid
            || token == 0
            || size != PAGE
            || !page.is_multiple_of(PAGE)
            || !self.range.contains(&page)
        {
            return Err(Status::PROTOCOL_MISMATCH);
        }
        self.scratch.fill(0);
        let count = (self.file_size.saturating_sub(page)).min(PAGE) as usize;
        let result = root_backend::read(fs, &self.file, page, &mut self.scratch[..count])
            .map_err(|_| Status::BAD_STATE)
            .and_then(|read| (read == count).then_some(()).ok_or(Status::BAD_STATE))
            .and_then(|()| unsafe {
                axon_sys::vmo_supply(
                    self.source.as_handle(),
                    page,
                    token,
                    self.scratch.as_ptr() as u64,
                )
            });
        if let Err(error) = result {
            unsafe { axon_sys::vmo_fail(self.source.as_handle(), page, token)? };
            return Err(error);
        }
        self.events.ring_buffer()?.push_message(
            &root::PageEvent { offset: page },
            &mut [0; root_stream::EVENT_BYTES],
        )
    }
}

async fn serve_file(
    fs: Mount,
    failed: Rc<Cell<bool>>,
    file: root_backend::File,
    mut channel: MappedChannel,
    reactor: Reactor,
    _owner: OwnedHandle,
) -> Result<(), Status> {
    let mut scratch = [0; ENTRY];
    loop {
        if failed.get() {
            return Ok(());
        }
        if reactor.channel(channel.end()).await? & signals::PEER_CLOSED != 0 {
            return Ok(());
        }
        for _ in 0..layout()?.entries() {
            let range = match channel
                .ring_buffer()?
                .pop_message::<root::Range>(&mut scratch)
            {
                Ok(range) => range,
                Err(Status::SHOULD_WAIT) => break,
                Err(error) => return Err(error),
            };
            let data =
                if range.len > MAX_READ || range.offset.checked_add(range.len.into()).is_none() {
                    Err(root::RootError::InvalidRange)
                } else {
                    let mut bytes = alloc::vec![0; range.len as usize];
                    root_backend::read(&mut fs.borrow_mut(), &file, range.offset, &mut bytes).map(
                        |count| {
                            bytes.truncate(count);
                            Bytes(bytes)
                        },
                    )
                };
            channel
                .ring_buffer()?
                .push_message(&root::Chunk { data }, &mut scratch)?;
            channel.notify()?;
            if failed.get() {
                return Ok(());
            }
        }
        reactor.sleep(1).await?;
    }
}

impl RootServer {
    async fn drive(&self) {
        poll_fn(|cx| {
            self.driver.replace(Some(cx.waker().clone()));
            if self.failed.get() {
                self.streams.borrow_mut().clear();
                self.pagers.borrow_mut().clear();
                return Poll::Ready(());
            }
            let mut pagers = self.pagers.borrow_mut();
            pagers.retain_mut(|pager| {
                !self.failed.get() && pager.live() && pager.poll(&mut self.fs.borrow_mut()).is_ok()
            });
            self.streams
                .borrow_mut()
                .retain_mut(|stream| stream.as_mut().poll(cx).is_pending());
            Poll::<()>::Pending
        })
        .await
    }

    fn healthy(&self) -> bool {
        !self.failed.get()
    }

    fn open_file(&self, file: root_backend::File) -> Result<OwnedHandle, Status> {
        let mut streams = self.streams.borrow_mut();
        if streams.len() >= LIMIT {
            return Err(Status::NO_RESOURCES);
        }
        let layout = layout()?;
        let owner = unsafe {
            OwnedHandle::from_raw(axon_sys::scope_create(
                self.scope,
                128 << 10,
                root_stream::OBJECTS,
                0,
                1,
            )?)
        };
        let (channel, client) = unsafe {
            let (left, right) =
                axon_sys::chan_create(owner.as_handle(), layout.entries().into(), ENTRY as u64)
                    .inspect_err(|error| {
                        axon_rt::println!("vfsd: channel allocation: {error:?}")
                    })?;
            let server = OwnedHandle::from_raw(left);
            let client = OwnedHandle::from_raw(right);
            (
                MappedChannel::map(self.region, server, layout, Side::A)
                    .inspect_err(|error| axon_rt::println!("vfsd: channel mapping: {error:?}"))?,
                client,
            )
        };
        let grant = client
            .restrict(Rights::MAP | Rights::WAIT | Rights::SIGNAL | Rights::TRANSFER)
            .inspect_err(|error| axon_rt::println!("vfsd: channel grant: {error:?}"))?;
        streams.push(Box::pin(serve_file(
            self.fs.clone(),
            self.failed.clone(),
            file,
            channel,
            self.reactor.clone(),
            owner,
        )));
        if let Some(driver) = self.driver.take() {
            driver.wake();
        }
        Ok(grant)
    }

    fn open_pager(
        &self,
        request: &root::OpenPagerRequest,
    ) -> Result<Vec<OwnedHandle>, root::RootError> {
        if !self.healthy() {
            return Err(root::RootError::Io);
        }
        let mut pagers = self.pagers.borrow_mut();
        pagers.retain(PagerSession::live);
        if pagers.len() >= root_stream::PAGER_LIMIT {
            return Err(root::RootError::Io);
        }
        let (pager, events) =
            PagerSession::new(self.scope, &mut self.fs.borrow_mut(), self.region, request)
                .inspect_err(|error| axon_rt::println!("vfsd: pager create failed: {error:?}"))
                .map_err(|error| {
                    if error == Status::INVALID_ARGS {
                        root::RootError::InvalidRange
                    } else {
                        root::RootError::Io
                    }
                })?;
        let view = pager
            .view()
            .inspect_err(|error| axon_rt::println!("vfsd: pager view failed: {error:?}"))
            .map_err(|_| root::RootError::Io)?;
        let cache = pager
            .view()
            .inspect_err(|error| axon_rt::println!("vfsd: pager cache failed: {error:?}"))
            .map_err(|_| root::RootError::Io)?;
        pagers.push(pager);
        if let Some(driver) = self.driver.take() {
            driver.wake();
        }
        Ok(vec![view, cache, events])
    }
}

const QUEUE_ENTRIES: u64 = 8;
const QUEUE_ENTRY: u64 = 64;
const BUFFER: u64 = 4096;

struct RootDisk {
    channel: MappedChannel,
    buffer: OwnedHandle,
    port: OwnedHandle,
    sectors: u64,
    failed: bool,
    failure: axon_plugin::FailureSignal,
}

impl RootDisk {
    fn read(&mut self, sector: u64, out: &mut [u8]) -> Result<(), Status> {
        let request = block::IoOp {
            operation: block::Operation::Read,
            lba: sector,
            len: out.len() as u32,
            buf_off: 0,
        };
        let mut scratch = [0; QUEUE_ENTRY as usize];
        self.channel
            .ring_buffer()?
            .push_message(&request, &mut scratch)?;
        let end = self.channel.end().as_handle();
        let port = self.port.as_handle();
        unsafe { axon_sys::port_bind(port, end, signals::READABLE | signals::PEER_CLOSED, 1, 0)? };
        self.channel.notify()?;
        let deadline = Instant(
            unsafe { axon_sys::clock_get()? }
                .0
                .saturating_add(2_000_000_000),
        );
        unsafe { axon_sys::port_wait(port, deadline)? };
        let bits = unsafe { axon_sys::chan_take(end)? };
        if bits & signals::READABLE == 0 {
            return Err(Status::PEER_CLOSED);
        }
        let done = self
            .channel
            .ring_buffer()?
            .pop_message::<block::IoDone>(&mut scratch)?;
        if done.transferred != request.len || done.error.is_some() {
            return Err(Status::BAD_STATE);
        }
        unsafe {
            axon_sys::vmo_read(
                self.buffer.as_handle(),
                0,
                out.as_mut_ptr() as u64,
                out.len() as u64,
            )
        }
    }
}

impl BlockDevice for RootDisk {
    fn sector_count(&self) -> u64 {
        self.sectors
    }

    fn read_sectors(&mut self, sector: u64, out: &mut [u8]) -> Result<(), BlockError> {
        if !out.len().is_multiple_of(SECTOR_SIZE) {
            return Err(BlockError::Unaligned);
        }
        if out.len() > BUFFER as usize
            || !axon_vfsd::valid_read(sector, out.len() as u32, 0, BUFFER, self.sectors)
        {
            return Err(BlockError::OutOfBounds);
        }
        if self.failed {
            return Err(BlockError::Io);
        }
        self.read(sector, out).map_err(|error| {
            axon_rt::println!("vfsd: root sector {sector} failed: {error:?}");
            self.failed = true;
            self.failure.fail();
            BlockError::Io
        })
    }
}

async fn mount_root(
    ctx: &Ctx,
    client: &block::BlockClient<axon_rt::axi::Slot>,
    sectors: u64,
) -> Result<(FilesystemProvider<RootDisk>, Handle), Error> {
    let scope = ctx.scope()?;
    let region = ctx.region()?;
    let vmo = unsafe {
        OwnedHandle::from_raw(axon_sys::vmo_create(scope, BUFFER).map_err(|_| Error::Busy)?)
    };
    let vmo_read = vmo.try_clone().map_err(|_| Error::Busy)?;
    let packet = client
        .open_queue_resources(Packet {
            body: block::OpenQueueRequest {
                buffer: HandleIndex(0),
            },
            handles: alloc::vec![vmo],
        })
        .await
        .map_err(|_| Error::InvalidConfig)?;
    let packet = Packet {
        body: packet.body.map_err(|_| Error::InvalidConfig)?,
        handles: packet.handles,
    };
    if packet.body != HandleIndex(0) || packet.handles.len() != 1 {
        return Err(Error::ProtocolMismatch);
    }
    let channel = packet.handles.into_iter().next().unwrap();
    let layout = axon_abi::channel::Layout::new(QUEUE_ENTRIES, QUEUE_ENTRY)
        .map_err(|_| Error::InvalidConfig)?;
    let channel = unsafe { MappedChannel::map(region, channel, layout, Side::B) }
        .map_err(|_| Error::InvalidConfig)?;
    let end = channel.end().as_handle();
    let disk = RootDisk {
        channel,
        buffer: vmo_read,
        port: unsafe {
            OwnedHandle::from_raw(axon_sys::port_create(scope, 1).map_err(|_| Error::Busy)?)
        },
        sectors,
        failed: false,
        failure: ctx.failure_signal(),
    };
    let mut fs = FilesystemProvider::mount_cached(disk, 4).map_err(|_| Error::InvalidConfig)?;
    if let FilesystemProvider::Ext4(root) = &mut fs {
        for name in [".", ".."] {
            let inode = root
                .lookup(ROOT_INODE, name)
                .map_err(|_| Error::InvalidConfig)?;
            if inode.number != ROOT_INODE {
                return Err(Error::InvalidConfig);
            }
        }
    }
    Ok((fs, end))
}

impl RootServer {
    fn read_path(&self, request: root::ReadRequest) -> root::ReadResponse {
        if !self.healthy() {
            return Err(root::RootError::Io);
        }
        if request.len > root_stream::MAX_RPC_READ
            || request.offset.checked_add(request.len.into()).is_none()
        {
            return Err(root::RootError::InvalidRange);
        }
        let mut bytes = alloc::vec![0; request.len as usize];
        let count = root_backend::read_path(
            &mut self.fs.borrow_mut(),
            &request.path,
            request.offset,
            &mut bytes,
        )?;
        bytes.truncate(count);
        Ok(Bytes(bytes))
    }

    fn list(&self, request: root::ReaddirRequest) -> root::ReaddirResponse {
        if !self.healthy() {
            return Err(root::RootError::Io);
        }
        root_backend::list(&mut self.fs.borrow_mut(), request)
    }
}

type Owned<T> = Packet<T, OwnedHandle>;

impl RootServer {
    fn volume_stats(&self) -> Result<axon_vfsd::ProviderStats, root::RootError> {
        use axon_vfsd::ReadOnlyFilesystem;
        if !self.healthy() {
            return Err(root::RootError::Io);
        }
        if let Some(stats) = self.stats.get() {
            return Ok(stats);
        }
        self.fs
            .borrow_mut()
            .statfs()
            .inspect(|stats| self.stats.set(Some(*stats)))
            .map_err(|_| root::RootError::Io)
    }
}

fn volume_error() -> volume::FsError {
    volume::FsError::Io {
        code: Status::BAD_STATE.as_raw().unsigned_abs() as u32,
    }
}

impl volume::FilesystemResourceServer<OwnedHandle> for RootServer {
    async fn mount(&self, request: Owned<volume::MountRequest>) -> Owned<volume::MountResponse> {
        let error = if !self.healthy() {
            volume_error()
        } else if !matches!(
            request.body.device.as_deref(),
            None | Some(axon_vfsd::mounts::ROOT_DEVICE)
        ) {
            volume::FsError::NotFound
        } else if !request.body.read_only {
            volume::FsError::PermissionDenied
        } else {
            return self.directory.export(volume::FsError::NoSpace);
        };
        Packet {
            body: Err(error),
            handles: Vec::new(),
        }
    }

    async fn statfs(&self, _: Owned<volume::StatfsRequest>) -> Owned<volume::StatfsResponse> {
        let body = self
            .volume_stats()
            .map(|stats| volume::FsStats {
                block_size: stats.block_size,
                blocks: stats.blocks,
                free_blocks: stats.free_blocks,
            })
            .map_err(|_| volume_error());
        Packet {
            body,
            handles: Vec::new(),
        }
    }

    async fn sync(&self, _: Owned<volume::SyncRequest>) -> Owned<volume::SyncResponse> {
        Packet {
            body: self.healthy().then_some(()).ok_or_else(volume_error),
            handles: Vec::new(),
        }
    }
}

fn denied<T>() -> Owned<Result<T, dir::FsError>> {
    Packet {
        body: Err(dir::FsError::PermissionDenied),
        handles: Vec::new(),
    }
}

impl dir::DirectoryResourceServer<OwnedHandle> for RootServer {
    async fn readdir(&self, request: Owned<dir::ReaddirRequest>) -> Owned<dir::ReaddirResponse> {
        let body = if self.healthy() {
            fs_directory::entries(&mut *self.fs.borrow_mut(), request.body)
        } else {
            Err(fs_directory::io(Status::BAD_STATE))
        };
        Packet {
            body,
            handles: Vec::new(),
        }
    }

    async fn lookup(&self, _: Owned<dir::LookupRequest>) -> Owned<dir::LookupResponse> {
        denied()
    }
    async fn create(&self, _: Owned<dir::CreateRequest>) -> Owned<dir::CreateResponse> {
        denied()
    }
    async fn unlink(&self, _: Owned<dir::UnlinkRequest>) -> Owned<dir::UnlinkResponse> {
        denied()
    }
    async fn rename(&self, _: Owned<dir::RenameRequest>) -> Owned<dir::RenameResponse> {
        denied()
    }
    async fn link(&self, _: Owned<dir::LinkRequest>) -> Owned<dir::LinkResponse> {
        denied()
    }
    async fn symlink(&self, _: Owned<dir::SymlinkRequest>) -> Owned<dir::SymlinkResponse> {
        denied()
    }
}

impl root::RootResourceServer<OwnedHandle> for RootServer {
    async fn statfs(&self, _: Owned<root::StatfsRequest>) -> Owned<root::StatfsResponse> {
        let body = self.volume_stats().map(|stats| root::RootStats {
            block_size: stats.block_size,
            blocks: stats.blocks,
            free_blocks: stats.free_blocks,
        });
        Packet {
            body,
            handles: Vec::new(),
        }
    }

    async fn read(&self, request: Owned<root::ReadRequest>) -> Owned<root::ReadResponse> {
        Packet {
            body: self.read_path(request.body),
            handles: Vec::new(),
        }
    }

    async fn readdir(&self, request: Owned<root::ReaddirRequest>) -> Owned<root::ReaddirResponse> {
        Packet {
            body: self.list(request.body),
            handles: Vec::new(),
        }
    }

    async fn open(&self, request: Owned<root::OpenRequest>) -> Owned<root::OpenResponse> {
        if !self.healthy() {
            return Packet {
                body: Err(root::RootError::Io),
                handles: Vec::new(),
            };
        }
        let mut handles = Vec::new();
        let body =
            root_backend::open(&mut self.fs.borrow_mut(), &request.body.path).and_then(|file| {
                handles.push(self.open_file(file).map_err(|_| root::RootError::Io)?);
                Ok(HandleIndex(0))
            });
        Packet { body, handles }
    }

    async fn open_pager(
        &self,
        request: Owned<root::OpenPagerRequest>,
    ) -> Owned<root::OpenPagerResponse> {
        match self.open_pager(&request.body) {
            Ok(handles) => Packet {
                body: Ok(root::PagerGrant {
                    view: HandleIndex(0),
                    cache: HandleIndex(1),
                    events: HandleIndex(2),
                }),
                handles,
            },
            Err(error) => Packet {
                body: Err(error),
                handles: Vec::new(),
            },
        }
    }
}

impl Plugin for Vfsd {
    type Config = ();

    async fn apply(ctx: &Ctx, _: ()) -> Result<(), Error> {
        let slot = ctx.remote_slot_clone("dev.blk.0")?;
        let client = block::BlockClient { slot };
        let id = client
            .get_id(block::GetIdRequest {})
            .await
            .map_err(|_| Error::InvalidConfig)?;
        let geometry = client
            .geometry(block::GeometryRequest {})
            .await
            .map_err(|_| Error::InvalidConfig)?;
        if geometry.block_size != SECTOR_SIZE as u32 || !geometry.read_only {
            return Err(Error::InvalidConfig);
        }
        let (fs, end) = mount_root(ctx, &client, geometry.block_count)
            .await
            .inspect_err(|error| axon_rt::println!("vfsd: root mount failed: {error:?}"))?;
        let server = Rc::new(RootServer {
            directory: Publication::new(ctx.scope()?, dir::PROTOCOL_ID)
                .map_err(|_| Error::AtCapacity)?,
            fs: Rc::new(RefCell::new(fs)),
            stats: Cell::new(None),
            failed: Rc::new(Cell::new(false)),
            scope: ctx.scope()?,
            region: ctx.region()?,
            reactor: ctx.reactor()?,
            streams: RefCell::new(Vec::new()),
            driver: RefCell::new(None),
            pagers: RefCell::new(Vec::new()),
        });
        let driver = server.clone();
        ctx.spawn(async move { driver.drive().await })?;
        let directory = server.clone();
        let failure = ctx.failure_signal();
        ctx.spawn(async move {
            if let Ok(endpoint) = axon_rt::executor::Endpoint::new(
                &directory.reactor,
                &directory.directory.endpoint,
                1,
            ) {
                let _ = endpoint
                    .serve_axi_resources(|request| {
                        dir::dispatch_resources(
                            directory.as_ref(),
                            request.header.protocol,
                            request.header.method,
                            Packet {
                                body: request.payload,
                                handles: request.handles,
                            },
                        )
                    })
                    .await;
            }
            directory.failed.set(true);
            failure.fail();
        })?;
        let ticker = server.clone();
        let reactor = ctx.reactor()?;
        let failure = ctx.failure_signal();
        ctx.spawn(async move {
            loop {
                let timer_failed = reactor.sleep(1_000_000).await.is_err();
                let closed = match unsafe { axon_sys::chan_take(end) } {
                    Ok(bits) => bits & signals::PEER_CLOSED != 0,
                    Err(error) => error != Status::SHOULD_WAIT,
                };
                if timer_failed || closed || !ticker.healthy() || failure.failed() {
                    ticker.failed.set(true);
                    failure.fail();
                    if let Some(driver) = ticker.driver.take() {
                        driver.wake();
                    }
                    break;
                }
                if let Some(driver) = ticker.driver.take() {
                    driver.wake();
                }
            }
        })?;
        let volume = server.clone();
        ctx.provide_remote_resources("vfs.volume", move |request| {
            let server = volume.clone();
            async move {
                volume::dispatch_resources(
                    server.as_ref(),
                    request.header.protocol,
                    request.header.method,
                    Packet {
                        body: request.payload,
                        handles: request.handles,
                    },
                )
                .await
            }
        })?;
        ctx.provide_remote_resources("vfs.root", move |request| {
            let server = server.clone();
            async move {
                root::dispatch_resources(
                    server.as_ref(),
                    request.header.protocol,
                    request.header.method,
                    Packet {
                        body: request.payload,
                        handles: request.handles,
                    },
                )
                .await
            }
        })?;
        let status = vfs::Status {
            device_id: id,
            block_size: geometry.block_size,
            block_count: geometry.block_count,
            read_only: geometry.read_only,
        };
        ctx.provide_remote("supervisor", move |request| {
            let status = status.clone();
            async move {
                if !request.handles.is_empty() {
                    return Err(Status::PROTOCOL_MISMATCH);
                }
                vfs::dispatch(
                    &StatusServer { status },
                    request.header.protocol,
                    request.header.method,
                    &request.payload,
                )
                .await
                .map_err(|_| Status::PROTOCOL_MISMATCH)
            }
        })
    }
}

struct StatusServer {
    status: vfs::Status,
}

impl vfs::SupervisorServer for StatusServer {
    async fn status(&self, _: vfs::StatusRequest) -> vfs::StatusResponse {
        self.status.clone()
    }
}

axon_plugin::main!(Vfsd);
