package axon.sysgraph @1;

import axon.realm @1;

struct Binding { key: string, provider: u64, interceptors: vec<u64> }
struct Scope { id: u64, memory_limit: u64, handle_limit: u32, dma: bool }
struct Snapshot { realm: axon.realm.Realm, bindings: vec<Binding>, scopes: vec<Scope> }

protocol Graph {
    @effect(read) @idempotent snapshot(root: u64) -> vec<Snapshot>;
    @effect(read) @idempotent describe_slot(realm: u64, key: string) -> option<Binding>;
}
