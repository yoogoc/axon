package axon.vfs @1;

struct Status { device_id: string, block_size: u32, block_count: u64, read_only: bool }

protocol Supervisor {
    @effect(read) @idempotent status() -> Status;
}

enum RootError { NotFound, NotDirectory, NotFile, InvalidPath, InvalidRange, Io }
struct Entry { name: string, inode: u32, next_cookie: u64 }
struct Range { offset: u64, len: u32 }
struct Chunk { data: Result<bytes, RootError> }
struct RootStats { block_size: u32, blocks: u64, free_blocks: u64 }
struct PageEvent { offset: u64 }
struct PagerGrant { view: handle<Vmo>, cache: handle<Vmo>, events: channel<PageEvent, PageEvent> }

protocol Root {
    @effect(read) @idempotent read(path: string, offset: u64, len: u32) -> Result<bytes, RootError>;
    @effect(read) @idempotent readdir(path: string, cookie: u64, limit: u32) -> Result<vec<Entry>, RootError>;
    @effect(read) open(path: string) -> Result<channel<Range, Chunk>, RootError>;
    @effect(read) open_pager(path: string, offset: u64, length: u64) -> Result<PagerGrant, RootError>;
    @effect(read) @idempotent statfs() -> Result<RootStats, RootError>;
}
