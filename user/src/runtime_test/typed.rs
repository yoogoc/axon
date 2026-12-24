//! Exercise generated client and server code on the real async IPC path.
use alloc::vec;
use axon_abi::{Handle, Instant, Status};
use axon_axi::rpc::{CallError, Packet, Slot as _};
use axon_rt::{
    axi::Slot,
    executor::{Endpoint, Reactor},
};
use axon_sys::OwnedHandle;
use core::{cell::Cell, future::ready, pin::pin};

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

fn request(name: &str) -> LookupRequest {
    LookupRequest { name: name.into() }
}

// The first lookup still owns the only queue entry. No server is polled here.
async fn busy(
    parent: Handle,
    reactor: &Reactor,
    client: &ResolverClient<Slot>,
    waiting: &ResolverClient<Slot>,
) -> Result<(), Status> {
    if client.lookup(request("busy")).await != Err(CallError::Transport(Status::SHOULD_WAIT)) {
        return Err(Status::BAD_STATE);
    }
    let before = super::scope_info(parent)?;
    let now = unsafe { axon_sys::clock_get()? };
    let expires = Instant(now.0.saturating_add(2_000_000));
    if reactor
        .timeout(waiting.lookup(request("timeout")), expires)
        .await
        != Err(Status::TIMED_OUT)
        || unsafe { axon_sys::clock_get()? } < expires
    {
        return Err(Status::BAD_STATE);
    }
    // Cancel after the first busy submission, more often than the reactor
    // can hold interests. Neither retry timers nor cloned Port entries may leak.
    for _ in 0..128 {
        axon_rt::select! {
            _ = waiting.lookup(request("cancel")) => return Err(Status::BAD_STATE),
            _ = ready(()) => (),
        }
    }
    if super::scope_info(parent)? != before {
        return Err(Status::BAD_STATE);
    }
    Ok(())
}

pub(super) async fn run(parent: Handle, reactor: &Reactor) -> Result<(), Status> {
    if SCHEMA.protocol != "Resolver" || SCHEMA.methods[0].name != "lookup" {
        return Err(Status::PROTOCOL_MISMATCH);
    }
    let id = u64::from(SCHEMA.id as u32);
    // SAFETY: each returned entry is adopted once; the owner outlives both
    // providers and all references to the same kernel Slot.
    let (scope, slot) = unsafe {
        let scope = OwnedHandle::from_raw(axon_sys::scope_create(parent, 256 << 10, 12, 12, 0)?);
        let slot = OwnedHandle::from_raw(axon_sys::slot_create(scope.as_handle(), 78, SCHEMA.id)?);
        (scope, slot)
    };
    let client = ResolverClient {
        slot: Slot::new(reactor.clone(), slot.try_clone()?),
    };
    let waiting = ResolverClient {
        slot: Slot::new(reactor.clone(), slot.try_clone()?).wait_for_admission(),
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
        // Poll once without dropping the queued call when the ready branch wins.
        let mut first = pin!(client.lookup(request("missing")));
        axon_rt::select! {
            _ = first.as_mut() => return Err(Status::BAD_STATE),
            _ = ready(()) => (),
        }
        if generation == 1 {
            busy(parent, reactor, &client, &waiting).await?;
        }

        let provider = &Provider(generation);
        let endpoint = Endpoint::new(reactor, &handle, 2)?;
        let deliveries = Cell::new(0);
        let server = endpoint.serve(|request| {
            let n = deliveries.get() + 1;
            deliveries.set(n);
            async move {
                if request.header.flags != 0 || !request.handles.is_empty() {
                    return Err(Status::PROTOCOL_MISMATCH);
                }
                // Leave room for a duplicate while the admitted call awaits its reply.
                if n == 2 {
                    reactor.sleep(1_000_000).await?;
                }
                dispatch(
                    provider,
                    request.header.protocol,
                    request.header.method,
                    &request.payload,
                )
                .await
                .map_err(|_| Status::PROTOCOL_MISMATCH)
            }
        });
        let verify = async {
            if waiting.lookup(request("local.test")).await
                != Ok(Ok(vec![DnsRecord {
                    address: IpAddr::V4 {
                        octets: [10, 0, 0, generation],
                    },
                    ttl_seconds: 60,
                }]))
                || first.await != Ok(Err(NetError::NotFound))
                || deliveries.get() != 2
                || client.lookup(request("reuse")).await != Ok(Err(NetError::NotFound))
                || deliveries.get() != 3
            {
                return Err(Status::BAD_STATE);
            }
            Ok(())
        };
        // Source order forces the waiting lookup to encounter the busy endpoint
        // before the server can drain it. The enclosing runtime test bounds both.
        axon_rt::select! {
            result = verify => result?,
            result = server => return result.and(Err(Status::BAD_STATE)),
        }
        let resources = endpoint.serve_axi_resources(|request| async move {
            let body = dispatch(
                provider,
                request.header.protocol,
                request.header.method,
                &request.payload,
            )
            .await?;
            Ok(Packet {
                body,
                handles: vec![],
            })
        });
        let recover = async {
            for method in [0, u16::MAX] {
                if client.slot.call(PROTOCOL_ID as u32, method, &[]).await != Err(Status::CANCELED)
                    || client.lookup(request("reuse")).await != Ok(Err(NetError::NotFound))
                {
                    return Err(Status::BAD_STATE);
                }
            }
            Ok(())
        };
        axon_rt::select! {
            result = recover => result?,
            result = resources => return result.and(Err(Status::BAD_STATE)),
        }
    }
    axon_rt::println!("axon-axi: busy Slot timeout, 128 cancellations and single delivery passed");
    axon_rt::println!(
        "axon-axi: generated Resolver client and two EL0 providers on one Slot passed"
    );
    Ok(())
}
