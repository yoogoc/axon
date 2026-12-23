//! Weak VMO mapping registrations. Revocation calls never hold the VMO lock.
use crate::vmo::Vmo;
use axon_hal::frame::FrameSource;
use axon_kmem::accounted::BlockAllocator;
use axon_object::scope::ScopedWeak;
use core::ops::Range;

pub(crate) trait MappingRevoke: Send + Sync {
    fn revoke(&self);
    /// Complete PTE removal/TLB invalidation for this VMO byte range. Keep the
    /// logical mapping registered. Called with no VMO state lock held.
    fn invalidate(&self, range: Range<u64>);
}
type AliasRegistration<A, F> = (ScopedWeak<crate::pager::Pager<A, F>, A>, u64);
pub(crate) struct MappingRegistration<A: BlockAllocator + Send + Sync + 'static, S: FrameSource> {
    pub vmo: ScopedWeak<Vmo<A, S>, A>,
    pub id: u64,
    pub alias: Option<AliasRegistration<A, S::Frame>>,
}
impl<A: BlockAllocator + Send + Sync + 'static, S: FrameSource> Drop for MappingRegistration<A, S> {
    fn drop(&mut self) {
        if let Some((pager, id)) = &self.alias
            && let Some(pager) = pager.upgrade()
        {
            pager.unregister_alias(*id);
        }
        if let Some(vmo) = self.vmo.upgrade() {
            vmo.unregister_mapping(self.id);
        }
    }
}
