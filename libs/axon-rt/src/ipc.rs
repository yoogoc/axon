//! Pointer IPC with bounded buffers. The kernel snapshots outbound bytes before
//! returning. Only the original Port entry can collect an asynchronous reply.
use axon_abi::{
    Handle, Instant, MsgHeader, Status,
    ipc::{FRAME_PREFIX, MAX_FRAME},
};
use axon_sys::OwnedHandle;

fn outbound(header: MsgHeader, payload: &[u8]) -> Result<[u64; 2], Status> {
    if header.flags != 0 || header.len as usize != payload.len() {
        return Err(Status::INVALID_ARGS);
    }
    header.words()
}

/// Submit a two-way request without transferring capabilities. Keep `port`
/// open until collection; closing it cancels outstanding submissions.
pub fn call_async(
    slot: Handle,
    header: MsgHeader,
    payload: &[u8],
    port: Handle,
    key: u64,
) -> Result<(), Status> {
    let [lo, hi] = outbound(header, payload)?;
    // SAFETY: exact payload length and no handle suffix, borrowed through SVC.
    unsafe { axon_sys::ipc_call_async(slot, lo, hi, payload.as_ptr() as u64, port, key) }
}

pub struct Frame<'a> {
    pub badge: u64,
    pub header: MsgHeader,
    pub payload: &'a [u8],
    handles: core::slice::Iter<'a, [u8; 4]>,
}

impl Frame<'_> {
    /// Take ownership in wire order. Dropping a frame closes unclaimed handles.
    pub fn take_handle(&mut self) -> Option<OwnedHandle> {
        let raw = u32::from_le_bytes(*self.handles.next()?);
        // SAFETY: frames are constructed only from successful kernel copyout.
        // The handle suffix is immutable and each entry is yielded once.
        Some(unsafe { OwnedHandle::from_raw(Handle::from_raw(raw)) })
    }
}
impl Drop for Frame<'_> {
    fn drop(&mut self) {
        while self.take_handle().is_some() {}
    }
}

fn frame(bytes: &[u8]) -> Result<Frame<'_>, Status> {
    let prefix = bytes.get(..FRAME_PREFIX).ok_or(Status::BAD_STATE)?;
    let word = |i| u64::from_le_bytes(prefix[i..i + 8].try_into().unwrap());
    let header = MsgHeader::from_words([word(8), word(16)])?;
    let end = FRAME_PREFIX + header.len as usize;
    let handles = bytes
        .get(end..end + 4 * header.handles as usize)
        .ok_or(Status::BAD_STATE)?;
    Ok(Frame {
        badge: word(0),
        header,
        payload: &bytes[FRAME_PREFIX..end],
        handles: handles.as_chunks::<4>().0.iter(),
    })
}

/// `token` is data[0] of a Reply packet. NO_RESOURCES from a short buffer
/// leaves the reply available for a retry with a larger buffer.
pub fn take_reply(port: Handle, token: u64, output: &mut [u8]) -> Result<Frame<'_>, Status> {
    if output.len() < FRAME_PREFIX {
        return Err(Status::NO_RESOURCES);
    }
    // SAFETY: output is exclusively borrowed up to the supplied capacity.
    unsafe {
        axon_sys::ipc_take_reply(port, token, output.as_mut_ptr() as u64, output.len() as u64)?;
    }
    frame(output)
}

pub fn discard_reply(port: Handle, token: u64) -> Result<(), Status> {
    // SAFETY: the explicit discard form never copies bytes or handles.
    unsafe { axon_sys::ipc_take_reply(port, token, 0, 0) }
}

/// Synchronous two-way IPC, including an interceptor's one-shot NEXT route.
pub fn call<'a>(
    target: Handle,
    header: MsgHeader,
    payload: &[u8],
    output: &'a mut [u8],
    deadline: Instant,
) -> Result<Frame<'a>, Status> {
    if output.len() < MAX_FRAME {
        return Err(Status::NO_RESOURCES);
    }
    let [lo, hi] = outbound(header, payload)?;
    // SAFETY: the request does not transfer handles and the distinct output
    // borrow covers the maximum reply including its capability suffix.
    unsafe {
        axon_sys::ipc_call(
            target,
            lo,
            hi,
            payload.as_ptr() as u64,
            output.as_mut_ptr() as u64,
            deadline,
        )?;
    }
    frame(output)
}

/// Move capabilities into a synchronous request to another process. As for
/// `call`, pass a plain header: the wrapper builds the handle count and suffix.
/// The arguments are consumed even on error: a timeout can occur on either
/// side of delivery, so returning the handles would be unsound.
pub fn call_with_handles<'a, const N: usize>(
    target: Handle,
    mut header: MsgHeader,
    payload: &[u8],
    handles: [OwnedHandle; N],
    output: &'a mut [u8],
    deadline: Instant,
) -> Result<Frame<'a>, Status> {
    use axon_abi::ipc::{IPC_BUFFER_BYTES, MAX_HANDLES};
    if output.len() < MAX_FRAME {
        return Err(Status::NO_RESOURCES);
    }
    outbound(header, payload)?;
    if N == 0 || N > MAX_HANDLES {
        return Err(Status::INVALID_ARGS);
    }
    header.flags = MsgHeader::HAS_HANDLES;
    header.handles = N as u8;
    let [lo, hi] = header.words()?;
    let mut bytes = [0; IPC_BUFFER_BYTES + MAX_HANDLES * 4];
    let (body, suffix) = bytes.split_at_mut(payload.len());
    body.copy_from_slice(payload);
    for (chunk, handle) in suffix.as_chunks_mut::<4>().0.iter_mut().zip(&handles) {
        *chunk = handle.as_handle().as_raw().to_le_bytes();
    }
    // SAFETY: the kernel snapshots the initialized body and exactly N entries.
    // A reply proves delivery. On error Drop closes any unmoved entries; moved
    // handle values cannot alias later entries (non-wrapping generations).
    unsafe {
        axon_sys::ipc_call(
            target,
            lo,
            hi,
            bytes.as_ptr() as u64,
            output.as_mut_ptr() as u64,
            deadline,
        )?;
    }
    for handle in handles {
        let _ = handle.into_raw();
    }
    frame(output)
}

/// Reply to this thread's previous request, if any, then receive the next.
/// The deadline applies to the receive, not publication of the reply.
pub fn reply_recv<'a>(
    endpoint: Handle,
    reply: Option<(MsgHeader, &[u8])>,
    output: &'a mut [u8],
    deadline: Instant,
) -> Result<Frame<'a>, Status> {
    if output.len() < MAX_FRAME {
        return Err(Status::NO_RESOURCES);
    }
    let ([lo, hi], address) = match reply {
        None => ([0, 0], 0),
        Some((header, payload)) => (outbound(header, payload)?, payload.as_ptr() as u64),
    };
    // SAFETY: input has no handle suffix; output covers even a maximum-sized
    // message with all attachments. Neither pointer survives this syscall.
    unsafe {
        axon_sys::ipc_reply_recv(
            endpoint,
            lo,
            hi,
            address,
            output.as_mut_ptr() as u64,
            deadline,
        )?;
    }
    frame(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_short_buffers_and_unowned_attachments_before_svc() {
        let h = Handle::INVALID;
        assert!(matches!(
            call_with_handles(
                h,
                MsgHeader::default(),
                &[],
                [],
                &mut [0; MAX_FRAME],
                Instant(0)
            ),
            Err(Status::INVALID_ARGS)
        ));
        let header = MsgHeader {
            len: 2,
            ..Default::default()
        };
        assert_eq!(call_async(h, header, &[1], h, 1), Err(Status::INVALID_ARGS));
        let header = MsgHeader {
            handles: 1,
            flags: MsgHeader::HAS_HANDLES,
            ..Default::default()
        };
        assert_eq!(call_async(h, header, &[], h, 1), Err(Status::INVALID_ARGS));
        assert!(matches!(
            take_reply(h, 1, &mut []),
            Err(Status::NO_RESOURCES)
        ));
        assert!(matches!(
            reply_recv(h, None, &mut [0; MAX_FRAME - 1], Instant(0)),
            Err(Status::NO_RESOURCES)
        ));
    }

    #[test]
    fn bounds_frame_by_declared_payload_and_handle_count() {
        let mut bytes = [0; FRAME_PREFIX + 4];
        bytes[0] = 7;
        bytes[16] = 3;
        bytes[FRAME_PREFIX..].copy_from_slice(b"abc!");
        assert!(frame(&bytes[..FRAME_PREFIX + 2]).is_err());
        let msg = frame(&bytes).unwrap();
        assert_eq!(msg.badge, 7);
        assert_eq!(msg.payload, b"abc");
        drop(msg);
        bytes[14] = MsgHeader::HAS_HANDLES as u8;
        bytes[20] = 1;
        assert!(frame(&bytes).is_err());
    }
}
