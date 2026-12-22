package axon.net @1;

enum IpAddr { V4(octets: [u8; 4]), V6(octets: [u8; 16]) }
struct SocketAddr { ip: IpAddr, port: u16 }
enum NetError { AddressInUse, Unreachable, Refused, TimedOut, Closed, NotFound, InvalidOption }
enum Shutdown { Read, Write, Both }
enum SocketOption { NoDelay(enabled: bool), ReceiveBuffer(size: u32), SendBuffer(size: u32) }
struct Datagram { peer: SocketAddr, data: bytes }
struct Route { network: IpAddr, prefix_len: u8, gateway: option<IpAddr> }
struct DnsRecord { address: IpAddr, ttl_seconds: u32 }
enum IoOp { Send(data: bytes), Receive(limit: u32) }
enum IoDone { Sent(length: u32), Received(data: bytes), Failed(error: NetError) }
resource Stream: channel<IoOp, IoDone>;

protocol Socket {
    @effect(write) connect(addr: SocketAddr, timeout_ms: u32) -> Result<Stream, NetError>;
    @effect(read) @idempotent local_addr() -> Result<SocketAddr, NetError>;
    @effect(write) listen(addr: SocketAddr, backlog: u32) -> Result<(), NetError>;
    @effect(write) accept(timeout_ms: u32) -> Result<Stream, NetError>;
    @effect(write) bind(addr: SocketAddr) -> Result<(), NetError>;
    @effect(write) send(datagram: Datagram) -> Result<u32, NetError>;
    @effect(read) recv(limit: u32) -> Result<Datagram, NetError>;
    @effect(write) shutdown(direction: Shutdown) -> Result<(), NetError>;
    @effect(write) set_option(value: SocketOption) -> Result<(), NetError>;
}

protocol Interface {
    @effect(read) @idempotent addresses() -> vec<IpAddr>;
    @effect(read) @idempotent routes() -> vec<Route>;
    @effect(read) @idempotent link_up() -> bool;
}

protocol Resolver {
    @effect(read) lookup(name: string) -> Result<vec<DnsRecord>, NetError>;
}
