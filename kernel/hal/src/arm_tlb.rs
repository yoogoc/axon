//! ARM stage-1 user invalidation selection, also checked on the host. No TTL
//! hint or leaf-only operation is used: descriptor changes include walk caches.
use crate::paging::{Asid, VRange};

pub const MAX_PAGE_INVALIDATIONS: u64 = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Plan {
    Publish,
    Pages { first_operand: u64, count: u16 },
    Asid { operand: u64 },
    All,
}

/// Raw PageTable::activate permits more than one ASID for a root. Remember that
/// history conservatively until a managed domain supplies a stronger lifetime
/// protocol; invalidating only its most recently installed ASID is insufficient.
#[derive(Default)]
pub struct UserHistory {
    first: Option<Asid>,
    multiple: bool,
}
impl UserHistory {
    pub fn activated(&mut self, asid: Asid) {
        if self.first.is_some_and(|previous| previous != asid) {
            self.multiple = true;
        }
        self.first.get_or_insert(asid);
    }

    pub fn plan(&self, range: VRange) -> Plan {
        let Some(asid) = self.first else {
            return Plan::Publish;
        };
        if range.start == range.end {
            return Plan::Publish;
        }
        if self.multiple {
            return Plan::All;
        }
        for_asid(asid, range)
    }
}

/// Select maintenance for one managed hardware tag. Its software generation
/// may be old, but an extra flush of a recycled inactive tag is harmless.
pub fn for_asid(asid: Asid, range: VRange) -> Plan {
    if range.start == range.end {
        return Plan::Publish;
    }
    let operand = u64::from(asid) << 48;
    // The current engine accepts 48-bit user VAs. Its whole-tree sentinel,
    // reversed/unknown spans and large ranges require a complete ASID flush.
    if range.start > range.end || range.end > 1 << 48 {
        return Plan::Asid { operand };
    }
    let first_page = range.start >> 12;
    let last_page = (range.end - 1) >> 12;
    let pages = last_page - first_page + 1;
    if pages > MAX_PAGE_INVALIDATIONS {
        Plan::Asid { operand }
    } else {
        Plan::Pages {
            first_operand: operand | first_page,
            count: pages as u16,
        }
    }
}
