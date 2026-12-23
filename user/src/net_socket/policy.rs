//! One transient root-console rule. Its subscription is private to the host;
//! an ordinary Bus client cannot install, spoof, or remove an egress policy.
use super::{Journal, SocketAddr};
use crate::services::Services;
use axon_abi::{Rights, Status};
use axon_axi::{Message, message::Bytes};
use axon_realmd::{
    RealmId,
    events::{
        PolicySession,
        subscriber::{self, BusError, OnEventRequest, OnEventResponse, SubscriberServer},
    },
};
use axon_rt::executor::{Endpoint, Reactor};
use axon_sys::OwnedHandle;

pub(super) struct Rule {
    _session: PolicySession<Reactor, Journal>,
    endpoint: OwnedHandle,
    port: u16,
    redirect: Option<u16>,
}

impl SubscriberServer for Rule {
    async fn on_event(&self, request: OnEventRequest) -> OnEventResponse {
        let event = request.event;
        if event.durable || event.realm != RealmId::ROOT.as_u64() || event.name != "net/pre-connect"
        {
            return Err(BusError::PermissionDenied);
        }
        let mut addr = SocketAddr::decode_with_handles(&event.payload.0, 0)
            .map_err(|_| BusError::PermissionDenied)?;
        if addr.port != self.port {
            return Ok(None);
        }
        addr.port = self.redirect.ok_or(BusError::PermissionDenied)?;
        Ok(Some(Bytes(
            addr.encode_with_handles(0)
                .map_err(|_| BusError::PermissionDenied)?,
        )))
    }
}

pub(super) async fn serve(rule: Option<&Rule>, reactor: &Reactor) -> Result<(), Status> {
    let Some(rule) = rule else {
        return core::future::pending().await;
    };
    let listener = Endpoint::new(reactor, &rule.endpoint, 1)?;
    listener
        .serve(|req| async move {
            if !req.handles.is_empty() {
                return Err(Status::PROTOCOL_MISMATCH);
            }
            subscriber::dispatch(rule, req.header.protocol, req.header.method, &req.payload)
                .await
                .map_err(|_| Status::PROTOCOL_MISMATCH)
        })
        .await
}

impl Services {
    pub fn egress(&mut self, command: &str) -> Result<(), Status> {
        if self.network.is_none() {
            return Err(Status::NOT_FOUND);
        }
        if command == "off" {
            self.socket.rule = None;
            return Ok(());
        }
        let mut words = command.split_whitespace();
        let action = words.next();
        let mut port = || {
            words
                .next()
                .and_then(|s| s.parse::<u16>().ok())
                .filter(|n| *n != 0)
                .ok_or(Status::INVALID_ARGS)
        };
        let source = port()?;
        let redirect = match action {
            Some("deny") => None,
            Some("redirect") => Some(port()?),
            _ => return Err(Status::INVALID_ARGS),
        };
        if words.next().is_some() {
            return Err(Status::INVALID_ARGS);
        }
        let session = self
            .broker
            .policy_session(RealmId::ROOT)
            .map_err(|_| Status::NO_RESOURCES)?;
        let protocol = subscriber::PROTOCOL_ID;
        // SAFETY: retain management locally; the broker can only inspect and call.
        let (endpoint, slot) = unsafe {
            let ep = OwnedHandle::from_raw(axon_sys::endpoint_create(
                self.scope,
                protocol as u32 as u64,
            )?);
            let slot = OwnedHandle::from_raw(axon_sys::slot_create(
                self.scope,
                axon_axi::protocol_id("ash", "egress", 1),
                protocol,
            )?);
            axon_sys::slot_rebind(slot.as_handle(), ep.as_handle())?;
            (ep, slot)
        };
        session
            .subscribe_pre_connect(slot.restrict(Rights::WRITE | Rights::INSPECT)?)
            .map_err(|_| Status::BAD_STATE)?;
        self.socket.rule = Some(Rule {
            _session: session,
            endpoint,
            port: source,
            redirect,
        });
        Ok(())
    }
}
