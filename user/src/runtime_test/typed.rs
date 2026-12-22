//! Exercise generated client and server code on the real async IPC path.
use alloc::vec;
use axon_abi::{Handle, Status};
use axon_rt::executor::{Endpoint, Reactor};
use axon_sys::OwnedHandle;

#[allow(dead_code)] // This fixture uses only the byte transport.
mod resolver {
    include!(concat!(env!("OUT_DIR"), "/axon_net_resolver.rs"));
}
use resolver::*;

struct Provider(u8);
impl ResolverServer for Provider {
    async fn lookup(&self, request: LookupRequest) -> LookupResponse {
        if request.name != "local.test" {
            return Err(NetError::NotFound);
        }
        Ok(vec![DnsRecord {
            address: IpAddr::V4 {
                octets: [10, 0, 0, self.0],
            },
            ttl_seconds: 60,
        }])
    }
}

pub(super) async fn run(parent: Handle, reactor: &Reactor) -> Result<(), Status> {
    if SCHEMA.protocol != "Resolver" || SCHEMA.methods[0].name != "lookup" {
        return Err(Status::PROTOCOL_MISMATCH);
    }
    let id = u64::from(SCHEMA.id as u32);
    // SAFETY: each returned entry is adopted once; the owner outlives both
    // providers and the two references to the same kernel Slot.
    let (scope, slot) = unsafe {
        let scope = OwnedHandle::from_raw(axon_sys::scope_create(parent, 256 << 10, 12, 12, 0)?);
        let slot = OwnedHandle::from_raw(axon_sys::slot_create(scope.as_handle(), 78, SCHEMA.id)?);
        (scope, slot)
    };
    let client = ResolverClient {
        slot: axon_rt::axi::Slot::new(reactor.clone(), slot.try_clone()?),
    };
    for generation in [1, 2] {
        // SAFETY: replace the binding only between completed calls.
        let handle = unsafe {
            let ep = OwnedHandle::from_raw(axon_sys::endpoint_create(scope.as_handle(), id)?);
            axon_sys::slot_rebind(slot.as_handle(), ep.as_handle())?;
            ep
        };
        if axon_axi::describe(&client) != Ok(SCHEMA.describe()) {
            return Err(Status::PROTOCOL_MISMATCH);
        }
        let provider = &Provider(generation);
        let endpoint = Endpoint::new(reactor, &handle, 2)?;
        let server = endpoint.serve(|request| async move {
            if request.header.flags != 0 || !request.handles.is_empty() {
                return Err(Status::PROTOCOL_MISMATCH);
            }
            dispatch(
                provider,
                request.header.protocol,
                request.header.method,
                &request.payload,
            )
            .await
            .map_err(|_| Status::PROTOCOL_MISMATCH)
        });
        let verify = async {
            let lookup = |name: &'static str| client.lookup(LookupRequest { name: name.into() });
            if lookup("missing").await != Ok(Err(NetError::NotFound))
                || lookup("local.test").await
                    != Ok(Ok(vec![DnsRecord {
                        address: IpAddr::V4 {
                            octets: [10, 0, 0, generation],
                        },
                        ttl_seconds: 60,
                    }]))
            {
                return Err(Status::BAD_STATE);
            }
            Ok(())
        };
        axon_rt::select! {
            result = server => return result.and(Err(Status::BAD_STATE)),
            result = verify => result?,
        }
    }
    axon_rt::println!(
        "axon-axi: generated Resolver client and two EL0 providers on one Slot passed"
    );
    Ok(())
}
