//! AXI interface to the live Realm tree.

pub mod wire {
    include!(concat!(env!("OUT_DIR"), "/Manager.rs"));
}
