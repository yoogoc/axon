#[repr(C)]
#[derive(Clone, Copy)]
pub struct TestCase {
    pub name: &'static str,
    pub run: fn(),
    pub expected_panic: Option<&'static str>,
}
/// Linker attributes stay in the HAL so the kernel core forbids unsafe code.
#[macro_export]
macro_rules! register_ktest {
    ($function:ident, $expected:expr) => {
        const _: () = {
            #[used]
            #[unsafe(link_section = ".ktests")]
            static TEST: $crate::ktest::TestCase = $crate::ktest::TestCase {
                name: concat!(module_path!(), "::", stringify!($function)),
                run: $function,
                expected_panic: $expected,
            };
        };
    };
}
#[cfg(target_os = "none")]
pub fn cases() -> &'static [TestCase] {
    unsafe extern "C" {
        static __ktests_start: u8;
        static __ktests_end: u8;
    }
    let start = core::ptr::addr_of!(__ktests_start) as usize;
    let end = core::ptr::addr_of!(__ktests_end) as usize;
    assert_eq!(start % align_of::<TestCase>(), 0);
    assert_eq!((end - start) % size_of::<TestCase>(), 0);
    // SAFETY: only register_ktest! emits this section. KEEP retains every static,
    // the linker bounds it, and the MMU maps it read-only for the kernel lifetime.
    unsafe {
        core::slice::from_raw_parts(
            start as *const TestCase,
            (end - start) / size_of::<TestCase>(),
        )
    }
}
