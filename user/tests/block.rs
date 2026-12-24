#[allow(dead_code)]
#[path = "../src/block_wire.rs"]
mod block_wire;
use block_wire::*;

#[test]
fn write_authority_is_fixed_at_process_start() {
    for request in [header(WRITE, 520), header(FLUSH, 0)] {
        assert!(permits(JOURNAL, request));
        assert!(!permits(PROTOCOL, request));
        assert!(!permits(0, request));
    }
    for protocol in [PROTOCOL, JOURNAL] {
        assert!(permits(protocol, header(READ, 12)));
        assert!(permits(protocol, header(COLLECT, 0)));
        assert!(!permits(protocol, header(START, 16)));
        assert!(!permits(protocol, header(WRITE, 519)));
        assert!(!permits(protocol, header(FLUSH, 1)));
    }
}
