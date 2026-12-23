//! Colocated AXI Resolver. Poll the NIC, not the subscriber IPC loop, while
//! the provider owns the thread's implicit reply.
use crate::{
    devices::{Rng, now_ms},
    network::Nic,
    services::Services,
};
use alloc::vec::Vec;
use axon_abi::{MsgHeader, Status};
use axon_netd::{dns::LookupError, stack::Stack};
use axon_rt::executor::Reactor;
use core::cell::RefCell;

#[allow(dead_code)]
mod wire {
    include!(concat!(env!("OUT_DIR"), "/axon_net_resolver.rs"));
}
use wire::*;

struct Provider<'a> {
    stack: core::cell::Cell<Option<&'a mut Stack<Nic>>>,
    rng: RefCell<&'a mut Rng>,
    reactor: Reactor,
}

fn net_error(error: LookupError) -> NetError {
    match error {
        LookupError::InvalidName => NetError::InvalidOption,
        LookupError::NotFound => NetError::NotFound,
        LookupError::Refused => NetError::Refused,
        LookupError::Unreachable => NetError::Unreachable,
        LookupError::TimedOut => NetError::TimedOut,
    }
}

impl ResolverServer for Provider<'_> {
    async fn lookup(&self, request: LookupRequest) -> LookupResponse {
        let mut random = [0; 4];
        self.rng
            .borrow_mut()
            .fill(&mut random)
            .map_err(|_| NetError::Unreachable)?;
        let now = || now_ms().map_err(|_| NetError::Unreachable);
        let stack = self.stack.take().ok_or(NetError::Closed)?;
        let mut lookup = stack
            .lookup(&request.name, now()?, u32::from_le_bytes(random))
            .map_err(net_error)?;
        let result = loop {
            if let Some(result) = lookup.poll(now()?) {
                break result.map_err(net_error)?;
            }
            self.reactor
                .sleep(500_000)
                .await
                .map_err(|_| NetError::Unreachable)?;
        };
        Ok(result
            .addresses
            .into_iter()
            .map(|octets| DnsRecord {
                address: IpAddr::V4 { octets },
                ttl_seconds: result.ttl_seconds,
            })
            .collect())
    }
}

impl Services {
    pub fn resolver_request(&mut self, header: MsgHeader, body: &[u8]) -> Result<Vec<u8>, Status> {
        let provider = Provider {
            stack: core::cell::Cell::new(self.network.as_mut()),
            rng: RefCell::new(&mut self.rng),
            reactor: self.runtime.reactor(),
        };
        self.runtime
            .block_on(wire::dispatch(
                &provider,
                header.protocol,
                header.method,
                body,
            ))?
            .map_err(|_| Status::PROTOCOL_MISMATCH)
    }
}
