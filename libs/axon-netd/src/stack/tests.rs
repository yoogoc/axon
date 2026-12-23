use super::*;
use crate::dns::IpAddress;
use alloc::collections::VecDeque;
use smoltcp::phy::ChecksumCapabilities;
use smoltcp::wire::{
    DhcpMessageType, DhcpPacket, DhcpRepr, EthernetFrame, EthernetProtocol, EthernetRepr,
    IpProtocol, Ipv4Address, Ipv4Cidr, Ipv4Packet, Ipv4Repr, UdpPacket, UdpRepr,
};

const CLIENT_MAC: EthernetAddress = EthernetAddress([0x52, 0x54, 0, 0x12, 0x34, 0x56]);
const SERVER_MAC: EthernetAddress = EthernetAddress([0x52, 0x54, 0, 0x12, 0x34, 0x57]);
const CLIENT: Ipv4Address = Ipv4Address::new(10, 0, 2, 15);
const SERVER: Ipv4Address = Ipv4Address::new(10, 0, 2, 2);

struct Nic {
    mac: EthernetAddress,
    carrier: Option<bool>,
    rx: VecDeque<Vec<u8>>,
    tx: VecDeque<Vec<u8>>,
}

impl Nic {
    fn new(mac: EthernetAddress) -> Self {
        Self {
            mac,
            carrier: Some(true),
            rx: VecDeque::new(),
            tx: VecDeque::new(),
        }
    }
}

impl Ethernet for Nic {
    fn mac(&self) -> [u8; 6] {
        self.mac.0
    }

    fn link_up(&self) -> Option<bool> {
        self.carrier
    }

    fn receive(&mut self, frame: &mut [u8]) -> Option<usize> {
        let packet = self.rx.pop_front()?;
        frame[..packet.len()].copy_from_slice(&packet);
        Some(packet.len())
    }

    fn send(&mut self, frame: &[u8]) {
        self.tx.push_back(frame.to_vec());
    }
}

// Validate the entire outgoing frame and use its actual transaction ID for
// the reply. smoltcp may choose a new ID for each DHCP message.
fn take_dhcp(nic: &mut Nic, expected: DhcpMessageType) -> u32 {
    let bytes = nic.tx.pop_front().unwrap();
    let frame = EthernetFrame::new_checked(bytes.as_slice()).unwrap();
    assert_eq!(frame.src_addr(), CLIENT_MAC);
    assert_eq!(frame.dst_addr(), EthernetAddress::BROADCAST);
    assert_eq!(frame.ethertype(), EthernetProtocol::Ipv4);
    let ip = Ipv4Packet::new_checked(frame.payload()).unwrap();
    assert!(ip.verify_checksum());
    assert_eq!(ip.next_header(), IpProtocol::Udp);
    assert_eq!(ip.src_addr(), Ipv4Address::UNSPECIFIED);
    assert_eq!(ip.dst_addr(), Ipv4Address::BROADCAST);
    let udp = UdpPacket::new_checked(ip.payload()).unwrap();
    assert!(udp.verify_checksum(&ip.src_addr().into(), &ip.dst_addr().into()));
    assert_eq!((udp.src_port(), udp.dst_port()), (68, 67));
    let packet = DhcpPacket::new_checked(udp.payload()).unwrap();
    let msg = DhcpRepr::parse(&packet).unwrap();
    assert_eq!(msg.message_type, expected);
    assert_eq!(msg.client_hardware_address, CLIENT_MAC);
    if expected == DhcpMessageType::Request {
        assert_eq!(msg.requested_ip, Some(CLIENT));
        assert_eq!(msg.server_identifier, Some(SERVER));
    }
    msg.transaction_id
}

fn reply(message: DhcpMessageType, xid: u32) -> Vec<u8> {
    // Independent BOOTP/DHCP fixture: unicast OFFER/ACK for a 60-second lease.
    let mut dhcp = vec![0; 236];
    dhcp[..3].copy_from_slice(&[2, 1, 6]);
    dhcp[4..8].copy_from_slice(&xid.to_be_bytes());
    dhcp[16..20].copy_from_slice(&CLIENT.octets());
    dhcp[28..34].copy_from_slice(&CLIENT_MAC.0);
    dhcp.extend_from_slice(&[99, 130, 83, 99, 53, 1, message.into(), 54, 4]);
    dhcp.extend_from_slice(&SERVER.octets());
    dhcp.extend_from_slice(&[1, 4, 255, 255, 255, 0, 3, 4]);
    dhcp.extend_from_slice(&SERVER.octets());
    dhcp.extend_from_slice(&[6, 4]);
    dhcp.extend_from_slice(&SERVER.octets());
    dhcp.extend_from_slice(&[51, 4, 0, 0, 0, 60, 255]);

    let eth = EthernetRepr {
        src_addr: SERVER_MAC,
        dst_addr: CLIENT_MAC,
        ethertype: EthernetProtocol::Ipv4,
    };
    let udp = UdpRepr {
        src_port: 67,
        dst_port: 68,
    };
    let ip = Ipv4Repr {
        src_addr: SERVER,
        dst_addr: CLIENT,
        next_header: IpProtocol::Udp,
        payload_len: udp.header_len() + dhcp.len(),
        hop_limit: 64,
    };
    let checksums = ChecksumCapabilities::default();
    let mut bytes = vec![0; eth.buffer_len() + ip.buffer_len() + ip.payload_len];
    let mut frame = EthernetFrame::new_unchecked(bytes.as_mut_slice());
    eth.emit(&mut frame);
    let mut packet = Ipv4Packet::new_unchecked(frame.payload_mut());
    ip.emit(&mut packet, &checksums);
    udp.emit(
        &mut UdpPacket::new_unchecked(packet.payload_mut()),
        &SERVER.into(),
        &CLIENT.into(),
        dhcp.len(),
        |payload| payload.copy_from_slice(&dhcp),
        &checksums,
    );
    bytes
}

fn acquire_lease() -> Stack<Nic> {
    let mut stack = Stack::new(Nic::new(CLIENT_MAC), 0);
    assert_eq!(stack.mac(), CLIENT_MAC.0);
    assert_eq!(stack.routes(), None);
    stack.poll(0);
    assert_eq!(stack.ipv4(), None);
    let nic = &mut stack.adapter.device;
    let xid = take_dhcp(nic, DhcpMessageType::Discover);
    nic.rx.push_back(reply(DhcpMessageType::Offer, xid));
    stack.poll(1);
    assert_eq!(stack.ipv4(), None);
    let nic = &mut stack.adapter.device;
    let xid = take_dhcp(nic, DhcpMessageType::Request);
    nic.rx.push_back(reply(DhcpMessageType::Ack, xid ^ 1));
    stack.poll(2);
    assert_eq!(stack.ipv4(), None);
    stack
        .adapter
        .device
        .rx
        .push_back(reply(DhcpMessageType::Ack, xid));
    stack.poll(3);
    assert_eq!(stack.ipv4(), Some(CLIENT.octets()));
    stack
}

#[test]
fn live_carrier_gates_io_but_not_lease_expiry() {
    let mut stack = acquire_lease();
    for sample in [None, Some(false)] {
        stack.adapter.device.carrier = sample;
        assert_eq!(stack.link_up(), sample);
        assert_eq!(stack.ipv4(), Some(CLIENT.octets()));
    }
    stack.poll(60_003);
    assert_eq!(stack.ipv4(), None);
    stack.poll(60_004);
    assert!(stack.adapter.device.tx.is_empty());
    stack.adapter.device.carrier = Some(true);
    assert_eq!(stack.link_up(), Some(true));
    stack.poll(60_005);
    take_dhcp(&mut stack.adapter.device, DhcpMessageType::Discover);
}

#[test]
fn caller_seed_drives_dhcp_transaction_ids() {
    let discover = |seed| {
        let mut stack = Stack::new_with_seed(Nic::new(CLIENT_MAC), 0, seed);
        stack.poll(0);
        take_dhcp(&mut stack.adapter.device, DhcpMessageType::Discover)
    };
    let xid = discover(123);
    assert_eq!(xid, discover(123));
    assert_ne!(xid, discover(456));
}

#[test]
fn dhcp_installs_address_and_route_then_restarts_after_expiry() {
    let mut stack = acquire_lease();
    assert_eq!(
        stack.iface.ip_addrs(),
        &[
            link_local(CLIENT_MAC.0),
            IpCidr::Ipv4(Ipv4Cidr::new(CLIENT, 24))
        ]
    );
    stack.iface.routes_mut().update(|routes| {
        assert_eq!(routes.len(), 1);
        assert_eq!(routes[0].via_router, SERVER.into());
        assert_eq!(routes[0].cidr.prefix_len(), 0);
    });
    assert_eq!(
        stack.routes(),
        Some(Ipv4Routes {
            address: CLIENT.octets(),
            prefix_len: 24,
            gateway: Some(SERVER.octets()),
        })
    );
    stack.poll(60_003);
    assert_eq!(stack.ipv4(), None);
    assert_eq!(stack.mac(), CLIENT_MAC.0);
    assert_eq!(stack.routes(), None);
    stack
        .iface
        .routes_mut()
        .update(|routes| assert!(routes.is_empty()));
    stack.poll(60_004);
    take_dhcp(&mut stack.adapter.device, DhcpMessageType::Discover);
}

#[test]
fn link_local_neighbor_discovery_and_echo_after_dhcp_expiry() {
    use smoltcp::wire::{
        Icmpv6Packet, Icmpv6Repr, Ipv6Packet, Ipv6Repr, NdiscRepr, RawHardwareAddress,
    };
    let mut stack = acquire_lease();
    let local = Ipv6Address::new(0xfe80, 0, 0, 0, 0x5054, 0xff, 0xfe12, 0x3456);
    let peer = Ipv6Address::new(0xfe80, 0, 0, 0, 0, 0, 0, 1);
    assert_eq!(stack.ipv6_link_local(), local.octets());
    stack.poll(60_003);
    assert_eq!(stack.ipv4(), None);
    assert_eq!(stack.ipv6_link_local(), local.octets());
    let sums = ChecksumCapabilities::default();
    let mut exchange = |ms, request: Icmpv6Repr<'_>| {
        let eth = EthernetRepr {
            src_addr: SERVER_MAC,
            dst_addr: CLIENT_MAC,
            ethertype: EthernetProtocol::Ipv6,
        };
        let ip = Ipv6Repr {
            src_addr: peer,
            dst_addr: local,
            next_header: IpProtocol::Icmpv6,
            payload_len: request.buffer_len(),
            hop_limit: 255,
        };
        let mut bytes = vec![0; eth.buffer_len() + ip.buffer_len() + ip.payload_len];
        let mut frame = EthernetFrame::new_unchecked(&mut bytes[..]);
        eth.emit(&mut frame);
        let mut packet = Ipv6Packet::new_unchecked(frame.payload_mut());
        ip.emit(&mut packet);
        request.emit(
            &peer,
            &local,
            &mut Icmpv6Packet::new_unchecked(packet.payload_mut()),
            &sums,
        );
        stack.adapter.device.rx.push_back(bytes);
        stack.poll(ms);
        let bytes = stack
            .adapter
            .device
            .tx
            .iter()
            .find(|frame| {
                EthernetFrame::new_unchecked(&frame[..]).ethertype() == EthernetProtocol::Ipv6
            })
            .unwrap();
        let frame = EthernetFrame::new_checked(&bytes[..]).unwrap();
        assert_eq!(frame.dst_addr(), SERVER_MAC);
        let packet = Ipv6Packet::new_checked(frame.payload()).unwrap();
        assert_eq!((packet.src_addr(), packet.dst_addr()), (local, peer));
        let icmp = Icmpv6Packet::new_checked(packet.payload()).unwrap();
        match Icmpv6Repr::parse(&local, &peer, &icmp, &sums).unwrap() {
            Icmpv6Repr::Ndisc(NdiscRepr::NeighborAdvert { target_addr, .. }) if ms == 60_004 => {
                assert_eq!(target_addr, local)
            }
            Icmpv6Repr::EchoReply {
                ident: 1,
                seq_no: 2,
                data,
            } if ms == 60_005 => assert_eq!(data, b"axon"),
            other => panic!("unexpected IPv6 reply: {other:?}"),
        }
        stack.adapter.device.tx.clear();
    };
    exchange(
        60_004,
        Icmpv6Repr::Ndisc(NdiscRepr::NeighborSolicit {
            target_addr: local,
            lladdr: Some(RawHardwareAddress::from_bytes(&SERVER_MAC.0)),
        }),
    );
    exchange(
        60_005,
        Icmpv6Repr::EchoRequest {
            ident: 1,
            seq_no: 2,
            data: b"axon",
        },
    );
}

fn ethernet_peer() -> (Adapter<Nic>, Interface) {
    let mut peer = Adapter::new(Nic::new(SERVER_MAC));
    let mut iface = Interface::new(Config::new(SERVER_MAC.into()), &mut peer, Instant::ZERO);
    iface.update_ip_addrs(|addrs| {
        addrs.push(IpCidr::Ipv4(Ipv4Cidr::new(SERVER, 24))).unwrap();
    });
    (peer, iface)
}

#[test]
fn application_udp_binding_respects_limits_half_close_and_lease_loss() {
    use crate::{Endpoint, Ipv4};
    use DatagramError::*;
    let mut stack = acquire_lease();
    let mut local = Endpoint {
        address: Ipv4 { octets: [0; 4] },
        port: 68,
    };
    assert_eq!(stack.udp_bind(local), Err(AddressInUse));
    local.port = 12345;
    let remote = Endpoint {
        address: Ipv4 {
            octets: SERVER.octets(),
        },
        port: 23456,
    };
    assert_eq!(stack.udp_bind(remote), Err(Unreachable));
    assert_eq!(stack.udp_buffers(Some(0), None), Err(InvalidOption));
    stack.udp_buffers(Some(512), Some(4)).unwrap();
    stack.udp_bind(local).unwrap();
    assert_eq!(stack.udp_local().unwrap().address.octets, CLIENT.octets());
    assert_eq!(stack.udp_bind(local), Err(AddressInUse));
    assert_eq!(stack.udp_buffers(None, Some(1024)), Err(InvalidOption));
    assert_eq!(stack.udp_send(remote, b"large"), Err(InvalidOption));
    stack.udp_send(remote, b"four").unwrap();
    assert_eq!(stack.udp_send(remote, b"x"), Err(TimedOut));
    stack.udp_shutdown(false, true).unwrap();
    assert_eq!(stack.udp_send(remote, b"x"), Err(Closed));
    assert_eq!(stack.udp_recv(4), Err(TimedOut));
    stack.udp_shutdown(true, false).unwrap();
    assert_eq!(stack.udp_local(), Err(Closed));
    stack.udp_bind(local).unwrap();
    stack.poll(60003);
    assert_eq!(stack.udp_local(), Err(Closed));
    assert_eq!(stack.udp_bind(local), Err(Unreachable));
}

#[test]
fn dns_uses_dhcp_udp_and_discards_unrelated_replies_before_caching() {
    use crate::dns::Answer;
    use smoltcp::socket::udp;
    let mut stack = acquire_lease();
    let (mut peer, mut iface) = ethernet_peer();
    let mut sockets = SocketSet::new(Vec::new());
    let buffer = || udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 2], vec![0; 1024]);
    let mut listen = |port| {
        let mut socket = udp::Socket::new(buffer(), buffer());
        socket.bind((SERVER, port)).unwrap();
        sockets.add(socket)
    };
    let wrong = listen(54);
    let server = listen(53);
    // Occupy the first query's preferred ephemeral port. The resolver must
    // choose a different one without taking over the application socket.
    stack
        .udp_bind(crate::Endpoint {
            address: crate::Ipv4 { octets: [0; 4] },
            port: 0xd234,
        })
        .unwrap();
    let mut queries = 0;
    let mut exchange = |stack: &mut Stack<Nic>, start, random| {
        let mut query = stack.lookup("Host.test.", start, random).unwrap();
        for ms in start..start + 100 {
            if let Some(result) = query.poll(ms) {
                return result.unwrap();
            }
            peer.device.rx.append(&mut query.stack.adapter.device.tx);
            iface.poll(Instant::from_millis(ms), &mut peer, &mut sockets);
            query.stack.adapter.device.rx.append(&mut peer.device.tx);
            if let Ok((packet, meta)) = sockets.get_mut::<udp::Socket>(server).recv() {
                queries += 1;
                assert_eq!(
                    meta.endpoint,
                    (
                        CLIENT,
                        if queries == 1 {
                            0xd235
                        } else {
                            49152 | (random >> 16) as u16
                        }
                    )
                        .into()
                );
                assert_eq!(&packet[..2], &(random as u16).to_be_bytes());
                assert_eq!(&packet[12..], b"\x04host\x04test\0\0\x01\0\x01");
                let mut reply = packet.to_vec();
                reply[2] = 0x81;
                reply[7] = 1;
                reply.extend_from_slice(&[0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 3, 0, 4, 192, 0, 2, 99]);
                sockets
                    .get_mut::<udp::Socket>(wrong)
                    .send_slice(&reply, meta.endpoint)
                    .unwrap();
                *reply.last_mut().unwrap() = queries;
                sockets
                    .get_mut::<udp::Socket>(server)
                    .send_slice(&reply, meta.endpoint)
                    .unwrap();
            }
        }
        panic!("DNS did not complete")
    };
    assert_eq!(
        exchange(&mut stack, 10, 0x12345678),
        Answer {
            addresses: vec![IpAddress::V4([192, 0, 2, 1])],
            ttl_seconds: 3
        }
    );
    stack.commit_replacement(stack.prepare_replacement());
    assert_eq!(
        exchange(&mut stack, 1200, 0x8888),
        Answer {
            addresses: vec![IpAddress::V4([192, 0, 2, 1])],
            ttl_seconds: 1
        }
    );
    assert_eq!(
        exchange(&mut stack, 3200, 0x9999).addresses,
        [IpAddress::V4([192, 0, 2, 2])]
    );
    stack.adapter.device.carrier = Some(false);
    stack.poll(3300);
    stack.adapter.device.carrier = Some(true);
    assert_eq!(
        exchange(&mut stack, 3400, 0xaaaa).addresses,
        [IpAddress::V4([192, 0, 2, 3])]
    );
    assert_eq!(queries, 3);
}

#[test]
fn dns_truncation_falls_back_to_length_prefixed_tcp() {
    use crate::dns::Answer;
    use smoltcp::socket::{tcp, udp};
    let mut stack = acquire_lease();
    let (mut peer, mut iface) = ethernet_peer();
    let mut sockets = SocketSet::new(Vec::new());
    let udp_buffer = || udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 2], vec![0; 1024]);
    let mut dns = udp::Socket::new(udp_buffer(), udp_buffer());
    dns.bind((SERVER, 53)).unwrap();
    let dns_handle = sockets.add(dns);
    let mut tcp = tcp::Socket::new(
        tcp::SocketBuffer::new(vec![0; 1024]),
        tcp::SocketBuffer::new(vec![0; 1024]),
    );
    tcp.listen((SERVER, 53)).unwrap();
    let tcp_handle = sockets.add(tcp);
    let mut lookup = stack.lookup("tcp.test", 10, 0x12345678).unwrap();
    let mut udp_queries = 0;
    let mut tcp_queries = 0;
    let mut tcp_request = Vec::new();
    let mut tcp_replied = false;
    for ms in 10..200 {
        if let Some(result) = lookup.poll(ms) {
            assert_eq!(
                result,
                Ok(Answer {
                    addresses: vec![IpAddress::V4([192, 0, 2, 77])],
                    ttl_seconds: 5,
                })
            );
            assert_eq!(udp_queries, 1);
            assert_eq!(tcp_queries, 1);
            return;
        }
        peer.device.rx.append(&mut lookup.stack.adapter.device.tx);
        iface.poll(Instant::from_millis(ms), &mut peer, &mut sockets);
        if let Ok((packet, meta)) = sockets.get_mut::<udp::Socket>(dns_handle).recv() {
            udp_queries += 1;
            assert_eq!(meta.endpoint.addr, CLIENT.into());
            let mut reply = packet.to_vec();
            reply[2] = 0x83;
            sockets
                .get_mut::<udp::Socket>(dns_handle)
                .send_slice(&reply, meta.endpoint)
                .unwrap();
        }
        let tcp = sockets.get_mut::<tcp::Socket>(tcp_handle);
        if tcp.can_recv() {
            let mut bytes = [0; 514];
            let n = tcp.recv_slice(&mut bytes).unwrap();
            tcp_request.extend_from_slice(&bytes[..n]);
            if tcp_request.len() >= 2 {
                let length = usize::from(u16::from_be_bytes([tcp_request[0], tcp_request[1]]));
                assert!(length <= 512);
                if tcp_request.len() >= length + 2 && !tcp_replied {
                    tcp_queries += 1;
                    let mut reply = tcp_request[2..length + 2].to_vec();
                    reply[2] = 0x81;
                    reply[3] = 0x80;
                    reply[7] = 1;
                    reply.extend_from_slice(&[
                        0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 5, 0, 4, 192, 0, 2, 77,
                    ]);
                    let mut framed = Vec::with_capacity(reply.len() + 2);
                    framed.extend_from_slice(&(reply.len() as u16).to_be_bytes());
                    framed.extend_from_slice(&reply);
                    tcp.send_slice(&framed).unwrap();
                    tcp_replied = true;
                }
            }
        }
        iface.poll(Instant::from_millis(ms), &mut peer, &mut sockets);
        lookup.stack.adapter.device.rx.append(&mut peer.device.tx);
    }
    panic!("DNS TCP fallback did not complete")
}

#[test]
fn dns_cancellation_timeout_and_lease_loss_close_the_socket() {
    use crate::dns::LookupError;
    let mut stack = acquire_lease();
    drop(stack.lookup("drop.test", 4, 12).unwrap());
    stack.poll(5);
    assert!(stack.adapter.device.tx.is_empty());
    let mut query = stack.lookup("timeout.test", 6, 45).unwrap();
    assert_eq!(query.poll(6), None);
    assert_eq!(query.poll(806), Some(Err(LookupError::TimedOut)));
    drop(query);
    let mut query = stack.lookup("lost.test", 59999, 56).unwrap();
    assert_eq!(query.poll(60003), Some(Err(LookupError::Unreachable)));
    drop(query);
    assert_eq!(
        stack.lookup("lost.test", 60004, 57).err(),
        Some(LookupError::Unreachable)
    );
}

fn endpoint(ip: Ipv4Address, port: u16) -> crate::Endpoint {
    crate::Endpoint {
        address: crate::Ipv4 {
            octets: ip.octets(),
        },
        port,
    }
}

#[test]
fn listener_backlog_retains_two_independent_flows_after_unlisten() {
    let mut stack = acquire_lease();
    let options = TcpOptions::default();
    let local = endpoint(CLIENT, 49152);
    assert_eq!(
        stack.tcp_listen(local, 3, options),
        Err(StreamError::InvalidOption)
    );
    assert_eq!(
        stack.tcp_listen(endpoint(CLIENT, ECHO_PORT), 1, options),
        Err(StreamError::AddressInUse)
    );
    stack.tcp_listen(local, 2, options).unwrap();
    let outbound = stack
        .tcp_connect(endpoint(SERVER, 9999), 0, options)
        .unwrap();
    assert_eq!(stack.tcp_local(outbound).unwrap().port, 49153);
    stack.tcp_cancel(outbound);
    assert_eq!(stack.tcp_accept(), Ok(None));
    let (mut peer, mut iface) = ethernet_peer();
    let mut sockets = SocketSet::new(Vec::new());
    for n in 0..2 {
        let mut client = echo_socket();
        client
            .connect(iface.context(), (CLIENT, local.port), 30000 + n)
            .unwrap();
        sockets.add(client);
    }
    let mut sent = [false; 2];
    for ms in 5..100 {
        iface.poll(Instant::from_millis(ms), &mut peer, &mut sockets);
        for (i, (_, socket)) in sockets.iter_mut().enumerate() {
            let smoltcp::socket::Socket::Tcp(client) = socket else {
                unreachable!()
            };
            if client.can_send() && !sent[i] {
                client.send_slice(&[i as u8]).unwrap();
                sent[i] = true;
            }
        }
        stack.adapter.device.rx.append(&mut peer.device.tx);
        stack.poll(ms);
        peer.device.rx.append(&mut stack.adapter.device.tx);
    }
    let a = stack.tcp_accept().unwrap().unwrap();
    let b = stack.tcp_accept().unwrap().unwrap();
    assert_ne!(a, b);
    assert_eq!(stack.tcp_accept(), Ok(None));
    stack.tcp_unlisten().unwrap();
    assert_eq!(stack.tcp_accept(), Err(StreamError::Closed));
    let mut bytes = [0; 2];
    assert_eq!(stack.tcp_recv(a, &mut bytes[..1]), Ok(Some(1)));
    assert_eq!(stack.tcp_recv(b, &mut bytes[1..]), Ok(Some(1)));
    bytes.sort();
    assert_eq!(bytes, [0, 1]);
    stack.poll(60_003);
    assert_eq!(stack.tcp_local(a), Err(StreamError::Closed));
    assert_eq!(stack.tcp_local(b), Err(StreamError::Closed));
}

#[test]
fn outbound_stream_backpressure_fin_and_stale_id() {
    let mut stack = acquire_lease();
    let (mut peer, mut iface) = ethernet_peer();
    let mut sockets = SocketSet::new(Vec::new());
    let mut server = echo_socket();
    server.listen((SERVER, 9000)).unwrap();
    let handle = sockets.add(server);
    let remote = endpoint(SERVER, 9000);
    let options = TcpOptions {
        tx: 4,
        rx: 128,
        no_delay: true,
    };
    let id = stack.tcp_connect(remote, 0, options).unwrap();
    assert_eq!(stack.tcp_local(id), Ok(endpoint(CLIENT, 49152)));
    let mut sent = false;
    let mut got = false;
    let mut eof = false;
    for ms in 5..500 {
        iface.poll(Instant::from_millis(ms), &mut peer, &mut sockets);
        let server = sockets.get_mut::<tcp::Socket>(handle);
        if server.can_recv() {
            let mut buf = [0; 8];
            assert_eq!(server.recv_slice(&mut buf), Ok(4));
            assert_eq!(&buf[..4], b"axon");
            server.send_slice(b"ok").unwrap();
            server.close();
        }
        stack.adapter.device.rx.append(&mut peer.device.tx);
        stack.poll(ms);
        peer.device.rx.append(&mut stack.adapter.device.tx);
        if !sent && stack.tcp_connected(id).unwrap() {
            assert_eq!(stack.tcp_send(id, b"axon!"), Ok(Some(4)));
            assert_eq!(stack.tcp_send(id, b"!"), Ok(None));
            stack.tcp_shutdown(id, false, true).unwrap();
            assert_eq!(stack.tcp_send(id, b"!"), Err(StreamError::Closed));
            sent = true;
        }
        if sent {
            let mut data = [0; 8];
            match stack.tcp_recv(id, &mut data).unwrap() {
                Some(0) => {
                    eof = true;
                    break;
                }
                Some(n) => {
                    assert_eq!(&data[..n], b"ok");
                    got = true;
                }
                None => (),
            }
        }
    }
    assert!(got && eof);
    stack.tcp_release(id, 500);
    assert_eq!(stack.tcp_local(id), Err(StreamError::Closed));
    stack.poll(2501);
    let next = stack.tcp_connect(remote, 0, options).unwrap();
    assert_ne!(next, id);
    stack.tcp_cancel(id);
    assert_eq!(stack.tcp_connected(next), Ok(false));
    stack.adapter.device.carrier = Some(false);
    stack.poll(2502);
    assert_eq!(stack.tcp_local(next), Err(StreamError::Closed));
}

#[test]
fn replacement_keeps_the_live_lease_and_accepts_a_new_client() {
    let mut stack = acquire_lease();
    let routes = stack.routes();
    let (mut peer, mut iface) = ethernet_peer();
    let mut ms = 4;
    let mut exchange = |stack: &mut Stack<Nic>, port, payload: &[u8]| {
        let mut sockets = SocketSet::new(Vec::new());
        let buffer = || tcp::SocketBuffer::new(vec![0; 128]);
        let mut client = tcp::Socket::new(buffer(), buffer());
        // Flush the echo ACK before this simulated client leaves the link.
        client.set_ack_delay(None);
        client
            .connect(iface.context(), (CLIENT, ECHO_PORT), port)
            .unwrap();
        let handle = sockets.add(client);
        let mut sent = false;
        for _ in 0..100 {
            iface.poll(Instant::from_millis(ms), &mut peer, &mut sockets);
            let client = sockets.get_mut::<tcp::Socket>(handle);
            if client.can_send() && !sent {
                assert_eq!(client.send_slice(payload).unwrap(), payload.len());
                sent = true;
            }
            stack.adapter.device.rx.append(&mut peer.device.tx);
            stack.poll(ms);
            peer.device.rx.append(&mut stack.adapter.device.tx);
            ms += 1;
            if client.can_recv() {
                assert_eq!(client.peek(payload.len()).unwrap(), payload);
                return;
            }
        }
        panic!("no echo for client port {port}");
    };
    exchange(&mut stack, 49152, b"old");
    drop(stack.prepare_replacement());
    assert_eq!(
        stack.sockets.get::<tcp::Socket>(stack.echo).state(),
        tcp::State::Established
    );
    let replacement = stack.prepare_replacement();
    stack.commit_replacement(replacement);
    assert!(stack.sockets.get::<tcp::Socket>(stack.echo).is_listening());
    assert_eq!(stack.mac(), CLIENT_MAC.0);
    assert_eq!(stack.routes(), routes);
    exchange(&mut stack, 49153, b"new");

    // At the original T1, renew by unicast using the existing neighbor cache.
    // Replace again while the ACK is in flight; it must still extend our lease.
    stack.poll(30_003);
    let bytes = stack.adapter.device.tx.pop_front().unwrap();
    let frame = EthernetFrame::new_checked(bytes.as_slice()).unwrap();
    assert_eq!(frame.dst_addr(), SERVER_MAC);
    let ip = Ipv4Packet::new_checked(frame.payload()).unwrap();
    assert_eq!(ip.dst_addr(), SERVER);
    let udp = UdpPacket::new_checked(ip.payload()).unwrap();
    let packet = DhcpPacket::new_checked(udp.payload()).unwrap();
    let msg = DhcpRepr::parse(&packet).unwrap();
    assert_eq!(msg.message_type, DhcpMessageType::Request);
    assert_eq!(msg.client_ip, CLIENT);
    stack.commit_replacement(stack.prepare_replacement());
    stack
        .adapter
        .device
        .rx
        .push_back(reply(DhcpMessageType::Ack, msg.transaction_id));
    stack.poll(30_004);
    stack.poll(60_003);
    assert!(stack.adapter.device.tx.is_empty());
    assert_eq!(stack.routes(), routes);
    assert!(stack.sockets.get::<tcp::Socket>(stack.echo).is_listening());
}

#[test]
fn replacement_does_not_restore_an_expired_lease() {
    let mut stack = acquire_lease();
    let replacement = stack.prepare_replacement();
    stack.poll(60_003);
    stack.commit_replacement(replacement);
    assert_eq!(stack.routes(), None);
    assert!(!stack.sockets.get::<tcp::Socket>(stack.echo).is_open());
    stack.poll(60_004);
    take_dhcp(&mut stack.adapter.device, DhcpMessageType::Discover);
}

#[test]
fn echo_survives_backpressure_and_relistens_after_fin() {
    let mut stack = acquire_lease();
    let (mut peer, mut iface) = ethernet_peer();
    let mut sockets = SocketSet::new(Vec::new());
    let data: Vec<u8> = (0..(3 * TCP_BUFFER_LEN + 37)).map(|i| i as u8).collect();
    let mut client = tcp::Socket::new(
        tcp::SocketBuffer::new(vec![0; 1024]),
        tcp::SocketBuffer::new(vec![0; data.len()]),
    );
    client.connect(iface.context(), (CLIENT, 7), 49152).unwrap();
    let handle = sockets.add(client);
    let mut received = Vec::new();
    let mut sent = false;
    let mut stalled = false;
    for ms in 4..10_000 {
        iface.poll(Instant::from_millis(ms), &mut peer, &mut sockets);
        let client = sockets.get_mut::<tcp::Socket>(handle);
        if client.can_send() && !sent {
            assert_eq!(client.send_slice(&data).unwrap(), data.len());
            client.close();
            sent = true;
        }
        // Keep the client's small window closed until the echo socket has
        // filled its TX buffer and must leave some received data unread.
        let echo = stack.sockets.get::<tcp::Socket>(stack.echo);
        stalled |= echo.can_recv() && !echo.can_send();
        if stalled && client.can_recv() {
            client
                .recv(|bytes| {
                    received.extend_from_slice(bytes);
                    (bytes.len(), ())
                })
                .unwrap();
        }
        let nic = &mut stack.adapter.device;
        nic.rx.append(&mut peer.device.tx);
        stack.poll(ms);
        peer.device.rx.append(&mut stack.adapter.device.tx);
        if sent && stack.sockets.get::<tcp::Socket>(stack.echo).is_listening() {
            break;
        }
    }
    assert!(stalled);
    assert_eq!(received.len(), data.len());
    assert_eq!(received, data);
    assert!(stack.sockets.get::<tcp::Socket>(stack.echo).is_listening());
}
