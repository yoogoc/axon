package axon.events @1;

import axon.realm @1;

// System notifications: Event.payload holds exactly one AXI body, not JSON.
struct ServiceAdded { key: string, instance: u64, generation: u64 }
struct ServiceRemoved { key: string, instance: u64, generation: u64 }
struct ServiceRebound { key: string, instance: u64, generation: u64 }
struct StateChanged { instance: axon.realm.Instance, generation: u64 }
struct PatchApplied { patch_id: u64 }
struct FsMounted { path: string, device: string, filesystem: string, read_only: bool }
struct LinkUp { iface: string }
struct LinkDown { iface: string }
struct DeviceAdded { path: string, compatible: string, irq: option<u32> }
struct DeviceRemoved { path: string, compatible: string, irq: option<u32> }

enum Dispatch { Emit, Waterfall, Parallel, Serial, Bail }
struct Event { name: string, realm: u64, payload: bytes, durable: bool }
enum BusError { UnknownEvent, PermissionDenied, Disconnected }

protocol Subscriber {
    @effect(write) on_event(event: Event) -> Result<option<bytes>, BusError>;
}

protocol Bus {
    @effect(write) subscribe(name: string, target: slot<Subscriber>) -> Result<u64, BusError>;
    @effect(write) unsubscribe(subscription: u64) -> Result<(), BusError>;
    @effect(write) publish(event: Event, mode: Dispatch) -> Result<vec<bytes>, BusError>;
}
