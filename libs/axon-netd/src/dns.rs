use super::Ipv4;
use alloc::vec::Vec;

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
