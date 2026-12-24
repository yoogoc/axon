//! Shared payload types for local handlers and AXI Subscriber callbacks.
use crate::{TypedEvent, local::names};
use axon_axi::{Message, dynamic::Error, message::WireResult};

include!(concat!(env!("OUT_DIR"), "/system.rs"));

macro_rules! notifications {
    ($($ty:ident => $name:ident),+ $(,)?) => {
        $(impl TypedEvent for $ty {
            const NAME: &'static str = names::$name;
            type Output = ();
        })+

        pub const NAMES: &[&str] = &[$(names::$name),+];

        /// An event name selects one specific wire type. No additional tag is transmitted.
        #[derive(Clone, Debug, PartialEq)]
        pub enum Notification {
            $($ty($ty)),+
        }
        impl Notification {
            pub fn name(&self) -> &'static str {
                match self { $(Self::$ty(_) => $ty::NAME),+ }
            }

            pub fn encode(&self) -> WireResult<alloc::vec::Vec<u8>> {
                match self { $(Self::$ty(body) => body.encode_with_handles(0)),+ }
            }

            pub fn decode(name: &str, payload: &[u8]) -> WireResult<Self> {
                match name {
                    $($ty::NAME => $ty::decode_with_handles(payload, 0).map(Self::$ty),)+
                    _ => Err(Error::UnknownType),
                }
            }
        }
    };
}

notifications! {
    ServiceAdded => SERVICE_ADDED,
    ServiceRemoved => SERVICE_REMOVED,
    ServiceRebound => SERVICE_REBOUND,
    StateChanged => INSTANCE_STATE,
    PatchApplied => PATCH_APPLIED,
    FsMounted => FS_MOUNTED,
    LinkUp => NET_LINK_UP,
    LinkDown => NET_LINK_DOWN,
    DeviceAdded => DEVICE_ADDED,
    DeviceRemoved => DEVICE_REMOVED,
}
