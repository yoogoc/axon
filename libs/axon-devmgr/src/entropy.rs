//! Bounded `axon.dev.Entropy@1` adapter. Never return a partial sample.
use alloc::vec;
use axon_abi::ipc::IPC_BUFFER_BYTES;
use axon_axi::{Message, dynamic::MAX_VALUES, message::Bytes};
use core::cell::RefCell;

pub mod wire {
    include!(concat!(env!("OUT_DIR"), "/Entropy.rs"));
}

// Leave room for the Result and bytes container in dynamic clients.
pub const MAX_READ: usize = MAX_VALUES - 2;
const _: () = assert!(wire::ReadResponse::WIDTH + MAX_READ.next_multiple_of(8) <= IPC_BUFFER_BYTES);

pub struct Entropy<F>(RefCell<F>);

impl<F: FnMut(&mut [u8]) -> Result<(), wire::DeviceError>> Entropy<F> {
    pub fn new(fill: F) -> Self {
        Self(RefCell::new(fill))
    }
}

impl<F: FnMut(&mut [u8]) -> Result<(), wire::DeviceError>> wire::EntropyServer for Entropy<F> {
    async fn read(&self, request: wire::ReadRequest) -> wire::ReadResponse {
        let len = request.len as usize;
        if len > MAX_READ {
            return Err(wire::DeviceError::OutOfRange);
        }
        let mut bytes = vec![0; len];
        if len != 0 {
            let mut fill = self
                .0
                .try_borrow_mut()
                .map_err(|_| wire::DeviceError::NotReady)?;
            fill(&mut bytes)?;
        }
        Ok(Bytes(bytes))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axon_axi::dynamic::{Codec, Part};
    use core::{
        cell::Cell,
        pin::pin,
        task::{Context, Poll, Waker},
    };

    #[test]
    fn validates_before_io_and_never_publishes_a_partial_sample() {
        let calls = Cell::new(0);
        let io = wire::DeviceError::Io { code: 7 };
        let server = Entropy::new(|bytes| {
            calls.set(calls.get() + 1);
            if calls.get() == 2 {
                bytes[0] = 42;
                return Err(io.clone());
            }
            bytes.fill(255);
            Ok(())
        });
        let doc = axon_axi::parse_and_validate(include_str!("../../../axi/axon.dev.axi")).unwrap();
        let codec = Codec::new(&doc, &[], "Entropy", "read", Part::Return).unwrap();
        let read = |len| {
            let request = wire::ReadRequest { len }.encode().unwrap();
            let future = wire::dispatch(&server, wire::PROTOCOL_ID as u32, 0, &request);
            let Poll::Ready(Ok(body)) = pin!(future).poll(&mut Context::from_waker(Waker::noop()))
            else {
                panic!("entropy dispatch failed");
            };
            assert!(body.len() <= IPC_BUFFER_BYTES);
            assert_eq!(codec.encode(&codec.decode(&body).unwrap()).unwrap(), body);
            wire::ReadResponse::decode(&body).unwrap()
        };
        assert_eq!(read(0), Ok(Bytes(vec![])));
        for len in [MAX_READ as u32 + 1, u32::MAX] {
            assert_eq!(read(len), Err(wire::DeviceError::OutOfRange));
        }
        assert_eq!(calls.get(), 0);
        assert_eq!(read(MAX_READ as u32), Ok(Bytes(vec![255; MAX_READ])));
        assert_eq!(read(16), Err(io.clone()));
        assert_eq!(read(1), Ok(Bytes(vec![255])));
        assert_eq!(calls.get(), 3);
    }
}
