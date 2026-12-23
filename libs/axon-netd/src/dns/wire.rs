//! Use smoltcp's wire types rather than its address-only DNS socket so the
//! resolver can retain the response TTL and bind answers to the question.
use super::{Answer, IpAddress, LookupError, MAX_ADDRESSES, Name, QueryType, valid_label};
use alloc::{string::String, vec, vec::Vec};
use smoltcp::wire::{
    DnsFlags, DnsOpcode, DnsPacket, DnsQueryType, DnsQuestion, DnsRcode, DnsRecord, DnsRecordData,
    DnsRepr,
};

fn expand(packet: &DnsPacket<&[u8]>, bytes: &[u8]) -> Option<Name> {
    let mut name = String::new();
    for label in packet.parse_name(bytes) {
        let label = label.ok()?;
        if !valid_label(label) || name.len() + usize::from(!name.is_empty()) + label.len() > 253 {
            return None;
        }
        if !name.is_empty() {
            name.push('.');
        }
        name.push_str(core::str::from_utf8(label).ok()?);
    }
    name.make_ascii_lowercase();
    (!name.is_empty()).then_some(Name(name))
}

impl Name {
    pub fn query(&self, id: u16, query_type: QueryType) -> Vec<u8> {
        let mut name = Vec::with_capacity(self.0.len() + 2);
        for label in self.0.split('.') {
            name.push(label.len() as u8);
            name.extend_from_slice(label.as_bytes());
        }
        name.push(0);
        let repr = DnsRepr {
            transaction_id: id,
            opcode: DnsOpcode::Query,
            flags: DnsFlags::RECURSION_DESIRED,
            question: DnsQuestion {
                name: &name,
                type_: match query_type {
                    QueryType::A => DnsQueryType::A,
                    QueryType::Aaaa => DnsQueryType::Aaaa,
                },
            },
        };
        let mut bytes = vec![0; repr.buffer_len()];
        repr.emit(&mut DnsPacket::new_unchecked(&mut bytes[..]));
        bytes
    }

    /// `None` means ignore a malformed or unrelated datagram, not NXDOMAIN.
    /// The caller separately checks both UDP endpoints.
    pub fn response(
        &self,
        id: u16,
        query_type: QueryType,
        bytes: &[u8],
    ) -> Option<Result<Answer, LookupError>> {
        let packet = DnsPacket::new_checked(bytes).ok()?;
        if bytes.len() > 512
            || packet.transaction_id() != id
            || packet.opcode() != DnsOpcode::Query
            || !packet.flags().contains(DnsFlags::RESPONSE)
            || packet.question_count() != 1
        {
            return None;
        }
        let (answers, question) = DnsQuestion::parse(packet.payload()).ok()?;
        let expected_type = match query_type {
            QueryType::A => DnsQueryType::A,
            QueryType::Aaaa => DnsQueryType::Aaaa,
        };
        if question.type_ != expected_type || expand(&packet, question.name)? != *self {
            return None;
        }
        if packet.flags().contains(DnsFlags::TRUNCATED) {
            return Some(Err(LookupError::Truncated));
        }
        match packet.rcode() {
            DnsRcode::NoError => (),
            DnsRcode::NXDomain => return Some(Err(LookupError::NotFound)),
            DnsRcode::Refused => return Some(Err(LookupError::Refused)),
            _ => return Some(Err(LookupError::Unreachable)),
        }
        let mut owner = self.clone();
        let mut addresses = Vec::new();
        let mut ttl_seconds = u32::MAX;
        // Bounded rescans allow out-of-order CNAME targets without allocating
        // storage proportional to an untrusted record count.
        for _ in 0..=8 {
            let mut next = None;
            let mut rest = answers;
            for _ in 0..packet.answer_record_count() {
                let record;
                (rest, record) = DnsRecord::parse(rest).ok()?;
                if expand(&packet, record.name)? != owner {
                    continue;
                }
                match record.data {
                    DnsRecordData::A(ip) if query_type == QueryType::A => {
                        let address = IpAddress::V4(ip.octets());
                        if !addresses.contains(&address) {
                            if addresses.len() == MAX_ADDRESSES {
                                return Some(Err(LookupError::Unreachable));
                            }
                            addresses.push(address);
                        }
                    }
                    DnsRecordData::Aaaa(ip) if query_type == QueryType::Aaaa => {
                        let address = IpAddress::V6(ip.octets());
                        if !addresses.contains(&address) {
                            if addresses.len() == MAX_ADDRESSES {
                                return Some(Err(LookupError::Unreachable));
                            }
                            addresses.push(address);
                        }
                    }
                    DnsRecordData::Cname(data) if next.is_none() => {
                        next = Some(expand(&packet, data)?)
                    }
                    DnsRecordData::Cname(_) => return None,
                    _ => continue,
                }
                // RFC 2181 section 8: an MSB-set TTL must be treated as zero.
                ttl_seconds = ttl_seconds.min(if record.ttl > i32::MAX as u32 {
                    0
                } else {
                    record.ttl
                });
            }
            if let Some(alias) = next {
                if !addresses.is_empty() {
                    return None;
                }
                owner = alias;
            } else if addresses.is_empty() {
                return Some(Err(LookupError::NotFound));
            } else {
                return Some(Ok(Answer {
                    addresses,
                    ttl_seconds,
                }));
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const A: &[u8] = &[0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4, 192, 0, 2, 1];
    const AAAA: &[u8] = &[
        0xc0, 12, 0, 28, 0, 1, 0, 0, 0, 60, 0, 16, 0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0,
        0, 0, 0, 1,
    ];

    #[test]
    fn checks_identity_and_rejects_partial_or_cyclic_answers() {
        let name = Name::parse("AX.Test.").unwrap();
        let mut msg = name.query(123, QueryType::A);
        assert_eq!(&msg[12..], b"\x02ax\x04test\0\0\x01\0\x01");
        msg[2] = 0x81;
        msg[7] = 1;
        msg.extend_from_slice(A);
        for n in 0..msg.len() {
            assert_eq!(name.response(123, QueryType::A, &msg[..n]), None);
        }
        assert_eq!(name.response(122, QueryType::A, &msg), None);
        assert_eq!(
            Name::parse("ay.test")
                .unwrap()
                .response(123, QueryType::A, &msg),
            None
        );
        assert_eq!(
            name.response(123, QueryType::A, &msg)
                .unwrap()
                .unwrap()
                .ttl_seconds,
            60
        );
        msg[3] = 3;
        assert_eq!(
            name.response(123, QueryType::A, &msg),
            Some(Err(LookupError::NotFound))
        );
        msg[3] = 0;
        msg[2] |= 2;
        assert_eq!(
            name.response(123, QueryType::A, &msg),
            Some(Err(LookupError::Truncated))
        );
        msg[2] = 0x81;
        let start = msg.len() - A.len();
        msg[start + 1] = start as u8;
        assert_eq!(name.response(123, QueryType::A, &msg), None);
    }

    #[test]
    fn requests_tcp_for_a_truncated_response() {
        let name = Name::parse("ax.test").unwrap();
        let mut msg = name.query(123, QueryType::A);
        msg[2] = 0x83;
        assert_eq!(
            name.response(123, QueryType::A, &msg),
            Some(Err(LookupError::Truncated))
        );
    }

    #[test]
    fn parses_aaaa_and_keeps_record_types_separate() {
        let name = Name::parse("v6.test").unwrap();
        let mut msg = name.query(9, QueryType::Aaaa);
        msg[2] = 0x81;
        msg[7] = 1;
        msg.extend_from_slice(AAAA);
        assert_eq!(
            name.response(9, QueryType::Aaaa, &msg),
            Some(Ok(Answer {
                addresses: vec![IpAddress::V6([
                    0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ])],
                ttl_seconds: 60,
            }))
        );
        assert_eq!(name.response(9, QueryType::A, &msg), None);
    }

    #[test]
    fn follows_aaaa_aliases_and_uses_shortest_ttl() {
        let name = Name::parse("ax.test").unwrap();
        let mut msg = name.query(2, QueryType::Aaaa);
        msg[2] = 0x81;
        msg[7] = 2;
        msg.extend_from_slice(&[
            0xc0, 12, 0, 5, 0, 1, 0, 0, 0, 9, 0, 9, 2, b'o', b'k', 4, b't', b'e', b's', b't', 0,
        ]);
        msg.extend_from_slice(&[
            2, b'o', b'k', 4, b't', b'e', b's', b't', 0, 0, 28, 0, 1, 0, 0, 0, 4, 0, 16, 0x20,
            0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
        ]);
        assert_eq!(
            name.response(2, QueryType::Aaaa, &msg),
            Some(Ok(Answer {
                addresses: vec![IpAddress::V6([
                    0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ])],
                ttl_seconds: 4,
            }))
        );
    }

    #[test]
    fn follows_only_matching_aliases_and_uses_shortest_ttl() {
        let name = Name::parse("ax.test").unwrap();
        let mut msg = name.query(1, QueryType::A);
        msg[2] = 0x81;
        msg[7] = 4;
        msg.extend_from_slice(b"\x02no\xc0\x0f");
        msg.extend_from_slice(&A[2..]);
        for last in [2, 3] {
            msg.extend_from_slice(b"\x02ok\xc0\x0f");
            msg.extend_from_slice(&A[2..15]);
            msg.push(last);
        }
        msg.extend_from_slice(&[
            0xc0, 12, 0, 5, 0, 1, 0, 0, 0, 9, 0, 5, 2, b'o', b'k', 0xc0, 15,
        ]);
        assert_eq!(
            name.response(1, QueryType::A, &msg),
            Some(Ok(Answer {
                addresses: vec![IpAddress::V4([192, 0, 2, 2]), IpAddress::V4([192, 0, 2, 3])],
                ttl_seconds: 9,
            }))
        );
    }
}
