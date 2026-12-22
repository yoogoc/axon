use alloc::vec::Vec;
use axon_hal::{
    devices::PsciMethod,
    ktest::TestCase,
    sync::{self, SpinLock},
};
use axon_kernel::runqueue::ThreadId;
use core::{
    fmt::{self, Write},
    panic::PanicInfo,
    time::Duration,
};

struct Active {
    case: TestCase,
    thread: ThreadId,
    controller: ThreadId,
    passed: Option<bool>,
}
static ACTIVE: SpinLock<Option<Active>> = SpinLock::new(None);

pub fn run(method: PsciMethod, inject_failure: bool) -> ! {
    let mut cases: Vec<_> = axon_hal::ktest::cases().to_vec();
    cases.sort_by_key(|case| case.name);
    assert!(!cases.is_empty(), "no ktests linked");
    if inject_failure {
        cases.push(TestCase {
            name: "framework::injected_failure",
            run: injected_failure,
            expected_panic: None,
        });
        cases.push(TestCase {
            name: "framework::after_failure",
            run: || {},
            expected_panic: None,
        });
    }
    let controller = crate::sched::current().0;
    let (mut passed, mut failed) = (0, 0);
    for case in cases {
        crate::kprintln!("KTEST BEGIN {}", case.name);
        let irq = sync::disable_interrupts();
        let thread = crate::sched::spawn_on_bsp(case.name, 20, move || {
            (case.run)();
            complete(
                case.expected_panic.is_none(),
                "expected panic did not occur",
            );
        });
        *ACTIVE.lock() = Some(Active {
            case,
            thread,
            controller,
            passed: None,
        });
        loop {
            if ACTIVE.lock().as_ref().unwrap().passed.is_some() {
                break;
            }
            crate::sched::block();
        }
        sync::restore_interrupts(irq);
        // Completion wakes us before the test wrapper returns and frees its
        // closure. Do not start another test or clear its identity until exit.
        while crate::sched::is_alive(thread) {
            crate::sched::sleep(Duration::from_millis(1));
        }
        if ACTIVE.lock().take().unwrap().passed.unwrap() {
            passed += 1;
        } else {
            failed += 1;
        }
    }
    crate::kprintln!("KTEST SUMMARY passed={passed} failed={failed}");
    axon_hal::system_off(method)
}
fn injected_failure() {
    panic!("intentional framework failure");
}
fn complete(passed: bool, message: &str) {
    let (name, controller) = {
        let mut active = ACTIVE.lock();
        let active = active.as_mut().expect("test result outside a test");
        assert!(active.passed.is_none(), "duplicate test result");
        active.passed = Some(passed);
        (active.case.name, active.controller)
    };
    if passed {
        crate::kprintln!("KTEST PASS {name}");
    } else {
        crate::kprintln!("KTEST FAIL {name}: {message}");
    }
    crate::sched::wake(controller);
}
/// Abort only an isolated test thread, never unwind through kernel locks. A
/// panic while holding a lock or outside the test remains fatal; xtask sees an
/// incomplete protocol and fails the run. Stack-local destructors do not run.
pub fn record_panic(info: &PanicInfo<'_>) -> bool {
    if sync::preempt_count() != 0 || crate::irq::in_handler() {
        return false;
    }
    let expected = {
        let active = ACTIVE.lock();
        let Some(active) = active.as_ref() else {
            return false;
        };
        if active.thread != crate::sched::current().0 || active.passed.is_some() {
            return false;
        }
        active.case.expected_panic
    };
    let mut message = Message {
        bytes: [0; 1024],
        len: 0,
    };
    let _ = write!(message, "{}", info.message());
    let message = core::str::from_utf8(&message.bytes[..message.len]).unwrap();
    complete(
        expected.is_some_and(|expected| message.contains(expected)),
        message,
    );
    true
}
struct Message {
    bytes: [u8; 1024],
    len: usize,
}
impl Write for Message {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let mut count = text.len().min(self.bytes.len() - self.len);
        while !text.is_char_boundary(count) {
            count -= 1;
        }
        self.bytes[self.len..self.len + count].copy_from_slice(&text.as_bytes()[..count]);
        self.len += count;
        Ok(())
    }
}
