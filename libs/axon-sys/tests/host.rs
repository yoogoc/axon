#[test]
fn a_host_build_never_issues_an_axon_svc_to_the_host_kernel() {
    // SAFETY: the host backend cannot act on these deliberately invalid handles.
    unsafe {
        assert_eq!(
            axon_sys::vmo_create(axon_sys::Handle::INVALID, u64::MAX),
            Err(axon_sys::Status::NOT_SUPPORTED)
        );
        assert_eq!(
            axon_sys::vmo_read(axon_sys::Handle::INVALID, 0, 0, 0),
            Err(axon_sys::Status::NOT_SUPPORTED)
        );
        assert_eq!(
            axon_sys::vmo_write(axon_sys::Handle::INVALID, 0, 0, 0),
            Err(axon_sys::Status::NOT_SUPPORTED)
        );
        assert_eq!(
            axon_sys::vmo_clone(axon_sys::Handle::INVALID, axon_sys::Handle::INVALID, 0, 0),
            Err(axon_sys::Status::NOT_SUPPORTED)
        );
        assert_eq!(
            axon_sys::vmo_supply(axon_sys::Handle::INVALID, 0, 0, 0),
            Err(axon_sys::Status::NOT_SUPPORTED)
        );
        assert_eq!(
            axon_sys::vmar_map(
                axon_sys::Handle::INVALID,
                axon_sys::Handle::INVALID,
                0,
                0,
                0,
                0
            ),
            Err(axon_sys::Status::NOT_SUPPORTED)
        );
        assert_eq!(
            axon_sys::vmar_unmap(axon_sys::Handle::INVALID, 0, 0),
            Err(axon_sys::Status::NOT_SUPPORTED)
        );
        assert_eq!(
            axon_sys::vmar_protect(axon_sys::Handle::INVALID, 0, 0, 0),
            Err(axon_sys::Status::NOT_SUPPORTED)
        );
        assert_eq!(
            axon_sys::scope_dispose(axon_sys::Handle::INVALID, axon_sys::Instant(u64::MAX)),
            Err(axon_sys::Status::NOT_SUPPORTED)
        );
        assert_eq!(
            axon_sys::scope_set_disposer(axon_sys::Handle::INVALID, axon_sys::Handle::INVALID),
            Err(axon_sys::Status::NOT_SUPPORTED)
        );
        assert_eq!(
            axon_sys::scope_dispose_ack(axon_sys::Handle::INVALID),
            Err(axon_sys::Status::NOT_SUPPORTED)
        );
        assert_eq!(
            axon_sys::scope_info(axon_sys::Handle::INVALID, 0, 200),
            Err(axon_sys::Status::NOT_SUPPORTED)
        );
        assert_eq!(
            axon_sys::scope_create(axon_sys::Handle::INVALID, 0, 0, 0, 0),
            Err(axon_sys::Status::NOT_SUPPORTED)
        );
        assert_eq!(
            axon_sys::proc_bind_exception_port(
                axon_sys::Handle::INVALID,
                axon_sys::Handle::INVALID
            ),
            Err(axon_sys::Status::NOT_SUPPORTED)
        );
        assert_eq!(
            axon_sys::thread_resume_exception(axon_sys::Handle::INVALID, u64::MAX),
            Err(axon_sys::Status::NOT_SUPPORTED)
        );
        assert_eq!(
            axon_sys::proc_start(
                axon_sys::Handle::INVALID,
                axon_sys::Handle::INVALID,
                0,
                0,
                0,
                axon_sys::Handle::INVALID
            ),
            Err(axon_sys::Status::NOT_SUPPORTED)
        );
        assert_eq!(
            axon_sys::proc_create(axon_sys::Handle::INVALID, 0, 0, 0, 0, 0, 0),
            Err(axon_sys::Status::NOT_SUPPORTED)
        );
        assert_eq!(
            axon_sys::thread_create(axon_sys::Handle::INVALID, 0, 0),
            Err(axon_sys::Status::NOT_SUPPORTED)
        );
        assert_eq!(
            axon_sys::thread_start(axon_sys::Handle::INVALID, 0, 0, 0, 0),
            Err(axon_sys::Status::NOT_SUPPORTED)
        );
        assert_eq!(
            axon_sys::thread_read_state(axon_sys::Handle::INVALID, 1, 0, 288),
            Err(axon_sys::Status::NOT_SUPPORTED)
        );
        assert_eq!(
            axon_sys::thread_write_state(axon_sys::Handle::INVALID, 2, 0, 528),
            Err(axon_sys::Status::NOT_SUPPORTED)
        );
        assert_eq!(
            axon_sys::thread_kick(axon_sys::Handle::INVALID),
            Err(axon_sys::Status::NOT_SUPPORTED)
        );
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
