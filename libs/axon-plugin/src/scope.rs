//! A colocated instance gets its own kernel budget. Its driver and private
//! disposal notification live outside that budget so cleanup can still run.
use crate::Host;
use axon_abi::{Handle, Status, scope_info::Quota, signals};
use axon_rt::executor::Reactor;
use axon_sys::OwnedHandle;

pub struct PluginScope {
    controller: OwnedHandle,
    notice: OwnedHandle,
    // A parent-owned Notification persists in its owner's effect journal
    // after the last handle closes. Retire that journal with this driver.
    _notice_scope: OwnedHandle,
}

impl PluginScope {
    pub fn new(parent: Handle, quota: Quota) -> Result<Self, Status> {
        // SAFETY: each successful creation returns a fresh local entry. The
        // scope is still private if either notification operation fails.
        unsafe {
            let controller = OwnedHandle::from_raw(axon_sys::scope_create(
                parent,
                quota.kernel_bytes,
                quota.objects,
                quota.handles,
                quota.phys_pages,
            )?);
            let control = OwnedHandle::from_raw(axon_sys::scope_create(parent, 64 << 10, 1, 0, 0)?);
            let notice = OwnedHandle::from_raw(axon_sys::notify_create(control.as_handle())?);
            axon_sys::scope_set_disposer(controller.as_handle(), notice.as_handle())?;
            Ok(Self {
                controller,
                notice,
                _notice_scope: control,
            })
        }
    }

    /// The supervisor needs a separate controller entry to request disposal.
    /// Never block the serving thread in scope_dispose while it owes an ACK.
    pub fn controller(&self) -> &OwnedHandle {
        &self.controller
    }

    /// Drive an applied plugin until an external supervisor requests teardown.
    /// Leave the private signal set: dropping this future during an async
    /// disposer must allow a retry without waiting for a second notification.
    pub async fn supervise<P>(&self, reactor: &Reactor, host: &mut Host<P>) -> Result<(), Status> {
        let stop = reactor.wait_signals(&self.notice, signals::DISPOSING);
        if host.context().is_disposed() {
            stop.await?;
        } else {
            host.run_until(stop)
                .await
                .map_err(|_| Status::BAD_STATE)??;
        }
        host.dispose_async().await.map_err(|_| Status::BAD_STATE)?;
        // SAFETY: the controller is still borrowed and the plugin's task
        // group and all user effects have finished. No blocking wait here.
        unsafe { axon_sys::scope_dispose_ack(self.controller.as_handle()) }
    }
}
