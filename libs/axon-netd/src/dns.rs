mod wire;
use super::Ipv4;
use alloc::{collections::VecDeque, string::String, vec::Vec};

/// A positive IN A or AAAA RRset. The TTL is the minimum across all records
/// and aliases used to resolve the question; never cache a partial RRset.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Answer {
    pub addresses: Vec<IpAddress>,
    pub ttl_seconds: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueryType {
    A,
    Aaaa,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IpAddress {
    V4([u8; 4]),
    V6([u8; 16]),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LookupError {
    InvalidName,
    Unreachable,
    Truncated,
    NotFound,
    Refused,
    TimedOut,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Name(String);

impl Name {
    pub fn parse(name: &str) -> Result<Self, LookupError> {
        let name = name.strip_suffix('.').unwrap_or(name);
        if name.len() > 253 || !name.split('.').all(|label| valid_label(label.as_bytes())) {
            return Err(LookupError::InvalidName);
        }
        Ok(Self(name.to_ascii_lowercase()))
    }
}

fn valid_label(label: &[u8]) -> bool {
    (1..=63).contains(&label.len())
        && !label.starts_with(b"-")
        && !label.ends_with(b"-")
        && label
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'-')
}

const CAPACITY: usize = 8;
const MAX_ADDRESSES: usize = 16;

struct Entry {
    name: Name,
    query_type: QueryType,
    answer: Answer,
    expires_ms: i64,
}

/// Positive DNS cache for one interface configuration. Time is monotonic.
#[derive(Default)]
pub struct Cache(VecDeque<Entry>);

impl Cache {
    pub fn clear(&mut self) {
        self.0.clear();
    }

    pub fn insert(&mut self, name: Name, query_type: QueryType, answer: &Answer, now_ms: i64) {
        self.0
            .retain(|e| !(e.name == name && e.query_type == query_type) && e.expires_ms > now_ms);
        if !(1..=MAX_ADDRESSES).contains(&answer.addresses.len())
            || !(1..=0x7fff_ffff).contains(&answer.ttl_seconds)
        {
            return;
        }
        if self.0.len() == CAPACITY {
            self.0.pop_front();
        }
        self.0.push_back(Entry {
            name,
            query_type,
            answer: answer.clone(),
            expires_ms: now_ms.saturating_add(i64::from(answer.ttl_seconds) * 1000),
        });
    }

    pub fn lookup(&mut self, name: &Name, query_type: QueryType, now_ms: i64) -> Option<Answer> {
        self.0.retain(|e| e.expires_ms > now_ms);
        let index = self
            .0
            .iter()
            .position(|e| &e.name == name && e.query_type == query_type)?;
        let entry = self.0.remove(index)?;
        let mut answer = entry.answer.clone();
        let remaining = entry.expires_ms.saturating_sub(now_ms) / 1000;
        answer.ttl_seconds = remaining.min(i64::from(answer.ttl_seconds)) as u32;
        self.0.push_back(entry);
        Some(answer)
    }
}

// Static records are separate from the interface's expiring network cache.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DnsRecord {
    pub name: &'static str,
    pub address: Ipv4,
    pub ttl: u32,
}

#[derive(Default)]
pub struct Resolver {
    records: Vec<DnsRecord>,
}
impl Resolver {
    pub const fn new() -> Self {
        Self {
            records: Vec::new(),
        }
    }
    pub fn insert(&mut self, record: DnsRecord) {
        if let Some(existing) = self.records.iter_mut().find(|r| r.name == record.name) {
            *existing = record;
        } else {
            self.records.push(record);
        }
    }
    pub fn lookup(&self, name: &str) -> Option<DnsRecord> {
        self.records.iter().copied().find(|r| r.name == name)
    }
    pub fn clear(&mut self) {
        self.records.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    #[test]
    fn names_and_cache_are_bounded_and_age_whole_rrsets() {
        use alloc::{format, vec};
        for invalid in [
            "",
            ".",
            "a..",
            "a..b",
            "-a",
            "a-",
            "a/b",
            "é",
            "a\0b",
            &"a".repeat(64),
            &"a.".repeat(128),
        ] {
            assert_eq!(Name::parse(invalid), Err(LookupError::InvalidName));
        }
        let mut cache = Cache::default();
        let name = Name::parse("Example.TEST.").unwrap();
        let mut answer = Answer {
            addresses: vec![IpAddress::V4([192, 0, 2, 1]), IpAddress::V4([192, 0, 2, 2])],
            ttl_seconds: 2,
        };
        cache.insert(name.clone(), QueryType::A, &answer, 100);
        assert_eq!(
            cache.lookup(&Name::parse("example.test").unwrap(), QueryType::A, 100),
            Some(answer.clone())
        );
        assert_eq!(
            cache.lookup(&name, QueryType::A, 1100).unwrap().ttl_seconds,
            1
        );
        assert_eq!(
            cache.lookup(&name, QueryType::A, 2099).unwrap().ttl_seconds,
            0
        );
        assert_eq!(cache.lookup(&name, QueryType::A, 2100), None);
        let key = |i| Name::parse(&format!("host-{i}.test")).unwrap();
        for i in 0..CAPACITY {
            cache.insert(key(i), QueryType::A, &answer, 3000);
        }
        assert!(cache.lookup(&key(0), QueryType::A, 3000).is_some());
        cache.insert(name.clone(), QueryType::A, &answer, 3000);
        assert!(cache.lookup(&key(1), QueryType::A, 3000).is_none());
        assert!(cache.lookup(&key(0), QueryType::A, 3000).is_some());
        answer.ttl_seconds = 0;
        cache.insert(name.clone(), QueryType::A, &answer, 3001);
        assert!(cache.lookup(&name, QueryType::A, 3001).is_none());
        cache.clear();
        assert!(cache.lookup(&key(0), QueryType::A, 3001).is_none());
    }

    #[test]
    fn keeps_a_and_aaaa_cache_entries_independent() {
        let name = Name::parse("example.test").unwrap();
        let v4 = Answer {
            addresses: vec![IpAddress::V4([192, 0, 2, 1])],
            ttl_seconds: 30,
        };
        let v6 = Answer {
            addresses: vec![IpAddress::V6([
                0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
            ])],
            ttl_seconds: 60,
        };
        let mut cache = Cache::default();
        cache.insert(name.clone(), QueryType::A, &v4, 100);
        cache.insert(name.clone(), QueryType::Aaaa, &v6, 100);
        assert_eq!(cache.lookup(&name, QueryType::A, 100), Some(v4.clone()));
        assert_eq!(cache.lookup(&name, QueryType::Aaaa, 100), Some(v6.clone()));
        assert_eq!(cache.lookup(&name, QueryType::A, 100), Some(v4));
        assert_eq!(cache.lookup(&name, QueryType::Aaaa, 100), Some(v6));
    }

    #[test]
    fn caches_and_replaces_dns_records() {
        let mut resolver = Resolver::new();
        resolver.insert(DnsRecord {
            name: "example.test",
            address: Ipv4 {
                octets: [192, 0, 2, 1],
            },
            ttl: 60,
        });
        assert_eq!(resolver.lookup("example.test").unwrap().ttl, 60);
        resolver.insert(DnsRecord {
            name: "example.test",
            address: Ipv4 {
                octets: [192, 0, 2, 2],
            },
            ttl: 30,
        });
        assert_eq!(
            resolver.lookup("example.test").unwrap().address.octets,
            [192, 0, 2, 2]
        );
    }
}
