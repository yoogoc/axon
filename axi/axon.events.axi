package axon.events @1;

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
