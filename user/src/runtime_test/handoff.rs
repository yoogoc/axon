//! Boot-only Instance provider. The other end of this Slot is utest-runner,
//! so request and reply transfers must cross two distinct handle tables.
use alloc::{vec, vec::Vec};
use axon_abi::{Handle, Instant, MsgHeader, Status, ipc::MAX_FRAME, signals};
use axon_axi::{message::HandleIndex, rpc::Packet};
use axon_rt::{
    executor::{Endpoint, Runtime},
    ipc,
};
use axon_sys::OwnedHandle;
use core::cell::RefCell;

#[allow(dead_code)]
mod lifecycle {
    include!(concat!(env!("OUT_DIR"), "/axon_lifecycle_instance.rs"));
}
use lifecycle::*;

type Owned<T> = Packet<T, OwnedHandle>;
fn plain<T>(body: T) -> Owned<T> {
    Packet {
        body,
        handles: Vec::new(),
    }
}

#[derive(Default)]
struct Provider(RefCell<Option<Owned<Handoff>>>);
impl InstanceResourceServer<OwnedHandle> for Provider {
    async fn apply(&self, _: Owned<ApplyRequest>) -> Owned<ApplyResponse> {
        plain(Err(LifecycleError::Unsupported))
    }
    async fn dispose(&self, _: Owned<DisposeRequest>) -> Owned<DisposeResponse> {
        plain(Err(LifecycleError::Unsupported))
    }
    async fn health(&self, _: Owned<HealthRequest>) -> Owned<HealthResponse> {
        plain(Health::Healthy)
    }
    async fn import_state(&self, request: Owned<ImportStateRequest>) -> Owned<ImportStateResponse> {
        let snapshot = request.body.snapshot;
        if self.0.borrow().is_some() || snapshot.handles != [HandleIndex(1), HandleIndex(0)] {
            return plain(Err(LifecycleError::InvalidState));
        }
        for (i, index) in snapshot.handles.iter().enumerate() {
            let vmo = request.handles[index.0 as usize].as_handle();
            let mut word = [0u8; 4];
            let expected = snapshot.version * 2 + i as u32;
            // SAFETY: dispatch validated the indices. Read and update four
            // bytes through the received capability, never a payload handle.
            unsafe {
                if axon_sys::vmo_read(vmo, 0, word.as_mut_ptr() as u64, 4).is_err()
                    || u32::from_le_bytes(word) != expected
                    || axon_sys::vmo_write(vmo, 0, (!expected).to_le_bytes().as_ptr() as u64, 4)
                        .is_err()
                {
                    return plain(Err(LifecycleError::InvalidState));
                }
            }
        }
        self.0.replace(Some(Packet {
            body: snapshot,
            handles: request.handles,
        }));
        plain(Ok(()))
    }
    async fn export_state(&self, _: Owned<ExportStateRequest>) -> Owned<ExportStateResponse> {
        match self.0.take() {
            Some(saved) => Packet {
                body: Ok(saved.body),
                handles: saved.handles,
            },
            None => plain(Err(LifecycleError::InvalidState)),
        }
    }
}

pub(crate) fn serve(
    parent: Handle,
    child: Handle,
    region: Handle,
    report: Handle,
    deadline: Instant,
) -> Result<(), Status> {
    let mut runtime = Runtime::new(parent)?;
    let reactor = runtime.reactor();
    // SAFETY: pass a subordinate controller, the child's own VMAR and one
    // client Slot. The provider and original report entry remain in init.
    let (endpoint, completion, bootstrap) = unsafe {
        let endpoint = OwnedHandle::from_raw(axon_sys::endpoint_create(
            parent,
            PROTOCOL_ID as u32 as u64,
        )?);
        let slot = OwnedHandle::from_raw(axon_sys::slot_create(parent, 79, PROTOCOL_ID)?);
        axon_sys::slot_rebind(slot.as_handle(), endpoint.as_handle())?;
        let completion = OwnedHandle::from_raw(axon_sys::handle_dup(report)?);
        let scope = OwnedHandle::from_raw(axon_sys::scope_create(child, 1 << 20, 32, 24, 80)?);
        let vmar = OwnedHandle::from_raw(axon_sys::handle_dup(region)?);
        (endpoint, completion, [scope, vmar, slot])
    };
    let mut frame = vec![0; MAX_FRAME];
    let ack = ipc::call_with_handles(
        report,
        MsgHeader::default(),
        &[],
        bootstrap,
        &mut frame,
        deadline,
    )?;
    if ack.header != MsgHeader::default() {
        return Err(Status::PROTOCOL_MISMATCH);
    }
    drop(ack);
    let provider = &Provider::default();
    let service = Endpoint::new(&reactor, &endpoint, 1)?;
    let timer = &reactor;
    let server = service.serve_resources(|req| async move {
        timer.sleep(100_000).await?;
        dispatch_resources(
            provider,
            req.header.protocol,
            req.header.method,
            Packet {
                body: req.payload,
                handles: req.handles,
            },
        )
        .await
        .map_err(|_| Status::PROTOCOL_MISMATCH)
    });
    runtime.block_on(reactor.timeout(async {
        axon_rt::select! {
            result = server => result.and(Err(Status::BAD_STATE)),
            ready = reactor.wait_signals(&completion, signals::READABLE) => ready.map(|_| ()),
        }
    }, deadline))?.flatten()
}
