use axon_ktest_macros::ktest;

#[ktest]
fn buddy_split_merge() {
    axon_hal::mmu::frame_self_test();
}
#[ktest]
fn page_table_permissions() {
    let (write, execute) = axon_hal::mmu::self_test();
    assert_ne!(write, 0);
    assert_ne!(execute, 0);
}
#[ktest]
fn user_tables_scope_accounting_and_hardware_permissions() {
    crate::user_table_test::run();
}
#[ktest]
fn user_tlb_live_permissions_and_targeted_invalidation() {
    crate::user_table_test::live_tlb();
}
#[ktest]
fn managed_asids_switch_roll_over_and_retire_roots() {
    crate::user_table_test::asids();
}
#[ktest]
fn user_copy_bounds_permissions_and_exception_fixups() {
    crate::user_table_test::user_copy();
}
#[ktest]
fn el0_context_svc_faults_and_interrupt_return() {
    crate::user_table_test::el0();
}
#[ktest]
fn anonymous_vmo_lazy_pages_and_scope_reclamation() {
    crate::vmo_test::run();
}

#[ktest]
fn cow_vmo_snapshots_collapse_and_scope_reclamation() {
    crate::vmo_test::cow();
}

#[ktest]
fn vmar_intervals_placement_and_scope_reclamation() {
    crate::region_map_test::run();
}

#[ktest]
fn nested_vmar_scope_and_vmo_mapping_revocation() {
    crate::vmar_test::run();
}
#[ktest]
fn vmar_faults_cow_and_hardware_revocation() {
    crate::vmar_test::faults();
}
#[ktest]
fn vmar_partial_ranges_and_hardware_permissions() {
    crate::vmar_test::ranges::run();
}
#[ktest]
fn vmar_owned_el0_faults_syscall_and_retirement() {
    crate::vmar_test::execution::run();
}
#[ktest]
fn vmar_owned_user_copy_permissions_faults_and_retirement() {
    crate::vmar_test::copy::run();
}
#[ktest]
fn process_scope_owned_resources_and_termination() {
    crate::process_test::run();
}
#[ktest]
fn scoped_scheduler_prepare_cancel_start_and_reap() {
    crate::sched::prepared_self_test();
}
#[ktest]
fn thread_objects_el0_kick_stop_and_scope_reaping() {
    crate::thread_test::run();
}
#[ktest]
fn user_thread_create_syscall_names_paging_and_publication_rollback() {
    crate::user_test::create_test();
}
#[ktest]
fn user_process_create_syscall_quota_paging_and_atomic_handles() {
    crate::user_test::process_create_test();
}
#[ktest]
fn user_process_start_syscall_bootstrap_transfer_and_rollback() {
    crate::user_test::process_start_test();
}

#[ktest]
fn user_exception_syscalls_binding_recovery_and_supervisor_loss() {
    crate::user_test::supervision_test();
}
#[ktest]
fn user_scope_create_syscall_quota_rollback_and_nested_ownership() {
    crate::user_test::scope_create_test();
}
#[ktest]
fn user_scope_info_and_disposer_syscalls_lifecycle_and_paging_retry() {
    crate::user_test::scope_info_test();
}
#[ktest]
fn user_scope_grace_executes_existing_resources_and_acknowledges_self() {
    crate::user_test::grace_test();
}
#[ktest]
fn user_scope_dispose_waits_for_reclamation_and_cancels_without_owning_work() {
    crate::user_test::dispose_test();
}
#[ktest]
fn user_scope_process_tree_reclaims_thousand_objects_mappings_and_handles() {
    crate::user_test::scope_tree_test();
}
#[ktest]
fn user_futex_wait_wake_requeue() {
    crate::user_test::futex_test();
}
#[ktest]
fn user_slot_rebind_during_call() {
    crate::user_test::slot_test();
}
#[ktest]
fn user_channel_mapping_doorbell_and_close() {
    crate::user_test::channel_test();
}
#[ktest]
fn user_notification_port_wait_and_close() {
    crate::user_test::port_test();
}
#[ktest]
fn user_endpoint_authority_and_publication() {
    crate::user_test::ipc_test();
}
#[ktest]
fn user_vmo_create_scope_authority_lazy_pages_and_atomic_publication() {
    crate::user_test::vmo_create_test();
}
#[ktest]
fn user_dma_contiguous_pin_copyout_retry_and_reclamation() {
    crate::user_test::dma_test();
}
#[ktest]
fn user_pager_request_routing_supply_retry_fail_and_port_close() {
    crate::user_test::pager_test();
}
#[ktest]
fn user_vmo_read_write_round_trip_rights_bounds_and_error_cases() {
    crate::user_test::vmo_read_write_test();
}
#[ktest]
fn user_vmar_map_and_protect_enforce_vmo_grant_ceilings() {
    crate::user_test::vmar_test();
}
#[ktest]
fn fault_wait_supply_mapping_revoke_and_scope_reaping() {
    crate::paged_vmo_test::fault_wait_test();
}
#[ktest]
fn physical_vmo_resource_and_mmio_revocation() {
    crate::physical_vmo_test::run();
}
#[ktest]
fn paged_vmo_requests_supply_cow_and_reclamation() {
    crate::paged_vmo_test::run();
}
#[ktest]
fn heap_stress() {
    crate::memory_test::heap_stress();
}
#[ktest]
fn slab_reclaims_frames() {
    axon_hal::slab::self_test();
}
#[ktest]
fn scoped_allocations_reclaim_quota_and_frames() {
    crate::scope_test::run();
}
#[ktest]
fn scope_effects_reverse_cleanup() {
    crate::effect_test::run();
}
#[ktest]
fn scope_tree_reverse_cleanup_and_weak_reclamation() {
    crate::scope_tree_test::run();
}
#[ktest]
fn scope_capabilities_revoke_remote_handles() {
    crate::scope_capability_test::run();
}
#[ktest]
fn notification_signals_and_scope_lifecycle() {
    crate::notification_test::run();
}
#[ktest]
fn endpoint_inline_ping_pong() {
    crate::ipc_test::ping_pong();
}
#[ktest]
fn port_packets_waits_and_scope_reclamation() {
    crate::port_test::run();
}
#[ktest]
fn scope_disposer_ack_and_deadline() {
    crate::scope_disposal_test::run();
}
#[ktest]
fn scope_disposal_service_outlives_callers_and_reclaims_jobs() {
    crate::scope_driver_test::run();
}
#[ktest]
fn kernel_objects_and_last_handle() {
    crate::object_test::run();
}
#[ktest]
fn handle_generations_and_rcu_ownership() {
    crate::handle_test::run();
}
#[ktest]
fn capability_derivation_and_revocation() {
    crate::capability_test::run();
}
#[ktest]
fn process_handle_tables_and_revocation() {
    crate::handle_table_test::run();
}
#[ktest]
fn syscall_clock_and_handle_authority() {
    crate::handle_table_test::syscall();
}
#[ktest]
fn syscall_el0_registers_and_capability_roundtrip() {
    crate::syscall_test::run();
}
#[ktest]
fn gic_dispatch() {
    crate::irq::self_test();
}
#[ktest]
fn monotonic_timer_queue() {
    crate::time::self_test();
}
#[ktest]
fn context_registers_and_guard() {
    crate::context_test::run(axon_hal::context::current_id());
}
#[ktest]
fn preemption_and_sleep() {
    crate::sched::self_test();
}
#[ktest]
fn sched_unpinned_load_balance() {
    crate::sched::balance_test();
}
#[ktest]
fn sched_affinity_migration() {
    crate::sched::migration_test();
}
#[ktest]
fn sched_budget_partition() {
    crate::sched::partition_test();
}
#[ktest]
fn sched_chain_donation() {
    crate::sched::donation_test();
}
#[ktest]
fn sched_context_budget_throttle() {
    crate::sched::budget_self_test();
}
#[ktest]
fn breakpoint_return() {
    assert_eq!(
        axon_hal::exception::breakpoint_probe(),
        0x1234_5678_9abc_def0
    );
}
#[ktest(should_panic = "synchronous exception DataAbort")]
fn unmapped_access() {
    axon_hal::exception::invalid_access_probe();
}
#[ktest(should_panic = "synchronous exception FloatingPoint")]
fn forbidden_fp() {
    axon_hal::exception::floating_point_probe();
}
#[ktest]
fn floating_point_lazy_ownership() {
    let frames = axon_hal::mmu::frame_stats().free_pages;
    let slab = axon_hal::slab::stats(0).unwrap();
    let tables = axon_hal::mmu::table_count();
    let result = axon_hal::fpsimd::self_test(crate::irq::dispatch);
    assert_eq!(axon_hal::mmu::frame_stats().free_pages, frames);
    assert_eq!(axon_hal::slab::stats(0).unwrap(), slab);
    assert_eq!(axon_hal::mmu::table_count(), tables);
    result.expect("lazy FP ownership");
}
#[ktest(should_panic = "kernel stack overflow:")]
fn stack_guard_overflow() {
    axon_hal::context::stack_overflow_probe();
}

#[axon_ktest_macros::ktest]
fn native_user_loop_syscalls_faults_exit_and_scope_reaping() {
    crate::user_test::run();
}

#[axon_ktest_macros::ktest]
fn user_exception_port_recovery_rebinding_and_scope_reaping() {
    crate::user_test::exception_test();
}

#[axon_ktest_macros::ktest]
fn user_thread_fp_inspection_editing_and_isolation() {
    crate::user_test::fp_test();
}
#[axon_ktest_macros::ktest]
fn user_thread_state_syscalls_permissions_paging_and_kick() {
    crate::user_test::state_calls_test();
}
