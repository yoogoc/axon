//! Isolated Ethernet segment: QEMU frames travel over a loopback stream.
//! No resolver configuration or test names are injected into the guest.
mod ipv6;
mod tcp;
use super::{Result, TIMEOUT, launch_network, qemu, shutdown};
use smoltcp::{
    phy::ChecksumCapabilities,
    wire::{
        self, ArpOperation, ArpPacket, ArpRepr, DhcpMessageType, DhcpPacket, DhcpRepr,
        EthernetAddress, EthernetFrame, EthernetProtocol, EthernetRepr, IpProtocol, Ipv4Address,
        Ipv4Packet, Ipv4Repr, UdpPacket, UdpRepr,
    },
};
use std::{
    io::{ErrorKind, Read, Write},
    net::{Ipv4Addr, TcpListener, TcpStream},
    thread,
    time::{Duration, Instant},
};

const MAC: EthernetAddress = EthernetAddress([0x02, 0, 0, 0, 0, 53]);
const SERVER: Ipv4Address = Ipv4Address::new(192, 0, 2, 53);
const GUEST: Ipv4Address = Ipv4Address::new(192, 0, 2, 10);
const POSITIVE_TTL: u8 = 2;
const TIMEOUT_QUERIES: u8 = 3;

pub(super) fn check(options: &qemu::Options) -> Result<()> {
    let addr = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?.local_addr()?;
    let peer = thread::spawn(move || -> std::result::Result<Counts, String> {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            match TcpStream::connect_timeout(&addr, Duration::from_millis(500)) {
                Ok(stream) => return serve(stream).map_err(|e| e.to_string()),
                Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
                Err(e) => return Err(e.to_string()),
            }
        }
    });
    let (mut term, child, boot) = launch_network(options, false, Some(addr.port()), false)?;
    super::journal::backfill(&mut term, &boot, 0, super::SERVER_BUILTINS)?;
    term.check(
        "call net addresses {}",
        r#"[{"V4":{"octets":[192,0,2,10]}},{"V6":{"octets":[254,128,0,0,0,0,0,0,80,84,0,255,254,18,52,86]}}]"#,
    )?;
    term.check(
        "call net routes {}",
        r#"{"network":{"V6":{"octets":[254,128,0,0,0,0,0,0,0,0,0,0,0,0,0,0]}},"prefix_len":64,"gateway":null}"#,
    )?;
    let bind = r#"call net.socket bind {"addr":{"ip":{"V4":{"octets":[0,0,0,0]}},"port":19001}}"#;
    let send = r#"call net.socket send {"datagram":{"peer":{"ip":{"V4":{"octets":[192,0,2,53]}},"port":19002},"data":[0,255,65,88]}}"#;
    let ok = r#"{"Ok":null}"#;
    let closed = r#"{"Err":"Closed"}"#;
    term.check("slot describe net.socket", "axon.net.Socket@1")?;
    term.check("call net.socket local_addr {}", closed)?;
    term.check(
        r#"call net.socket set_option {"value":{"SendBuffer":{"size":4}}}"#,
        ok,
    )?;
    term.check(
        r#"call net.socket set_option {"value":{"ReceiveBuffer":{"size":512}}}"#,
        ok,
    )?;
    term.check(bind, ok)?;
    term.check(bind, r#"{"Err":"AddressInUse"}"#)?;
    term.check(
        "call net.socket local_addr {}",
        r#"{"Ok":{"ip":{"V4":{"octets":[192,0,2,10]}},"port":19001}}"#,
    )?;
    term.check(
        &send.replace("65,88", "65,88,89"),
        r#"{"Err":"InvalidOption"}"#,
    )?;
    term.check(send, r#"{"Ok":4}"#)?;
    let lookup = |name: &str| format!(r#"call net.resolver lookup {{"name":"{name}"}}"#);
    let record = |last, ttl| {
        format!(
            r#"{{"Ok":[{{"address":{{"V4":{{"octets":[192,0,2,{last}]}}}},"ttl_seconds":{ttl}}}]}}"#
        )
    };
    let query = lookup("axon.test");
    term.check(&query, &record(1, POSITIVE_TTL))?;
    let hit = term.command(&lookup("AXON.TEST."))?;
    if !(0..=POSITIVE_TTL).any(|remaining| hit == record(1, remaining)) {
        return Err(format!("expected cached answer, got {hit}").into());
    }
    term.check(
        &lookup("v6.test"),
        r#"{"Ok":[{"address":{"V6":{"octets":[32,1,13,184,0,0,0,0,0,0,0,0,0,0,0,1]}},"ttl_seconds":30}]}"#,
    )?;
    term.check(&lookup("tcp.test"), &record(77, 5))?;
    term.check(&lookup("missing.test"), r#"{"Err":"NotFound"}"#)?;
    for _ in 0..TIMEOUT_QUERIES {
        term.check(&lookup("silent.test"), r#"{"Err":"TimedOut"}"#)?;
    }
    term.check(&query, &record(2, POSITIVE_TTL))?;
    term.check(&lookup("zero.test"), &record(3, 0))?;
    let warm = term.command("realm scope")?;
    term.check(&lookup("zero.test"), &record(4, 0))?;
    if term.command("realm scope")? != warm {
        return Err("Scope drift after repeated DNS query".into());
    }
    term.check(r#"call net.socket shutdown {"direction":"Write"}"#, ok)?;
    term.check(send, closed)?;
    term.check(
        r#"call net.socket recv {"limit":3}"#,
        r#"{"Err":"InvalidOption"}"#,
    )?;
    let recv = r#"call net.socket recv {"limit":4}"#;
    term.check(recv, r#"{"Ok":{"peer":{"ip":{"V4":{"octets":[192,0,2,53]}},"port":19002},"data":[88,65,255,0]}}"#)?;
    term.check(recv, r#"{"Err":"TimedOut"}"#)?;
    term.check(r#"call net.socket shutdown {"direction":"Read"}"#, ok)?;
    term.check(recv, closed)?;
    term.check(bind, ok)?;
    term.check(r#"call net.socket shutdown {"direction":"Both"}"#, ok)?;
    term.check("call net.socket local_addr {}", closed)?;
    super::streams::check(&mut term)?;
    shutdown(term, child)?;
    let counts = peer.join().map_err(|_| "Ethernet peer panicked")??;
    if counts.ipv6 != ipv6::Probe::Done {
        return Err(format!("incomplete IPv6 exchange: {:?}", counts.ipv6).into());
    }
    println!("IPv6 PASS: link-local Interface, neighbor advertisement and binary ICMPv6 echo");
    if counts.tcp_exchanges != 3
        || counts.tcp_triggers != 1
        || counts.tcp_accepts != 1
        || counts.tcp_syn.get(&19003) != Some(&3)
        || counts.tcp_syn.get(&19004) != Some(&1)
        || counts.tcp_syn.get(&19005) != Some(&1)
        || counts.tcp_syn.get(&53) != Some(&1)
        || counts.tcp_syn.len() != 4
    {
        return Err(format!("unexpected TCP wire counts: {counts:?}").into());
    }
    println!(
        "TCP STREAM PASS: Channel grants, short writes, FIN, timeout, RST, listen/accept, stable Scope and no SYN to denied or redirected port"
    );
    if counts.application != 1 {
        return Err(format!("wrong application datagram count: {counts:?}").into());
    }
    println!(
        "UDP PASS: AXI bind, buffer limits, queued binary reply across DNS queries, half-close and rebind"
    );
    if counts.positive != 2
        || counts.aaaa != 1
        || counts.dns_tcp != 1
        || counts.zero != 2
        || counts.negative != 1
        || counts.silent != 2 * TIMEOUT_QUERIES
        || counts.rebound != 1
    {
        return Err(format!("unexpected DNS wire counts: {counts:?}").into());
    }
    println!(
        "DNS PASS: DHCP option 6, virtio UDP/TCP fallback, AXI TTL expiry, cache hit, zero TTL, NXDOMAIN and retry"
    );
    Ok(())
}

#[derive(Debug, Default)]
struct Counts {
    ipv6: ipv6::Probe,
    application: u8,
    positive: u8,
    aaaa: u8,
    rebound: u8,
    zero: u8,
    negative: u8,
    silent: u8,
    tcp_syn: std::collections::BTreeMap<u16, usize>,
    tcp_exchanges: usize,
    tcp_triggers: usize,
    tcp_accepts: usize,
    dns_tcp: usize,
}

fn serve(mut stream: TcpStream) -> Result<Counts> {
    const IDLE: Duration = Duration::from_secs(90);
    stream.set_write_timeout(Some(TIMEOUT))?;
    stream.set_nodelay(true)?;
    let mut counts = Counts::default();
    let mut tcp = tcp::Peer::new();
    let mut frame = [0; 2048];
    let mut last_frame = Instant::now();
    loop {
        for out in tcp.poll(&mut counts)? {
            write_frame(&mut stream, &out)?;
        }
        // Wake up for TCP timers, but never discard a partial QEMU frame header.
        let remaining = IDLE
            .checked_sub(last_frame.elapsed())
            .ok_or("idle Ethernet peer")?;
        let wait = tcp.delay().unwrap_or(remaining).min(remaining);
        stream.set_read_timeout(Some(wait.max(Duration::from_millis(1))))?;
        let mut length = [0; 4];
        let n = match stream.read(&mut length) {
            Ok(0) => return Ok(counts),
            Err(e) if e.kind() == ErrorKind::ConnectionReset => return Ok(counts),
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => continue,
            result => result?,
        };
        stream.set_read_timeout(Some(IDLE))?;
        stream.read_exact(&mut length[n..])?;
        let input = frame
            .get_mut(..u32::from_be_bytes(length) as usize)
            .ok_or("oversized Ethernet frame")?;
        stream.read_exact(input)?;
        last_frame = Instant::now();
        if let Some(out) =
            respond(input, &mut counts, &mut tcp).map_err(|_| "bad Ethernet packet")?
        {
            write_frame(&mut stream, &out)?;
        }
        // The first application datagram proves the guest has finished DHCP setup.
        if counts.application == 1 && counts.ipv6 == ipv6::Probe::Waiting {
            write_frame(&mut stream, &ipv6::solicit())?;
            counts.ipv6 = ipv6::Probe::Sent;
        }
    }
}

fn write_frame(stream: &mut TcpStream, out: &[u8]) -> Result<()> {
    stream.write_all(&(out.len() as u32).to_be_bytes())?;
    stream.write_all(out)?;
    Ok(())
}

fn respond(
    input: &[u8],
    counts: &mut Counts,
    tcp: &mut tcp::Peer,
) -> wire::Result<Option<Vec<u8>>> {
    let frame = EthernetFrame::new_checked(input)?;
    let eth = EthernetRepr {
        src_addr: MAC,
        dst_addr: frame.src_addr(),
        ethertype: frame.ethertype(),
    };
    if frame.ethertype() == EthernetProtocol::Arp {
        let ArpRepr::EthernetIpv4 {
            operation: ArpOperation::Request,
            target_protocol_addr: SERVER,
            source_protocol_addr: GUEST,
            ..
        } = ArpRepr::parse(&ArpPacket::new_checked(frame.payload())?)?
        else {
            return Ok(None);
        };
        let arp = ArpRepr::EthernetIpv4 {
            operation: ArpOperation::Reply,
            source_hardware_addr: MAC,
            source_protocol_addr: SERVER,
            target_hardware_addr: frame.src_addr(),
            target_protocol_addr: GUEST,
        };
        let mut bytes = vec![0; eth.buffer_len() + arp.buffer_len()];
        let mut out = EthernetFrame::new_unchecked(&mut bytes[..]);
        eth.emit(&mut out);
        arp.emit(&mut ArpPacket::new_unchecked(out.payload_mut()));
        return Ok(Some(bytes));
    }
    if frame.ethertype() == EthernetProtocol::Ipv6 {
        return counts.ipv6.receive(frame);
    }
    if frame.ethertype() != EthernetProtocol::Ipv4 {
        return Ok(None);
    }
    let ip = Ipv4Packet::new_checked(frame.payload())?;
    if ip.next_header() == IpProtocol::Tcp && ip.src_addr() == GUEST && ip.dst_addr() == SERVER {
        tcp.receive(eth, ip, counts)?;
        return Ok(None);
    }
    if ip.next_header() != IpProtocol::Udp {
        return Ok(None);
    }
    let udp = UdpPacket::new_checked(ip.payload())?;
    if !ip.verify_checksum() || !udp.verify_checksum(&ip.src_addr().into(), &ip.dst_addr().into()) {
        return Err(wire::Error);
    }
    let data = match (udp.src_port(), udp.dst_port()) {
        (68, 67) => {
            let packet = DhcpPacket::new_checked(udp.payload())?;
            let req = DhcpRepr::parse(&packet)?;
            let kind = match req.message_type {
                DhcpMessageType::Discover => 2,
                DhcpMessageType::Request => 5,
                _ => return Ok(None),
            };
            let mut reply = vec![0; 236];
            reply[..3].copy_from_slice(&[2, 1, 6]);
            reply[4..8].copy_from_slice(&req.transaction_id.to_be_bytes());
            reply[16..20].copy_from_slice(&GUEST.octets());
            reply[28..34].copy_from_slice(&req.client_hardware_address.0);
            reply.extend_from_slice(&[99, 130, 83, 99, 53, 1, kind, 1, 4, 255, 255, 255, 0]);
            for option in [54, 6] {
                reply.extend_from_slice(&[option, 4]);
                reply.extend_from_slice(&SERVER.octets());
            }
            reply.extend_from_slice(&[51, 4, 0, 0, 1, 0, 255]);
            reply
        }
        (19001, 19002) if ip.src_addr() == GUEST && ip.dst_addr() == SERVER => {
            if udp.payload() != [0, 255, 65, 88] || counts.application != 0 {
                return Err(wire::Error);
            }
            counts.application += 1;
            udp.payload().iter().rev().copied().collect()
        }
        (19001, 19006) if ip.src_addr() == GUEST && ip.dst_addr() == SERVER => {
            if udp.payload() != [1] || counts.tcp_triggers != 0 {
                return Err(wire::Error);
            }
            tcp.connect(eth)?;
            counts.tcp_triggers += 1;
            return Ok(None);
        }
        (49152.., 53) if ip.src_addr() == GUEST && ip.dst_addr() == SERVER => {
            let Some(reply) = dns_reply(udp.payload(), counts)? else {
                return Ok(None);
            };
            reply
        }
        _ => return Ok(None),
    };
    let udp = UdpRepr {
        src_port: udp.dst_port(),
        dst_port: udp.src_port(),
    };
    let ip = Ipv4Repr {
        src_addr: SERVER,
        dst_addr: GUEST,
        next_header: IpProtocol::Udp,
        payload_len: udp.header_len() + data.len(),
        hop_limit: 64,
    };
    let sums = ChecksumCapabilities::default();
    let mut bytes = vec![0; eth.buffer_len() + ip.buffer_len() + ip.payload_len];
    let mut out = EthernetFrame::new_unchecked(&mut bytes[..]);
    eth.emit(&mut out);
    let mut packet = Ipv4Packet::new_unchecked(out.payload_mut());
    ip.emit(&mut packet, &sums);
    udp.emit(
        &mut UdpPacket::new_unchecked(packet.payload_mut()),
        &SERVER.into(),
        &GUEST.into(),
        data.len(),
        |out| out.copy_from_slice(&data),
        &sums,
    );
    Ok(Some(bytes))
}

fn dns_reply(query: &[u8], counts: &mut Counts) -> wire::Result<Option<Vec<u8>>> {
    if query.len() < 22 || query.get(2..12) != Some(&[1, 0, 0, 1, 0, 0, 0, 0, 0, 0]) {
        return Err(wire::Error);
    }
    let query_type = &query[query.len() - 4..];
    if query_type != b"\0\x01\0\x01" && query_type != b"\0\x1c\0\x01" {
        return Err(wire::Error);
    }
    let question_end = query.len() - 4;
    let mut reply = query.to_vec();
    reply[2] = 0x81;
    reply[3] = 0x80;
    let name = &query[12..question_end - 6];
    if (query_type == b"\0\x1c\0\x01" && name != b"\x02v6")
        || (query_type == b"\0\x01\0\x01" && name == b"\x02v6")
    {
        reply[3] |= 3;
        return Ok(Some(reply));
    }
    let (last, ttl) = match name {
        b"\x04axon" if query_type == b"\0\x01\0\x01" => {
            counts.positive += 1;
            (counts.positive, POSITIVE_TTL)
        }
        b"\x02v6" if query_type == b"\0\x1c\0\x01" => {
            counts.aaaa += 1;
            reply[7] = 1;
            reply.extend_from_slice(&[
                0xc0, 12, 0, 28, 0, 1, 0, 0, 0, 30, 0, 16, 0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0,
                0, 0, 0, 0, 0, 0, 1,
            ]);
            return Ok(Some(reply));
        }
        b"\x07rebound" if query_type == b"\0\x01\0\x01" => {
            counts.rebound += 1;
            (53, 30)
        }
        b"\x04zero" if query_type == b"\0\x01\0\x01" => {
            counts.zero += 1;
            (counts.zero + 2, 0)
        }
        b"\x07missing" if query_type == b"\0\x01\0\x01" => {
            counts.negative += 1;
            reply[3] |= 3;
            return Ok(Some(reply));
        }
        b"\x06silent" if query_type == b"\0\x01\0\x01" => {
            counts.silent += 1;
            return Ok(None);
        }
        b"\x03tcp" if query_type == b"\0\x01\0\x01" => {
            reply[2] |= 2;
            return Ok(Some(reply));
        }
        _ => return Err(wire::Error),
    };
    reply[7] = 1;
    reply.extend_from_slice(&[0xc0, 12, 0, 1, 0, 1, 0, 0, 0, ttl, 0, 4, 192, 0, 2, last]);
    Ok(Some(reply))
}
