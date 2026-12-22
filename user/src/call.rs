//! Dynamic ash calls enter the kernel Slot even for a colocated provider.
//! One submission per private reply Port; the host drains it before polling ash.
use crate::services::{Services, schema};
use alloc::{format, string::String, vec};
use axon_abi::{
    Handle, Instant, MsgHeader, PacketKind, Status,
    ipc::{IPC_BUFFER_BYTES, MAX_FRAME},
};
use axon_axi::dynamic::{Codec, Part};
use axon_rt::ipc;
use axon_sys::OwnedHandle;
use core::fmt::{self, Write};

impl Services {
    pub fn call(&mut self, args: &str) -> fmt::Result {
        let Some((key, args)) = args.split_once(' ') else {
            return self
                .console
                .write_str("usage: call <key> <method> <json>\r\n");
        };
        let Some((method, json)) = args.trim_start().split_once(' ') else {
            return self.console.write_str("call: expected JSON arguments\r\n");
        };
        match self.invoke(key, method, json.trim()) {
            Ok(result) => write!(self.console, "{result}\r\n"),
            Err(error) => write!(self.console, "call: {error:?}\r\n"),
        }
    }

    fn invoke(&mut self, key: &str, method: &str, json: &str) -> Result<String, Status> {
        let schema = schema(key).ok_or(Status::NOT_FOUND)?;
        let slot = if key == "net" {
            self.net_client.as_ref()
        } else {
            self.realm.slot(key)
        }
        .ok_or(Status::NOT_FOUND)?
        .as_handle();
        let endpoint = self
            .realm
            .provider_mut(key)
            .ok_or(Status::BAD_STATE)?
            .endpoint
            .as_handle();
        let doc = axon_axi::parse_and_validate(schema.source).map_err(|_| Status::BAD_STATE)?;
        let protocol = doc
            .protocols
            .iter()
            .find(|p| p.name == schema.protocol && p.id as u32 == schema.id())
            .ok_or(Status::PROTOCOL_MISMATCH)?;
        let ordinal = protocol
            .methods
            .iter()
            .position(|m| m.name == method)
            .ok_or(Status::NOT_FOUND)?;
        let codec = |part| {
            Codec::new(&doc, &[], schema.protocol, method, part)
                .map_err(|_| Status::PROTOCOL_MISMATCH)
        };
        let args = codec(Part::Arguments)?;
        let result = codec(Part::Return)?;
        let payload = args.encode(json).map_err(|_| Status::INVALID_ARGS)?;
        let header = MsgHeader {
            protocol: schema.id(),
            method: ordinal.try_into().map_err(|_| Status::BAD_STATE)?,
            len: payload.len() as u32,
            ..Default::default()
        };
        // A Port's Scope owns it even after its last handle closes. Use a
        // short-lived child so cancellation and successful calls both reclaim
        // the queue without accumulating root Scope effects.
        // SAFETY: adopt fresh handles, dropping the Port before its controller.
        let call_scope = unsafe {
            OwnedHandle::from_raw(axon_sys::scope_create(self.scope, 64 << 10, 2, 2, 0)?)
        };
        let port =
            unsafe { OwnedHandle::from_raw(axon_sys::port_create(call_scope.as_handle(), 2)?) };
        let port = port.as_handle();
        let mut frame = vec![0; MAX_FRAME];
        // An out-of-process interceptor must run and forward through NEXT
        // before the colocated provider can receive, then relay its reply.
        let deadline = if key == "fs" && self.counter.active() {
            crate::plugin_process::deadline()?
        } else {
            Instant(0)
        };
        ipc::call_async(slot, header, &payload, port, 1)?;
        let request = ipc::reply_recv(endpoint, None, &mut frame, deadline)?;
        // Always consume the implicit reply, including provider-side errors.
        let encoded = if request.header == header && args.decode(request.payload).is_ok() {
            let operation = &protocol.methods[request.header.method as usize];
            self.dispatch(key, &operation.name, request.payload)
                .and_then(|json| result.encode(&json).map_err(|_| Status::PROTOCOL_MISMATCH))
                .and_then(|bytes| {
                    if bytes.len() <= IPC_BUFFER_BYTES {
                        Ok(bytes)
                    } else {
                        Err(Status::NO_RESOURCES)
                    }
                })
        } else {
            Err(Status::PROTOCOL_MISMATCH)
        };
        drop(request);
        reply(
            endpoint,
            header,
            encoded.as_deref().unwrap_or(&[]),
            &mut frame,
        )?;
        // SAFETY: only this call can post to this private port.
        let (key, kind, _, token, _, _, _) = unsafe { axon_sys::port_wait(port, deadline)? };
        if key != 1 || PacketKind::from_raw(kind) != Some(PacketKind::Reply) {
            return Err(Status::BAD_STATE);
        }
        let reply = axon_rt::ipc::take_reply(port, token, &mut frame)?;
        encoded?;
        if reply.header.protocol != header.protocol || reply.header.method != header.method {
            return Err(Status::PROTOCOL_MISMATCH);
        }
        result
            .decode(reply.payload)
            .map_err(|_| Status::PROTOCOL_MISMATCH)
    }

    fn dispatch(&mut self, key: &str, method: &str, body: &[u8]) -> Result<String, Status> {
        let net = self.network.as_ref();
        let ip = |bytes: [u8; 4]| format!(r#"{{"V4":{{"octets":{bytes:?}}}}}"#);
        match (key, method) {
            ("fs", "statfs") => {
                let stats = self.files.root.statfs();
                Ok(format!(
                    r#"{{"Ok":{{"block_size":{},"blocks":{},"free_blocks":{}}}}}"#,
                    stats.block_size, stats.blocks, stats.free_blocks
                ))
            }
            ("fs", "sync") => Ok(r#"{"Ok":null}"#.into()), // read-only volume
            ("dev.blk.0", "geometry") => Ok(format!(
                r#"{{"block_size":512,"block_count":{},"read_only":true}}"#,
                self.sectors
            )),
            ("dev.net.0", "mac") => Ok(format!("{:?}", net.ok_or(Status::NOT_FOUND)?.mac())),
            ("dev.net.0" | "net", "link_up") => Ok(format!("{}", net.is_some())),
            ("net", "addresses") => Ok(match net.and_then(|n| n.ipv4()) {
                Some(addr) => format!("[{}]", ip(addr)),
                None => "[]".into(),
            }),
            ("net", "routes") => {
                let Some(route) = net.and_then(|n| n.routes()) else {
                    return Ok("[]".into());
                };
                let mask = u32::MAX
                    .checked_shl(32 - u32::from(route.prefix_len))
                    .unwrap_or(0);
                let subnet = (u32::from_be_bytes(route.address) & mask).to_be_bytes();
                let mut routes = format!(
                    r#"[{{"network":{},"prefix_len":{},"gateway":null}}"#,
                    ip(subnet),
                    route.prefix_len
                );
                if let Some(gateway) = route.gateway {
                    write!(
                        routes,
                        r#",{{"network":{},"prefix_len":0,"gateway":{}}}"#,
                        ip([0; 4]),
                        ip(gateway)
                    )
                    .unwrap();
                }
                routes.push(']');
                Ok(routes)
            }
            ("dev.console.0", "write") => {
                let bytes = byte_slice(body)?;
                self.console.send(bytes)?;
                Ok(format!(r#"{{"Ok":{}}}"#, bytes.len()))
            }
            ("dev.console.0", "read") => {
                let limit = word(body, 0)? as usize;
                if limit < crate::console::INPUT {
                    return Ok(r#"{"Err":"OutOfRange"}"#.into());
                }
                let mut bytes = [0; crate::console::INPUT];
                let n = self.console.read(&mut bytes)?;
                Ok(format!(r#"{{"Ok":{:?}}}"#, &bytes[..n]))
            }
            // Resource-bearing methods need a capability table, not JSON indices.
            _ => Err(Status::NOT_SUPPORTED),
        }
    }
}

fn word(data: &[u8], offset: usize) -> Result<u32, Status> {
    let bytes = data.get(offset..offset + 4).ok_or(Status::INVALID_ARGS)?;
    Ok(u32::from_le_bytes(bytes.try_into().unwrap()))
}

fn byte_slice(data: &[u8]) -> Result<&[u8], Status> {
    let offset = word(data, 0)? as usize;
    let len = word(data, 4)? as usize;
    data.get(offset..)
        .and_then(|tail| tail.get(..len))
        .ok_or(Status::INVALID_ARGS)
}

fn reply(
    endpoint: Handle,
    request: MsgHeader,
    data: &[u8],
    frame: &mut [u8],
) -> Result<(), Status> {
    let header = MsgHeader {
        len: data.len() as u32,
        ..request
    };
    // The single-threaded host cannot submit a second request during a call.
    match ipc::reply_recv(endpoint, Some((header, data)), frame, Instant(0)) {
        Err(Status::TIMED_OUT) => Ok(()),
        Err(error) => Err(error),
        Ok(_) => Err(Status::BAD_STATE),
    }
}
