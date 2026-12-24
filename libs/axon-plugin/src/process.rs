//! The private bootstrap endpoint carries a heap budget, the process's own
//! VMAR and a separate Instance endpoint. No parent Scope crosses the boundary.
use crate::{
    Ctx, Plugin,
    lifecycle::{Instance, State, wire::PROTOCOL_ID},
};
use alloc::{rc::Rc, string::String, vec::Vec};
use axon_abi::{Handle, Instant, MsgHeader, Status, ipc::MAX_FRAME};
use axon_axi::Message;
use axon_rt::{executor::Runtime, ipc};
use axon_sys::OwnedHandle;

#[doc(hidden)]
pub use axon_rt::heap::Heap;

pub type Imports = &'static [(&'static str, &'static str, bool)];
pub type Exports = &'static [(&'static str, &'static str)];

pub(super) struct Provider {
    key: &'static str,
    endpoint: core::cell::RefCell<Option<Rc<OwnedHandle>>>,
    reactor: axon_rt::executor::Reactor,
}

pub(super) struct Import {
    pub(super) key: crate::ServiceKey<'static>,
    slot: axon_rt::axi::Slot,
}

impl Ctx {
    pub fn reactor(&self) -> Result<axon_rt::executor::Reactor, crate::Error> {
        if self.is_disposed() {
            return Err(crate::Error::Disposed);
        }
        self.reactor.clone().ok_or(crate::Error::NotFound)
    }

    pub fn provide_remote<F>(
        &self,
        key: &str,
        handler: impl FnMut(axon_rt::executor::Request) -> F + 'static,
    ) -> Result<(), crate::Error>
    where
        F: core::future::Future<Output = Result<Vec<u8>, Status>> + 'static,
    {
        self.register_provider(key, move |reactor, handle| async move {
            let endpoint =
                axon_rt::executor::Endpoint::new(&reactor, &handle, 1).expect("provider endpoint");
            endpoint.serve(handler).await.expect("provider stopped");
        })
    }

    pub fn provide_remote_resources<F>(
        &self,
        key: &str,
        handler: impl FnMut(axon_rt::executor::Request) -> F + 'static,
    ) -> Result<(), crate::Error>
    where
        F: core::future::Future<
                Output = axon_axi::message::WireResult<axon_axi::rpc::Packet<Vec<u8>, OwnedHandle>>,
            > + 'static,
    {
        self.register_provider(key, move |reactor, handle| async move {
            let endpoint =
                axon_rt::executor::Endpoint::new(&reactor, &handle, 1).expect("provider endpoint");
            endpoint
                .serve_axi_resources(handler)
                .await
                .expect("provider stopped");
        })
    }

    fn register_provider<F: core::future::Future<Output = ()> + 'static>(
        &self,
        key: &str,
        serve: impl FnOnce(axon_rt::executor::Reactor, Rc<OwnedHandle>) -> F,
    ) -> Result<(), crate::Error> {
        if self.is_disposed() {
            return Err(crate::Error::Disposed);
        }
        let provider = self
            .providers
            .iter()
            .find(|item| item.key == key)
            .ok_or(crate::Error::NotFound)?;
        let handle = provider
            .endpoint
            .borrow()
            .clone()
            .ok_or(crate::Error::AlreadyRegistered)?;
        self.spawn(serve(provider.reactor.clone(), handle))?;
        provider.endpoint.take();
        Ok(())
    }

    pub(super) fn providers_ready(&self) -> bool {
        self.providers
            .iter()
            .all(|provider| provider.endpoint.borrow().is_none())
    }

    pub fn remote_slot(&self, key: &str) -> Result<&axon_rt::axi::Slot, crate::Error> {
        let service = self.get(key)?;
        self.imports
            .iter()
            .find(|grant| grant.key == service)
            .map(|grant| &grant.slot)
            .ok_or(crate::Error::NotFound)
    }

    pub fn remote_slot_clone(&self, key: &str) -> Result<axon_rt::axi::Slot, crate::Error> {
        self.remote_slot(key)?
            .try_clone()
            .map_err(|_| crate::Error::Busy)
    }
}

pub fn protocol_id(protocol: &str) -> Result<u64, Status> {
    axon_axi::protocol_id_from_name(protocol).ok_or(Status::INVALID_ARGS)
}

fn match_imports(declared: Imports, keys: &[String]) -> Result<Vec<(&'static str, u64)>, Status> {
    let protocols = declared
        .iter()
        .map(|&(_, protocol, _)| protocol_id(protocol))
        .collect::<Result<Vec<_>, _>>()?;
    let mut remaining = keys.iter().peekable();
    let mut bindings = Vec::new();
    for (&(key, _, optional), &protocol) in declared.iter().zip(protocols.iter()) {
        if remaining.next_if(|name| name.as_str() == key).is_some() {
            bindings.push((key, protocol));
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
#[allow(clippy::too_many_arguments)]
pub fn bootstrap(
    endpoint: &OwnedHandle,
    budget: OwnedHandle,
    region: OwnedHandle,
    service: OwnedHandle,
    imports: Vec<(String, OwnedHandle)>,
    exports: Vec<(String, OwnedHandle)>,
    resources: Vec<OwnedHandle>,
    deadline: Instant,
) -> Result<(), Status> {
    let (keys, slots): (Vec<_>, Vec<_>) = imports.into_iter().chain(exports).unzip();
    let mut payload = PROTOCOL_ID.to_le_bytes().to_vec();
    payload.extend((resources.len() as u64).to_le_bytes());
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
        [budget, region, service]
            .into_iter()
            .chain(resources)
            .chain(slots),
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
    exports: Exports,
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
    if request.payload.len() < 16 {
        return Err(Status::INVALID_ARGS);
    }
    let resource_count = u64::from_le_bytes(request.payload[8..16].try_into().unwrap()) as usize;
    let keys = match &request.payload[16..] {
        [] => Vec::new(),
        bytes => Vec::<String>::decode(bytes).map_err(|_| Status::INVALID_ARGS)?,
    };
    if keys.len() + 3 + resource_count != request.header.handles as usize
        || keys.len() < exports.len()
    {
        return Err(Status::INVALID_ARGS);
    }
    let mut runtime = Runtime::new(scope)?;
    let mut ctx = Ctx::new(&[]);
    ctx.scope = Some(scope);
    ctx.region = Some(region);
    ctx.reactor = Some(runtime.reactor());
    for _ in 0..resource_count {
        ctx.resources
            .push(request.take_handle().ok_or(Status::BAD_HANDLE)?);
    }
    let (import_keys, export_keys) = keys.split_at(keys.len() - exports.len());
    for (key, protocol) in match_imports(imports, import_keys)? {
        let slot = request.take_handle().ok_or(Status::BAD_HANDLE)?;
        if axon_rt::axi::protocol_id(&slot)? != protocol {
            return Err(Status::PROTOCOL_MISMATCH);
        }
        ctx.imports.push(Import {
            key: crate::ServiceKey::new(key),
            slot: axon_rt::axi::Slot::new(runtime.reactor(), slot),
        });
    }
    for (&(key, protocol), binding) in exports.iter().zip(export_keys) {
        if binding != &alloc::format!("{key}:{protocol}") {
            return Err(Status::PROTOCOL_MISMATCH);
        }
        ctx.providers.push(Provider {
            key,
            endpoint: core::cell::RefCell::new(Some(Rc::new(
                request.take_handle().ok_or(Status::BAD_HANDLE)?,
            ))),
            reactor: runtime.reactor(),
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
                    <$plugin>::EXPORTS,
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
