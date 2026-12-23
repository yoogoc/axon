//! A separate smoltcp endpoint on the isolated Ethernet link. Only TCP goes
//! through the IP device; the existing responder owns ARP and all UDP traffic.
use super::{Counts, GUEST, MAC, Result, SERVER};
use smoltcp::{
    iface::{Config, Interface, SocketSet},
    phy::{self, Device, DeviceCapabilities, Medium},
    socket::{Socket, tcp},
    time::Instant,
    wire::{
        self, EthernetFrame, EthernetProtocol, EthernetRepr, HardwareAddress, IpCidr, Ipv4Packet,
        TcpPacket,
    },
};
use std::time::{Duration, Instant as Clock};

pub(super) struct Peer {
    start: Clock,
    iface: Interface,
    device: Link,
    sockets: SocketSet<'static>,
    greeting_sent: bool,
}

fn socket() -> tcp::Socket<'static> {
    let buffer = || tcp::SocketBuffer::new(vec![0; 512]);
    tcp::Socket::new(buffer(), buffer())
}

fn listener() -> tcp::Socket<'static> {
    let mut socket = socket();
    socket.listen((SERVER, 19003)).expect("fresh listener");
    socket
}

impl Peer {
    pub(super) fn new() -> Self {
        let mut device = Link::default();
        let mut iface =
            Interface::new(Config::new(HardwareAddress::Ip), &mut device, Instant::ZERO);
        iface.update_ip_addrs(|addrs| addrs.push(IpCidr::new(SERVER.into(), 24)).unwrap());
        let mut sockets = SocketSet::new(Vec::new());
        sockets.add(listener());
        Self {
            start: Clock::now(),
            iface,
            device,
            sockets,
            greeting_sent: false,
        }
    }

    pub(super) fn receive(
        &mut self,
        eth: EthernetRepr,
        ip: Ipv4Packet<&[u8]>,
        counts: &mut Counts,
    ) -> wire::Result<()> {
        let segment = TcpPacket::new_checked(ip.payload())?;
        if !ip.verify_checksum() || !segment.verify_checksum(&GUEST.into(), &SERVER.into()) {
            return Err(wire::Error);
        }
        if segment.syn() && !segment.ack() {
            *counts.tcp_syn.entry(segment.dst_port()).or_default() += 1;
        }
        // Let smoltcp reset closed ports (including 19004), but black-hole 19005.
        if segment.dst_port() != 19005 {
            self.device.destination = eth.dst_addr;
            self.device.input = Some(ip.into_inner().to_vec());
        }
        Ok(())
    }

    pub(super) fn connect(&mut self, eth: EthernetRepr) -> wire::Result<()> {
        self.device.destination = eth.dst_addr;
        let mut client = socket();
        client
            .connect(self.iface.context(), (GUEST, 19007), (SERVER, 19006))
            .map_err(|_| wire::Error)?;
        self.sockets.add(client);
        Ok(())
    }

    fn now(&self) -> Instant {
        Instant::ZERO + self.start.elapsed().into()
    }

    pub(super) fn delay(&mut self) -> Option<Duration> {
        self.iface
            .poll_delay(self.now(), &self.sockets)
            .map(Into::into)
    }

    pub(super) fn poll(&mut self, counts: &mut Counts) -> Result<Vec<Vec<u8>>> {
        let now = self.now();
        self.iface
            .poll_ingress_single(now, &mut self.device, &mut self.sockets);
        let mut listening = false;
        let mut finished = Vec::new();
        for (handle, entry) in self.sockets.iter_mut() {
            let Socket::Tcp(socket) = entry else {
                unreachable!()
            };
            if socket.is_listening() {
                listening = true;
            } else if !socket.is_open() {
                finished.push(handle);
            } else if socket.may_send() {
                if socket.local_endpoint().unwrap().port == 19003 {
                    if received(socket, [0, 255, 65, 88])? {
                        send(socket, &[88, 65, 255, 0])?;
                        socket.close();
                        counts.tcp_exchanges += 1;
                    }
                } else {
                    if !self.greeting_sent {
                        send(socket, &[71, 0, 255])?;
                        self.greeting_sent = true;
                    }
                    if received(socket, [8, 9])? {
                        socket.close();
                        counts.tcp_accepts += 1;
                    }
                }
            } else if socket.can_recv() {
                return Err("unexpected TCP data after exchange".into());
            }
        }
        // Finish ACKing a FIN before recycling that socket. Keep a listener
        // available even while a previous connection is still closing.
        self.iface
            .poll_egress(now, &mut self.device, &mut self.sockets);
        for handle in finished {
            self.sockets.remove(handle);
        }
        if !listening {
            self.sockets.add(listener());
        }
        Ok(std::mem::take(&mut self.device.output))
    }
}

fn received<const N: usize>(socket: &mut tcp::Socket, expected: [u8; N]) -> Result<bool> {
    // The request can span multiple segments. Leave a partial prefix queued.
    let mut bytes = [0; N];
    let n = socket
        .peek_slice(&mut bytes)
        .map_err(|_| "TCP peek failed")?;
    if socket.recv_queue() > N || bytes[..n] != expected[..n] {
        return Err(format!(
            "unexpected TCP payload: {:?}, expected {expected:?}",
            &bytes[..n]
        )
        .into());
    }
    if n < N {
        if socket.state() == tcp::State::CloseWait {
            return Err("short TCP payload before FIN".into());
        }
        return Ok(false);
    }
    socket
        .recv_slice(&mut bytes)
        .map_err(|_| "TCP receive failed")?;
    Ok(true)
}

fn send(socket: &mut tcp::Socket, bytes: &[u8]) -> Result<()> {
    if socket.send_slice(bytes) != Ok(bytes.len()) {
        return Err("TCP peer could not queue payload".into());
    }
    Ok(())
}

#[derive(Default)]
struct Link {
    destination: wire::EthernetAddress,
    input: Option<Vec<u8>>,
    output: Vec<Vec<u8>>,
}

struct Rx(Vec<u8>);

impl phy::RxToken for Rx {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(&self.0)
    }
}

impl phy::TxToken for &mut Link {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let eth = EthernetRepr {
            src_addr: MAC,
            dst_addr: self.destination,
            ethertype: EthernetProtocol::Ipv4,
        };
        let mut bytes = vec![0; eth.buffer_len() + len];
        let mut frame = EthernetFrame::new_unchecked(&mut bytes[..]);
        eth.emit(&mut frame);
        let result = f(frame.payload_mut());
        self.output.push(bytes);
        result
    }
}

impl Device for Link {
    type RxToken<'a> = Rx;
    type TxToken<'a> = &'a mut Self;

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ip;
        caps.max_transmission_unit = 1500;
        caps
    }

    fn receive(&mut self, _: Instant) -> Option<(Rx, &mut Self)> {
        Some((Rx(self.input.take()?), self))
    }

    fn transmit(&mut self, _: Instant) -> Option<&mut Self> {
        Some(self)
    }
}

#[cfg(test)]
mod tests {
    use super::super::respond;
    use super::*;
    use smoltcp::wire::{IpProtocol, Ipv4Repr, UdpPacket, UdpRepr};

    #[test]
    fn isolated_tcp_exchanges() {
        let mut peer = Peer::new();
        let mut counts = Counts::default();
        let mut link = Link {
            destination: MAC,
            ..Link::default()
        };
        let mut guest = Interface::new(Config::new(HardwareAddress::Ip), &mut link, Instant::ZERO);
        guest.update_ip_addrs(|addrs| addrs.push(IpCidr::new(GUEST.into(), 24)).unwrap());
        let mut sockets = SocketSet::new(Vec::new());
        let handle = sockets.add(socket());
        let mut pump = |sockets: &mut SocketSet<'_>, guest: &mut Interface| {
            guest.poll_egress(Instant::ZERO, &mut link, sockets);
            for packet in std::mem::take(&mut link.output) {
                assert!(respond(&packet, &mut counts, &mut peer).unwrap().is_none());
                for reply in peer.poll(&mut counts).unwrap() {
                    let frame = EthernetFrame::new_checked(&reply[..]).unwrap();
                    link.input = Some(frame.payload().to_vec());
                    guest.poll_ingress_single(Instant::ZERO, &mut link, sockets);
                }
            }
        };
        for port in [49152, 49153] {
            sockets
                .get_mut::<tcp::Socket>(handle)
                .connect(guest.context(), (SERVER, 19003), port)
                .unwrap();
            pump(&mut sockets, &mut guest);
            send(sockets.get_mut(handle), &[0, 255, 65, 88]).unwrap();
            pump(&mut sockets, &mut guest);
            let client = sockets.get_mut::<tcp::Socket>(handle);
            assert!(received(client, [88, 65, 255, 0]).unwrap());
            assert_eq!(client.state(), tcp::State::CloseWait);
            client.close();
            pump(&mut sockets, &mut guest);
        }
        for (port, state) in [(19004, tcp::State::Closed), (19005, tcp::State::SynSent)] {
            sockets
                .get_mut::<tcp::Socket>(handle)
                .connect(guest.context(), (SERVER, port), 49154)
                .unwrap();
            pump(&mut sockets, &mut guest);
            assert_eq!(sockets.get::<tcp::Socket>(handle).state(), state);
        }
        assert_eq!(counts.tcp_syn, [(19003, 2), (19004, 1), (19005, 1)].into());
        assert_eq!(counts.tcp_exchanges, 2);
    }

    #[test]
    fn udp_trigger_starts_one_connection() {
        let mut peer = Peer::new();
        let mut counts = Counts::default();
        let mut link = Link {
            destination: MAC,
            ..Link::default()
        };
        let udp = UdpRepr {
            src_port: 19001,
            dst_port: 19006,
        };
        let ip = Ipv4Repr {
            src_addr: GUEST,
            dst_addr: SERVER,
            next_header: IpProtocol::Udp,
            payload_len: udp.header_len() + 1,
            hop_limit: 64,
        };
        let sums = phy::ChecksumCapabilities::default();
        phy::TxToken::consume(&mut link, ip.buffer_len() + ip.payload_len, |buf| {
            let mut packet = Ipv4Packet::new_unchecked(buf);
            ip.emit(&mut packet, &sums);
            udp.emit(
                &mut UdpPacket::new_unchecked(packet.payload_mut()),
                &GUEST.into(),
                &SERVER.into(),
                1,
                |out| out[0] = 1,
                &sums,
            );
        });
        let trigger = link.output.pop().unwrap();
        assert!(respond(&trigger, &mut counts, &mut peer).unwrap().is_none());
        assert!(respond(&trigger, &mut counts, &mut peer).is_err());
        let mut guest = Interface::new(Config::new(HardwareAddress::Ip), &mut link, Instant::ZERO);
        guest.update_ip_addrs(|addrs| addrs.push(IpCidr::new(GUEST.into(), 24)).unwrap());
        let mut sockets = SocketSet::new(Vec::new());
        let handle = sockets.add(socket());
        sockets
            .get_mut::<tcp::Socket>(handle)
            .listen(19007)
            .unwrap();
        for _ in 0..3 {
            for reply in peer.poll(&mut counts).unwrap() {
                let frame = EthernetFrame::new_checked(&reply[..]).unwrap();
                link.input = Some(frame.payload().to_vec());
                guest.poll_ingress_single(Instant::ZERO, &mut link, &mut sockets);
            }
            let server = sockets.get_mut::<tcp::Socket>(handle);
            if server.can_recv() {
                assert!(received(server, [71, 0, 255]).unwrap());
                send(server, &[8, 9]).unwrap();
            }
            guest.poll_egress(Instant::ZERO, &mut link, &mut sockets);
            for frame in link.output.drain(..) {
                assert!(respond(&frame, &mut counts, &mut peer).unwrap().is_none());
            }
        }
        assert_eq!(
            sockets.get::<tcp::Socket>(handle).state(),
            tcp::State::CloseWait
        );
        assert_eq!(
            (counts.application, counts.tcp_triggers, counts.tcp_accepts),
            (0, 1, 1)
        );
        assert!(counts.tcp_syn.is_empty());
    }
}
