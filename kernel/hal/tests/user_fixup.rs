use axon_hal::{
    arm_user_access::{Fixup, recover},
    trap::TrapFrame,
};

const INSTRUCTION: u64 = 0xffff_ffff_8000_1234;
const RESUME: u64 = 0xffff_ffff_8000_1250;
fn frame(write: bool, status: u64) -> TrapFrame {
    TrapFrame {
        x: [0x4000; 31],
        sp_el0: 0x10000,
        elr: INSTRUCTION,
        spsr: 5 | (1 << 22),
        esr: (0x25 << 26) | (1 << 25) | (u64::from(write) << 6) | status,
        far: 0x4000,
    }
}
fn state(frame: &TrapFrame) -> ([u64; 31], u64, u64, u64, u64, u64) {
    (
        frame.x,
        frame.sp_el0,
        frame.elr,
        frame.spsr,
        frame.esr,
        frame.far,
    )
}

#[test]
fn recovers_only_the_exact_user_access_and_preserves_all_other_state() {
    for write in [false, true] {
        for status in 0..=15 {
            let entries = [Fixup {
                instruction: INSTRUCTION,
                resume: RESUME,
                write: u64::from(write),
            }];
            let mut trap = frame(write, status);
            // The opposite operand is a kernel buffer and must not be mistaken
            // for the user operand saved at the exact faulting instruction.
            trap.x[usize::from(write)] = 0xffff_ffff_8001_0000;
            let before = state(&trap);
            assert!(recover(&mut trap, 4, &entries));
            assert_eq!(trap.elr, RESUME);
            trap.elr = INSTRUCTION;
            assert_eq!(state(&trap), before);
        }
    }
}

#[test]
fn rejects_unrelated_instructions_privilege_faults_and_invalid_syndromes_without_mutation() {
    let entries = [Fixup {
        instruction: INSTRUCTION,
        resume: RESUME,
        write: 0,
    }];
    for case in 0..19 {
        let mut trap = frame(false, 0x07);
        let vector = match case {
            0 => 0,
            1 => 8,
            _ => 4,
        };
        match case {
            2 => trap.elr += 4,
            3 => trap.spsr = 0,
            4 => trap.spsr = 4,
            5 => trap.spsr = 0x15,
            6 => trap.esr ^= 1 << 26,
            7 => trap.esr &= !(1 << 25),
            8 => trap.esr |= 1 << 10,
            9 => trap.esr |= 1 << 9,
            10 => trap.esr |= 1 << 8,
            11 => trap.esr |= 1 << 7,
            12 => trap.esr = (trap.esr & !0x3f) | 0x10,
            13 => trap.esr = (trap.esr & !0x3f) | 0x21,
            14 => trap.esr |= 1 << 6,
            15 => trap.far += 1,
            16 => {
                trap.far = 0xffff_ffff_8000_0000;
                trap.x[1] = trap.far;
            }
            17 => {
                trap.far = 0;
                trap.x[1] = trap.far;
            }
            18 => {
                trap.far = 1 << 48;
                trap.x[1] = trap.far;
            }
            _ => {}
        }
        let before = state(&trap);
        assert!(!recover(&mut trap, vector, &entries), "case {case}");
        assert_eq!(state(&trap), before, "case {case}");
    }
    for entries in [
        Vec::new(),
        vec![Fixup {
            instruction: INSTRUCTION,
            resume: RESUME,
            write: 2,
        }],
    ] {
        let mut trap = frame(false, 7);
        let before = state(&trap);
        assert!(!recover(&mut trap, 4, &entries));
        assert_eq!(state(&trap), before);
    }
}
