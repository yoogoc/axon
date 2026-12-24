//! A bounded group of request futures. No implicit thread reply survives
//! across an await: a canceled group drops each outstanding reply separately.
use super::Reactor;
use crate::ipc;
use alloc::{boxed::Box, vec, vec::Vec};
use axon_abi::{
    Instant, MsgHeader, Status,
    ipc::{MAX_DEFERRED_REPLIES, MAX_FRAME},
    signals::{PEER_CLOSED, READABLE},
};
use axon_axi::{dynamic::Error, message::WireResult, rpc::Packet};
use axon_sys::OwnedHandle;
use core::{
    future::{Future, poll_fn},
    marker::PhantomData,
    pin::Pin,
    task::Poll,
};

/// Request storage belongs to the handler, including any transferred entries.
pub struct Request {
    pub header: MsgHeader,
    pub badge: u64,
    pub payload: Vec<u8>,
    pub handles: Vec<OwnedHandle>,
}

/// A reply saved on this execution. Dropping it discards the pending reply.
/// The kernel indexes saved replies by execution. Never migrate a token.
pub struct DeferredReply(u64, PhantomData<*mut ()>);
impl Drop for DeferredReply {
    fn drop(&mut self) {
        if self.0 != 0 {
            // SAFETY: the discard form reads no bytes and consumes only this token.
            let _ = unsafe { axon_sys::ipc_finish_reply(self.0, 0, 0, 0) };
        }
    }
}
impl DeferredReply {
    /// Save the implicit reply immediately after receiving a two-way request,
    /// before calling any other service on this execution.
    pub fn take() -> Result<Self, Status> {
        // SAFETY: no pointers; the kernel rejects an absent implicit reply.
        unsafe { axon_sys::ipc_defer_reply() }.map(|token| Self(token, PhantomData))
    }

    /// Publish a response once. A canceled caller no longer needs a reply.
    pub fn send(
        mut self,
        request: MsgHeader,
        response: Packet<Vec<u8>, OwnedHandle>,
    ) -> Result<(), Status> {
        let Packet { body, handles } = response;
        let header = MsgHeader {
            protocol: request.protocol,
            method: request.method,
            len: body.len().try_into().map_err(|_| Status::INVALID_ARGS)?,
            ..Default::default()
        };
        let result = if handles.is_empty() {
            let [lo, hi] = header.words()?;
            // SAFETY: valid exact-length payload with no appended handle table.
            unsafe { axon_sys::ipc_finish_reply(self.0, lo, hi, body.as_ptr() as u64) }
        } else {
            ipc::finish_reply_with_handles(self.0, header, &body, handles)
        };
        match result {
            Ok(()) | Err(Status::CANCELED) => {
                self.0 = 0;
                Ok(())
            }
            Err(error) => Err(error),
        }
    }
}

pub struct Endpoint<'a> {
    reactor: &'a Reactor,
    handle: &'a OwnedHandle,
    limit: usize,
}
impl<'a> Endpoint<'a> {
    pub fn new(
        reactor: &'a Reactor,
        handle: &'a OwnedHandle,
        limit: usize,
    ) -> Result<Self, Status> {
        if !(1..=MAX_DEFERRED_REPLIES).contains(&limit) {
            return Err(Status::INVALID_ARGS);
        }
        Ok(Self {
            reactor,
            handle,
            limit,
        })
    }

    pub fn try_receive(
        &self,
        buffer: &mut [u8],
    ) -> Result<(Request, Option<DeferredReply>), Status> {
        let mut frame = ipc::reply_recv(self.handle.as_handle(), None, buffer, Instant(0))?;
        let reply = if frame.header.flags & MsgHeader::ONEWAY != 0 {
            None
        } else {
            Some(DeferredReply::take()?)
        };
        let request = Request {
            header: frame.header,
            badge: frame.badge,
            payload: frame.payload.to_vec(),
            handles: core::iter::from_fn(|| frame.take_handle()).collect(),
        };
        Ok((request, reply))
    }

    async fn receive(&self, buffer: &mut [u8]) -> Result<(Request, Option<DeferredReply>), Status> {
        loop {
            match self.try_receive(buffer) {
                Err(Status::CANCELED) => continue,
                Err(Status::TIMED_OUT) => (),
                result => return result,
            }
            self.reactor
                .wait_signals(self.handle, READABLE | PEER_CLOSED)
                .await?;
        }
    }

    /// Serve until canceled or an error occurs. Stop receiving at the limit,
    /// leaving the next request queued for backpressure. One-way results are
    /// ignored; an error cancels the group. Dropping this future stops service.
    pub async fn serve<F>(&self, mut handler: impl FnMut(Request) -> F) -> Result<(), Status>
    where
        F: Future<Output = Result<Vec<u8>, Status>>,
    {
        self.serve_resources(|request| {
            let work = handler(request);
            async move {
                Ok(Packet {
                    body: work.await?,
                    handles: Vec::new(),
                })
            }
        })
        .await
    }

    /// Like `serve`, with an owned reply table. A one-way call drops any
    /// returned attachments locally rather than publishing them.
    pub async fn serve_resources<F>(
        &self,
        mut handler: impl FnMut(Request) -> F,
    ) -> Result<(), Status>
    where
        F: Future<Output = Result<Packet<Vec<u8>, OwnedHandle>, Status>>,
    {
        self.serve_inner(|request| {
            let work = handler(request);
            async move { work.await.map(Some) }
        })
        .await
    }

    pub async fn serve_axi_resources<F>(
        &self,
        mut handler: impl FnMut(Request) -> F,
    ) -> Result<(), Status>
    where
        F: Future<Output = WireResult<Packet<Vec<u8>, OwnedHandle>>>,
    {
        self.serve_inner(|request| {
            let work = handler(request);
            async move { isolate_wire_error(work.await) }
        })
        .await
    }

    async fn serve_inner<F>(&self, mut handler: impl FnMut(Request) -> F) -> Result<(), Status>
    where
        F: Future<Output = Result<Option<Packet<Vec<u8>, OwnedHandle>>, Status>>,
    {
        let mut buffer = vec![0; MAX_FRAME];
        let mut tasks = Vec::with_capacity(self.limit);
        loop {
            let available = tasks.len() < self.limit;
            let completed = poll_fn(|cx| {
                for (i, task) in tasks.iter_mut().enumerate() {
                    if let Poll::Ready(result) = Future::poll(Pin::as_mut(task), cx) {
                        return Poll::Ready((i, result));
                    }
                }
                Poll::Pending
            });
            let receive = async {
                if !available {
                    core::future::pending::<()>().await;
                }
                self.receive(&mut buffer).await
            };
            crate::select! {
                (index, result) = completed => {
                    drop(tasks.swap_remove(index));
                    result?;
                },
                received = receive => {
                    let (request, reply) = received?;
                    let header = request.header;
                    let work = handler(request);
                    tasks.push(Box::pin(async move {
                        let response = work.await?;
                        if let (Some(reply), Some(response)) = (reply, response) {
                            reply.send(header, response)?;
                        }
                        Ok::<(), Status>(())
                    }));
                },
            }
            // Bound even a stream of immediately-ready one-way handlers to
            // one admission or completion per executor turn.
            let mut yielded = false;
            poll_fn(|cx| {
                if core::mem::replace(&mut yielded, true) {
                    Poll::Ready(())
                } else {
                    cx.waker().wake_by_ref();
                    Poll::Pending
                }
            })
            .await;
        }
    }
}

fn isolate_wire_error<T>(result: WireResult<T>) -> Result<Option<T>, Status> {
    match result {
        Ok(response) => Ok(Some(response)),
        Err(
            Error::UnknownProtocol
            | Error::UnknownMethod
            | Error::InvalidWire
            | Error::LimitExceeded,
        ) => Ok(None),
        Err(_) => Err(Status::PROTOCOL_MISMATCH),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejected_frames_do_not_abort_following_calls() {
        let requests = [Err(Error::UnknownMethod), Err(Error::InvalidWire), Ok(42)];
        let replies = requests
            .into_iter()
            .map(isolate_wire_error)
            .collect::<Result<Vec<_>, _>>();
        assert_eq!(replies, Ok(vec![None, None, Some(42)]));
        assert_eq!(
            isolate_wire_error::<()>(Err(Error::InvalidSchema)),
            Err(Status::PROTOCOL_MISMATCH)
        );
    }
}
