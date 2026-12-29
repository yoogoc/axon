use crate::tmp_storage_wire::{LIMIT, MAX_DATA, PROTOCOL, READ, REGISTER, RELEASE, WRITE, header};
use crate::tmp_storage_wire::{WRITE_FAULT_AFTER, WRITE_FAULT_BEFORE};
use alloc::vec::Vec;
use axon_abi::{Handle, Instant, MsgHeader, Status};
use axon_sys::{OwnedHandle, ipc};

struct File {
    id: u32,
    len: usize,
    vmo: OwnedHandle,
}

struct Store {
    files: Vec<File>,
    last_id: u32,
}

fn word(bytes: &[u8]) -> Result<u32, Status> {
    Ok(u32::from_le_bytes(
        bytes.try_into().map_err(|_| Status::PROTOCOL_MISMATCH)?,
    ))
}

impl Store {
    fn register(&mut self, vmo: OwnedHandle, len: usize) -> Result<u32, Status> {
        if !(1..=16384).contains(&len) {
            return Err(Status::INVALID_ARGS);
        }
        if self.files.len() >= LIMIT {
            return Err(Status::NO_RESOURCES);
        }
        let id = self.last_id.checked_add(1).ok_or(Status::NO_RESOURCES)?;
        let mut last = 0u8;
        unsafe {
            axon_sys::vmo_read(
                vmo.as_handle(),
                (len - 1) as u64,
                &mut last as *mut u8 as u64,
                1,
            )?;
            axon_sys::vmo_write(vmo.as_handle(), 0, 0, 0)?;
        }
        self.files.push(File { id, len, vmo });
        self.last_id = id;
        Ok(id)
    }

    fn dispatch(&mut self, mut packet: ipc::Frame<'_>, out: &mut [u8]) -> Result<usize, Status> {
        let method = packet.header.method;
        let body = packet.payload;
        let mut expected = header(method, body.len());
        if method == REGISTER {
            expected.flags = MsgHeader::HAS_HANDLES;
            expected.handles = 1;
        }
        if packet.header != expected {
            return Err(Status::PROTOCOL_MISMATCH);
        }
        if method == REGISTER {
            let len = word(body)? as usize;
            let vmo = packet.take_handle().ok_or(Status::PROTOCOL_MISMATCH)?;
            let id = self.register(vmo, len)?;
            out[..4].copy_from_slice(&id.to_le_bytes());
            return Ok(4);
        }
        match method {
            READ if body.len() == 12 => (),
            WRITE | WRITE_FAULT_BEFORE | WRITE_FAULT_AFTER
                if (8..=8 + MAX_DATA).contains(&body.len()) =>
            {
                ()
            }
            RELEASE if body.len() == 4 => (),
            _ => return Err(Status::PROTOCOL_MISMATCH),
        }
        let id = word(&body[..4])?;
        let index = self
            .files
            .iter()
            .position(|file| file.id == id)
            .ok_or(Status::NOT_FOUND)?;
        if method == RELEASE {
            self.files.swap_remove(index);
            return Ok(0);
        }
        let file = &self.files[index];
        let offset = word(&body[4..8])? as usize;
        let data = &body[8..];
        let count = if method == READ {
            word(data)? as usize
        } else {
            data.len()
        };
        if count > MAX_DATA || offset > file.len || count > file.len - offset {
            return Err(Status::INVALID_ARGS);
        }
        let handle = file.vmo.as_handle();
        if method == READ {
            unsafe {
                axon_sys::vmo_read(handle, offset as u64, out.as_mut_ptr() as u64, count as u64)?
            };
            Ok(count)
        } else {
            if method == WRITE_FAULT_BEFORE {
                unsafe { core::arch::asm!("brk #12", options(noreturn)) }
            }
            unsafe {
                axon_sys::vmo_write(handle, offset as u64, data.as_ptr() as u64, count as u64)?
            };
            if method == WRITE_FAULT_AFTER {
                unsafe { core::arch::asm!("brk #13", options(noreturn)) }
            }
            Ok(0)
        }
    }
}

pub fn run(endpoint: Handle, frame: &mut [u8]) -> Result<(), Status> {
    let mut store = Store {
        files: Vec::with_capacity(LIMIT),
        last_id: 0,
    };
    let mut output = [0; MAX_DATA];
    let mut reply: Option<MsgHeader> = None;
    let mut receive_failures = 0;
    loop {
        let response = reply.take().map(|msg| (msg, &output[..msg.len as usize]));
        let packet = match ipc::reply_recv(endpoint, response, frame, Instant(u64::MAX)) {
            Err(Status::NO_MEMORY) if receive_failures < LIMIT => {
                receive_failures += 1;
                continue;
            }
            result => result?,
        };
        receive_failures = 0;
        if packet.header.flags & MsgHeader::ONEWAY != 0 {
            continue;
        }
        let method = packet.header.method;
        if packet.header == header(crate::tmp_storage_wire::FAULT, 0) {
            unsafe { core::arch::asm!("brk #11", options(noreturn)) }
        }
        let result = if packet.header.protocol == PROTOCOL {
            store.dispatch(packet, &mut output)
        } else {
            Err(Status::PROTOCOL_MISMATCH)
        };
        reply = Some(match result {
            Ok(len) => header(method, len),
            Err(status) => {
                output[..8].copy_from_slice(&status.as_raw().to_le_bytes());
                header(0, 8)
            }
        });
    }
}
