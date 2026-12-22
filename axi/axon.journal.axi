package axon.journal @1;

enum EventKind { PatchApplied, PatchReverted, InstanceState, DurableEvent, Log }
struct Entry { seq: u64, time: u64, realm: u64, scope: u64, kind: EventKind, payload: bytes }
struct Filter { realm: option<u64>, scope: option<u64>, kind: option<EventKind> }
struct Range { first_seq: u64, limit: u32 }
enum JournalError { PermissionDenied, OutOfRange, Io }

protocol Journal {
    @effect(write) append(entry: Entry) -> Result<u64, JournalError>;
    @effect(read) query(filter: Filter, range: Range) -> Result<vec<Entry>, JournalError>;
    @effect(read) tail(follow: bool) -> Result<channel<Range, Entry>, JournalError>;
}
