use axon_hal::arm_tlb::{MAX_PAGE_INVALIDATIONS, Plan, UserHistory};

#[test]
fn uninstalled_and_empty_ranges_only_publish_descriptors() {
    let mut history = UserHistory::default();
    assert_eq!(history.plan(0..u64::MAX), Plan::Publish);
    history.activated(0xabcd);
    assert_eq!(history.plan(4096..4096), Plan::Publish);
}

#[test]
fn page_operands_preserve_the_entire_asid_and_round_both_range_edges() {
    for asid in [0, 1, 255, 256, 0xabcd, 65535] {
        let mut history = UserHistory::default();
        history.activated(asid);
        for (range, first, count) in [
            (1..4096, 0, 1),
            (4095..4097, 0, 2),
            (0x123456789001..0x12345678a001, 0x123456789, 2),
            ((1 << 48) - 4096..1 << 48, (1 << 36) - 1, 1),
        ] {
            assert_eq!(
                history.plan(range),
                Plan::Pages {
                    first_operand: (u64::from(asid) << 48) | first,
                    count
                }
            );
        }
    }
}

#[test]
fn large_or_unknown_ranges_flush_the_asid_without_unbounded_page_loops() {
    let mut history = UserHistory::default();
    history.activated(0xffff);
    assert!(matches!(
        history.plan(4096..4096 * (MAX_PAGE_INVALIDATIONS + 1)),
        Plan::Pages { count: 64, .. }
    ));
    for range in [
        4095..4096 * (MAX_PAGE_INVALIDATIONS + 1),
        0..u64::MAX,
        (1 << 48)..(1 << 48) + 4096,
        core::ops::Range {
            start: 8192,
            end: 4096,
        },
    ] {
        assert_eq!(
            history.plan(range),
            Plan::Asid {
                operand: 0xffff_0000_0000_0000
            }
        );
    }
}

#[test]
fn roots_ever_installed_under_multiple_tags_flush_all_aliases() {
    let mut history = UserHistory::default();
    for _ in 0..3 {
        history.activated(1);
    }
    assert!(matches!(history.plan(4096..8192), Plan::Pages { .. }));
    history.activated(2);
    assert_eq!(history.plan(4096..8192), Plan::All);
    history.activated(1);
    assert_eq!(history.plan(4096..8192), Plan::All);
    assert_eq!(history.plan(0..u64::MAX), Plan::All);
}
