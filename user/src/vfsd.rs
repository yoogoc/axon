#![no_std]
#![no_main]
extern crate alloc;

use alloc::{rc::Rc, vec::Vec};
use axon_abi::{Instant, Status, channel::Side, signals};
use axon_axi::{
    message::{Bytes, HandleIndex},
    rpc::Packet,
};
use axon_plugin::{Ctx, Error, Plugin};
use axon_rt::channel::MappedChannel;
use axon_sys::OwnedHandle;
use axon_vfsd::{
    BlockDevice, BlockError, Ext4Error, Ext4Fs, FilesystemProvider, ProviderError, ROOT_INODE,
    ReadOnlyFilesystem, SECTOR_SIZE,
};
use core::{
    cell::{Cell, RefCell},
    ops::ControlFlow,
};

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

#[axon_plugin::plugin(
    name = "vfsd",
    manifest = "vfsd/plugin.toml",
    inject = ["dev.blk.0"],
    provide = ["supervisor", "vfs.root"]
)]
struct Vfsd;

type Mount = Rc<RefCell<FilesystemProvider<RootDisk>>>;
type Stream = Pin<Box<dyn Future<Output = Result<(), Status>>>>;

struct RootServer {
    fs: Mount,
    failed: Rc<Cell<bool>>,
    scope: Handle,
    region: Handle,
    reactor: Reactor,
    streams: RefCell<Vec<Stream>>,
    driver: RefCell<Option<Waker>>,
}

async fn serve_file(
    fs: Mount,
    failed: Rc<Cell<bool>>,
    inode: u32,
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
                    fs.borrow_mut()
                        .read_at(inode, range.offset, &mut bytes)
                        .map(|count| {
                            bytes.truncate(count);
                            Bytes(bytes)
                        })
                        .map_err(root_error)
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
                return Poll::Ready(());
            }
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

    fn open_file(&self, inode: u32) -> Result<OwnedHandle, Status> {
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
            inode,
            channel,
            self.reactor.clone(),
            owner,
        )));
        if let Some(driver) = self.driver.take() {
            driver.wake();
        }
        Ok(grant)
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
    failure: Rc<Cell<bool>>,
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
            self.failure.set(true);
            BlockError::Io
        })
    }
}

async fn mount_root(
    ctx: &Ctx,
    client: &block::BlockClient<axon_rt::axi::Slot>,
    sectors: u64,
) -> Result<(FilesystemProvider<RootDisk>, Rc<Cell<bool>>), Error> {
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
    let failure = Rc::new(Cell::new(false));
    let disk = RootDisk {
        channel,
        buffer: vmo_read,
        port: unsafe {
            OwnedHandle::from_raw(axon_sys::port_create(scope, 1).map_err(|_| Error::Busy)?)
        },
        sectors,
        failed: false,
        failure: failure.clone(),
    };
    let fs = FilesystemProvider::mount(disk).map_err(|_| Error::InvalidConfig)?;
    Ok((fs, failure))
}

fn root_error(error: ProviderError) -> root::RootError {
    match error {
        ProviderError::Ext4(Ext4Error::NotFound)
        | ProviderError::Fat16(axon_vfsd::Fat16Error::NotFound) => root::RootError::NotFound,
        ProviderError::Ext4(Ext4Error::NotDirectory)
        | ProviderError::Fat16(axon_vfsd::Fat16Error::NotFile) => root::RootError::NotDirectory,
        ProviderError::Ext4(Ext4Error::NotFile) => root::RootError::NotFile,
        ProviderError::Ext4(Ext4Error::InvalidPath | Ext4Error::TooManySymlinks)
        | ProviderError::Fat16(axon_vfsd::Fat16Error::Invalid) => root::RootError::InvalidPath,
        _ => root::RootError::Io,
    }
}

impl RootServer {
    fn read_path(&self, request: root::ReadRequest) -> root::ReadResponse {
        if !self.healthy() {
            return Err(root::RootError::Io);
        }
        if request.len > 3072 || request.offset.checked_add(request.len.into()).is_none() {
            return Err(root::RootError::InvalidRange);
        }
        let mut bytes = alloc::vec![0; request.len as usize];
        let count = self
            .fs
            .borrow_mut()
            .read_file(request.path, request.offset, &mut bytes)
            .map_err(root_error)?;
        bytes.truncate(count);
        Ok(Bytes(bytes))
    }

    fn list(&self, request: root::ReaddirRequest) -> root::ReaddirResponse {
        if !self.healthy() {
            return Err(root::RootError::Io);
        }
        if !(1..=12).contains(&request.limit) {
            return Err(root::RootError::InvalidRange);
        }
        let mut fs = self.fs.borrow_mut();
        if matches!(&*fs, FilesystemProvider::Fat16(_)) {
            let entries = fs.read_dir(request.path).map_err(root_error)?;
            return Ok(entries
                .into_iter()
                .take(request.limit as usize)
                .enumerate()
                .map(|(index, entry)| root::Entry {
                    name: entry.name.into(),
                    inode: index as u32 + 1,
                    next_cookie: index as u64 + 1,
                })
                .collect());
        }
        let FilesystemProvider::Ext4(ext4) = &mut *fs else {
            unreachable!()
        };
        let directory = ext4
            .resolve_path(request.path)
            .map_err(|error| root_error(ProviderError::Ext4(error)))?;
        let mut entries = Vec::new();
        let stop = fs
            .read_dir_from(directory.number, request.cookie, |entry, next_cookie| {
                let Ok(name) = core::str::from_utf8(entry.name) else {
                    return ControlFlow::Break(Err(root::RootError::InvalidPath));
                };
                entries.push(root::Entry {
                    name: name.into(),
                    inode: entry.inode,
                    next_cookie,
                });
                if entries.len() == request.limit as usize {
                    ControlFlow::Break(Ok(()))
                } else {
                    ControlFlow::Continue(())
                }
            })
            .map_err(root_error)?;
        if let Some(result) = stop {
            result?;
        }
        Ok(entries)
    }
}

type Owned<T> = Packet<T, OwnedHandle>;

impl root::RootResourceServer<OwnedHandle> for RootServer {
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
        let body = match &mut *self.fs.borrow_mut() {
            FilesystemProvider::Fat16(_) => Err(root::RootError::NotFile),
            FilesystemProvider::Ext4(fs) => fs
                .resolve_path(request.body.path)
                .map_err(|error| root_error(ProviderError::Ext4(error)))
                .and_then(|inode| {
                    if !inode.is_file() {
                        return Err(root::RootError::NotFile);
                    }
                    handles.push(
                        self.open_file(inode.number)
                            .map_err(|_| root::RootError::Io)?,
                    );
                    Ok(HandleIndex(0))
                }),
        };
        Packet { body, handles }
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
        let (fs, failed) = mount_root(ctx, &client, geometry.block_count)
            .await
            .inspect_err(|error| axon_rt::println!("vfsd: root mount failed: {error:?}"))?;
        let server = Rc::new(RootServer {
            fs: Rc::new(RefCell::new(fs)),
            failed,
            scope: ctx.scope()?,
            region: ctx.region()?,
            reactor: ctx.reactor()?,
            streams: RefCell::new(Vec::new()),
            driver: RefCell::new(None),
        });
        let driver = server.clone();
        ctx.spawn(async move { driver.drive().await })?;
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
