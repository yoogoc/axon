package axon.vfs @1;

struct Status { device_id: string, block_size: u32, block_count: u64, read_only: bool }

protocol Supervisor {
    @effect(read) @idempotent status() -> Status;
}
