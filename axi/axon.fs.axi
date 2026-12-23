package axon.fs @1;

enum FsError { NotFound, AlreadyExists, PermissionDenied, NotDirectory, NoSpace, Io(code: u32) }
enum NodeKind { File, Directory, Symlink }
struct Attributes { inode: u64, kind: NodeKind, size: u64, mode: u32, modified_ns: u64 }
struct AttributeUpdate { size: option<u64>, mode: option<u32>, modified_ns: option<u64> }
struct DirectoryEntry { name: string, inode: u64, kind: NodeKind, next_cookie: u64 }
struct FsStats { block_size: u32, blocks: u64, free_blocks: u64 }
struct MountSpec { path: string, fs: string, dev: option<string>, read_only: bool }
struct MountConfig { mounts: vec<MountSpec> }
enum StreamMode { Read, Write, ReadWrite }
struct IoOp { op: StreamMode, offset: u64, length: u32, buffer_offset: u32 }
struct IoDone { transferred: u32, error: option<FsError> }
resource Stream: channel<IoOp, IoDone>;

protocol Node {
    @effect(read) @idempotent read(offset: u64, len: u32) -> Result<bytes, FsError>;
    @effect(write) write(offset: u64, data: bytes) -> Result<u32, FsError>;
    @effect(read) @idempotent getattr() -> Result<Attributes, FsError>;
    @effect(write) setattr(update: AttributeUpdate) -> Result<(), FsError>;
    @effect(write) open_stream(mode: StreamMode) -> Result<Stream, FsError>;
    @effect(read) mmap(offset: u64, length: u64, writable: bool) -> Result<handle<Vmo>, FsError>;
}

protocol Directory {
    @effect(read) @idempotent lookup(name: string) -> Result<slot<Node>, FsError>;
    @effect(read) readdir(cookie: u64, limit: u32) -> Result<vec<DirectoryEntry>, FsError>;
    @effect(write) create(name: string, kind: NodeKind, mode: u32) -> Result<slot<Node>, FsError>;
    @effect(destructive) @requires_approval unlink(name: string) -> Result<(), FsError>;
    @effect(write) rename(name: string, destination: slot<Directory>, new_name: string) -> Result<(), FsError>;
    @effect(write) link(name: string, target: slot<Node>) -> Result<(), FsError>;
    @effect(write) symlink(name: string, target: string) -> Result<(), FsError>;
}

protocol Filesystem {
    @effect(write) mount(device: option<string>, read_only: bool) -> Result<slot<Directory>, FsError>;
    @effect(read) @idempotent statfs() -> Result<FsStats, FsError>;
    @effect(write) sync() -> Result<(), FsError>;
}
