package axon.dev @1;

enum DeviceError { NotFound, NotReady, OutOfRange, Io(code: u32) }
struct Device { path: string, compatible: string, driver_instance: option<u64> }
struct Geometry { block_size: u32, block_count: u64, read_only: bool }
enum Operation { Read, Write, Flush }
struct IoOp { operation: Operation, lba: u64, len: u32, buf_off: u32 }
struct IoDone { transferred: u32, error: option<DeviceError> }
struct Frame { offset: u32, length: u32 }
struct Queues { rx: channel<Frame, IoDone>, tx: channel<Frame, IoDone> }

protocol Manager {
    @effect(read) @idempotent list() -> vec<Device>;
    @effect(read) @idempotent describe(path: string) -> Result<Device, DeviceError>;
}

protocol Block {
    @effect(read) @idempotent get_id() -> string;
    @effect(read) @idempotent geometry() -> Geometry;
    @effect(write) open_queue(buffer: handle<Vmo>) -> Result<channel<IoOp, IoDone>, DeviceError>;
}

protocol NetDevice {
    @effect(read) @idempotent mac() -> [u8; 6];
    @effect(read) @idempotent link_up() -> bool;
    @effect(write) open_queues(buffer: handle<Vmo>) -> Result<Queues, DeviceError>;
}

protocol Console {
    @effect(read) read(limit: u32) -> Result<bytes, DeviceError>;
    @effect(write) write(data: bytes) -> Result<u32, DeviceError>;
}

protocol Entropy {
    @effect(read) read(len: u32) -> Result<bytes, DeviceError>;
}
