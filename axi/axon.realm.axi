package axon.realm @1;

enum InstanceState { Pending, Loading, Active, Disposing, Disposed, Failed }
enum RestartPolicy { Never, OnFailure, Always }
enum RealmError { NotFound, AlreadyExists, DependencyCycle, InvalidPatch, PermissionDenied, Busy }
struct Service { key: string, protocol: string }
struct Dependency { service: Service, optional: bool }
struct Manifest {
    name: string, plugin: string, provides: vec<Service>, injects: vec<Dependency>,
    restart: RestartPolicy, config: bytes, intercepts: vec<Service>, resources: vec<string>
}
struct Instance { id: u64, name: string, state: InstanceState }
struct Realm { id: u64, parent: option<u64>, name: string, instances: vec<Instance> }
enum Operation {
    Add(manifest: Manifest), Remove(instance: u64), Replace(instance: u64, manifest: Manifest),
    Set(instance: u64, config: bytes), Intercept(key: string, instance: u64),
    Unintercept(key: string, instance: u64)
}
struct Patch { layer: string, operations: vec<Operation> }

protocol Manager {
    @effect(read) @idempotent list(parent: u64) -> Result<vec<Realm>, RealmError>;
    @effect(read) @idempotent describe(realm: u64) -> Result<Realm, RealmError>;
    @effect(write) @requires_approval apply_patch(realm: u64, patch: Patch) -> Result<u64, RealmError>;
    @effect(write) @requires_approval revert_patch(realm: u64, patch_id: u64) -> Result<(), RealmError>;
    @effect(write) create_child_realm(parent: u64, name: string) -> Result<u64, RealmError>;
    @effect(destructive) @requires_approval dispose_realm(realm: u64) -> Result<(), RealmError>;
}
