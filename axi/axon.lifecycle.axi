package axon.lifecycle @1;

enum LifecycleError { InvalidConfig, InvalidState, Timeout, Unsupported }
enum Health { Starting, Healthy, Degraded(reason: string), Failed(reason: string) }
struct Handoff { version: u32, state: bytes, handles: vec<handle<Vmo>> }

protocol Instance {
    @effect(write) apply(config: bytes) -> Result<(), LifecycleError>;
    @effect(destructive) dispose(deadline_ns: u64) -> Result<(), LifecycleError>;
    @effect(read) export_state() -> Result<Handoff, LifecycleError>;
    @effect(write) import_state(snapshot: Handoff) -> Result<(), LifecycleError>;
    @effect(read) @idempotent health() -> Health;
    @effect(write) reconfigure(config: bytes) -> Result<(), LifecycleError>;
}
