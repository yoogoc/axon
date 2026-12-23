//! Colocated AXI Resolver. Poll the NIC, not the subscriber IPC loop, while
//! the provider owns the thread's implicit reply.
use crate::{
    devices::{Rng, now_ms},
    network::Nic,
    services::Services,
};
use alloc::vec::Vec;
use axon_abi::{MsgHeader, Status};
use axon_netd::{
    dns::{IpAddress, LookupError, QueryType},
    stack::Stack,
};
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
        LookupError::Truncated => NetError::Unreachable,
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
        let mut answers = Vec::new();
        let mut ttl_seconds = u32::MAX;
        let mut first_error = None;
        for (index, query_type) in [QueryType::A, QueryType::Aaaa].into_iter().enumerate() {
            let mut lookup = match stack.lookup_type(
                &request.name,
                query_type,
                now()?,
                u32::from_le_bytes(random) ^ index as u32,
            ) {
                Ok(lookup) => lookup,
                Err(error) => {
                    first_error.get_or_insert(net_error(error));
                    continue;
                }
            };
            let result = loop {
                if let Some(result) = lookup.poll(now()?) {
                    break result;
                }
                self.reactor
                    .sleep(500_000)
                    .await
                    .map_err(|_| NetError::Unreachable)?;
            };
            match result {
                Ok(result) => {
                    ttl_seconds = ttl_seconds.min(result.ttl_seconds);
                    answers.extend(result.addresses);
                }
                Err(error) => {
                    first_error.get_or_insert(net_error(error));
                }
            }
        }
        if answers.is_empty() {
            return Err(first_error.unwrap_or(NetError::NotFound));
        }
        Ok(answers
            .into_iter()
            .map(|address| DnsRecord {
                address: match address {
                    IpAddress::V4(octets) => IpAddr::V4 { octets },
                    IpAddress::V6(octets) => IpAddr::V6 { octets },
                },
                ttl_seconds,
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
