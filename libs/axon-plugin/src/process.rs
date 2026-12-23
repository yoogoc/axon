//! The private bootstrap endpoint carries a heap budget, the process's own
//! VMAR and a separate Instance endpoint. No parent Scope crosses the boundary.
use crate::{
    Ctx, Plugin,
    lifecycle::{Instance, State, wire::PROTOCOL_ID},
};
use alloc::{string::String, vec::Vec};
use axon_abi::{Handle, Instant, MsgHeader, Status, ipc::MAX_FRAME};
use axon_axi::Message;
use axon_rt::{executor::Runtime, ipc};
use axon_sys::OwnedHandle;

#[doc(hidden)]
pub use axon_rt::heap::Heap;

pub type Imports = &'static [(&'static str, &'static str, bool)];

pub(super) struct Import {
    pub(super) key: crate::ServiceKey<'static>,
    slot: axon_rt::axi::Slot,
}

impl Ctx {
    pub fn remote_slot(&self, key: &str) -> Result<&axon_rt::axi::Slot, crate::Error> {
        let service = self.get(key)?;
        self.imports
            .iter()
            .find(|grant| grant.key == service)
            .map(|grant| &grant.slot)
            .ok_or(crate::Error::NotFound)
    }
}

pub fn protocol_id(protocol: &str) -> Result<u64, Status> {
    let (path, version) = protocol.rsplit_once('@').ok_or(Status::INVALID_ARGS)?;
    let (package, interface) = path.rsplit_once('.').ok_or(Status::INVALID_ARGS)?;
    let version = version
        .parse::<core::num::NonZeroU16>()
        .map_err(|_| Status::INVALID_ARGS)?;
    if package.is_empty() || interface.is_empty() {
        return Err(Status::INVALID_ARGS);
    }
    Ok(axon_axi::protocol_id(package, interface, version.get()))
}

fn match_imports(declared: Imports, keys: &[String]) -> Result<Vec<(&'static str, u64)>, Status> {
    let mut remaining = keys.iter().peekable();
    let mut bindings = Vec::new();
    for &(key, protocol, optional) in declared {
        if remaining.next_if(|name| name.as_str() == key).is_some() {
            bindings.push((key, protocol_id(protocol)?));
        } else if !optional {
            return Err(Status::NOT_FOUND);
        }
    }
    if remaining.next().is_some() {
        return Err(Status::ACCESS_DENIED);
    }
    Ok(bindings)
}

fn bootstrap_header() -> MsgHeader {
    MsgHeader {
        protocol: PROTOCOL_ID as u32,
        method: u16::MAX,
        len: 8,
        ..Default::default()
    }
}

/// Complete the startup handshake before publishing the provider Slot.
pub fn bootstrap(
    endpoint: &OwnedHandle,
    budget: OwnedHandle,
    region: OwnedHandle,
    service: OwnedHandle,
    imports: Vec<(String, OwnedHandle)>,
    deadline: Instant,
) -> Result<(), Status> {
    let (keys, slots): (Vec<_>, Vec<_>) = imports.into_iter().unzip();
    let mut payload = PROTOCOL_ID.to_le_bytes().to_vec();
    if !keys.is_empty() {
        payload.extend(keys.encode().map_err(|_| Status::INVALID_ARGS)?);
    }
    let header = MsgHeader {
        len: payload.len().try_into().map_err(|_| Status::NO_RESOURCES)?,
        ..bootstrap_header()
    };
    let mut buffer = [0; MAX_FRAME];
    let response = ipc::call_with_handles(
        endpoint.as_handle(),
        header,
        &payload,
        [budget, region, service].into_iter().chain(slots),
        &mut buffer,
        deadline,
    )?;
    if response.header != bootstrap_header() || response.payload != PROTOCOL_ID.to_le_bytes() {
        return Err(Status::PROTOCOL_MISMATCH);
    }
    Ok(())
}

/// # Safety
/// Called once on a fresh process's initial thread, with the trusted launcher
/// as the only sender. The launcher must transfer this process's own root VMAR
/// and a private heap Scope retained until the process is terminated.
#[doc(hidden)]
pub unsafe fn enter<P: Plugin, S: State + Default>(
    id: u64,
    raw: u64,
    heap: &'static Heap,
    imports: Imports,
) -> Result<(), Status> {
    if id != PROTOCOL_ID {
        return Err(Status::PROTOCOL_MISMATCH);
    }
    // SAFETY: proc_start moved this exclusive bootstrap entry into our table.
    let endpoint = unsafe {
        OwnedHandle::from_raw(Handle::from_raw(
            raw.try_into().map_err(|_| Status::BAD_HANDLE)?,
        ))
    };
    let mut buffer = [0; MAX_FRAME];
    let mut request = ipc::reply_recv(endpoint.as_handle(), None, &mut buffer, Instant(u64::MAX))?;
    let expected = MsgHeader {
        flags: MsgHeader::HAS_HANDLES,
        handles: request.header.handles,
        len: request.header.len,
        ..bootstrap_header()
    };
    if request.header != expected || !request.payload.starts_with(&PROTOCOL_ID.to_le_bytes()) {
        return Err(Status::PROTOCOL_MISMATCH);
    }
    let scope = request.take_handle().ok_or(Status::BAD_HANDLE)?.into_raw();
    let region = request.take_handle().ok_or(Status::BAD_HANDLE)?.into_raw();
    let service = request.take_handle().ok_or(Status::BAD_HANDLE)?;
    // SAFETY: both entries belong to the process for the lifetime of the heap.
    unsafe { heap.init(scope, region)? };
    let keys = match &request.payload[8..] {
        [] => Vec::new(),
        bytes => Vec::<String>::decode(bytes).map_err(|_| Status::INVALID_ARGS)?,
    };
    if keys.len() + 3 != request.header.handles as usize {
        return Err(Status::INVALID_ARGS);
    }
    let mut runtime = Runtime::new(scope)?;
    let mut ctx = Ctx::new(&[]);
    for (key, protocol) in match_imports(imports, &keys)? {
        let slot = request.take_handle().ok_or(Status::BAD_HANDLE)?;
        if axon_rt::axi::protocol_id(&slot)? != protocol {
            return Err(Status::PROTOCOL_MISMATCH);
        }
        ctx.imports.push(Import {
            key: crate::ServiceKey::new(key),
            slot: axon_rt::axi::Slot::new(runtime.reactor(), slot),
        });
    }
    drop(request);
    let instance = Instance::<P, S>::new(ctx, S::default(), runtime.reactor());
    // Keep bootstrap separate: even an immediate call from another CPU
    // after ACK cannot be consumed by the trailing nonblocking receive.
    if ipc::reply_recv(
        endpoint.as_handle(),
        Some((bootstrap_header(), &PROTOCOL_ID.to_le_bytes())),
        &mut buffer,
        Instant(0),
    )
    .err()
        != Some(Status::TIMED_OUT)
    {
        return Err(Status::BAD_STATE);
    }
    drop(endpoint);
    runtime.block_on(instance.serve(&service))?
}

/// Declare a freestanding plugin executable, optionally with default-constructed
/// state hooks. Startup failures and panics reach the supervisor's exception Port.
#[macro_export]
macro_rules! main {
    ($plugin:ty) => {
        $crate::main!($plugin, ());
    };
    ($plugin:ty, $state:ty) => {
        #[global_allocator]
        static HEAP: $crate::process::Heap = $crate::process::Heap::new();
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn _start(protocol: u64, handle: u64) -> ! {
            // SAFETY: this is the process's sole entry point, invoked by proc_start.
            let _ = unsafe {
                $crate::process::enter::<$plugin, $state>(
                    protocol,
                    handle,
                    &HEAP,
                    <$plugin>::IMPORTS,
                )
            };
            core::panic!("Instance endpoint stopped")
        }
        #[panic_handler]
        fn panic(_: &core::panic::PanicInfo) -> ! {
            // SAFETY: terminate this process by reporting an exception to its supervisor.
            unsafe { core::arch::asm!("brk #3", options(noreturn)) }
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bootstrap_only_accepts_declared_ordered_grants() {
        let declarations: Imports = &[
            ("fs", "axon.fs.Filesystem@1", false),
            ("net", "axon.net.Interface@1", true),
        ];
        let fs = String::from("fs");
        let net = String::from("net");
        assert_eq!(match_imports(declarations, &[]), Err(Status::NOT_FOUND));
        assert_eq!(
            match_imports(declarations, core::slice::from_ref(&fs)).unwrap(),
            [("fs", axon_axi::protocol_id("axon.fs", "Filesystem", 1))]
        );
        assert!(match_imports(declarations, &[fs.clone(), net.clone()]).is_ok());
        assert!(match_imports(declarations, &[net, fs.clone()]).is_err());
        assert!(match_imports(declarations, &[fs.clone(), fs.clone()]).is_err());
        assert!(match_imports(declarations, &[fs, "unknown".into()]).is_err());
    }
}
