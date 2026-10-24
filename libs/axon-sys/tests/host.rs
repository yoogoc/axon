#[test]
fn a_host_build_never_issues_an_axon_svc_to_the_host_kernel() {
    // SAFETY: the host backend cannot act on these deliberately invalid handles.
    unsafe {
        assert_eq!(
            axon_sys::thread_exit(),
            Err(axon_sys::Status::NOT_SUPPORTED)
        );
        assert_eq!(axon_sys::clock_get(), Err(axon_sys::Status::NOT_SUPPORTED));
        assert_eq!(
            axon_sys::handle_dup(axon_sys::Handle::INVALID),
            Err(axon_sys::Status::NOT_SUPPORTED)
        );
        assert_eq!(
            axon_sys::handle_close(axon_sys::Handle::INVALID),
            Err(axon_sys::Status::NOT_SUPPORTED)
        );
        assert_eq!(
            axon_sys::handle_revoke(axon_sys::Handle::INVALID),
            Err(axon_sys::Status::NOT_SUPPORTED)
        );
    }
}
