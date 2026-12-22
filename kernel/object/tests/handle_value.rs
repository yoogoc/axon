use axon_abi::{Handle, Status};
use axon_object::handle_value::{HANDLE_CAPACITY, HandleCodec, HandleParts, SlotGeneration};
use core::num::NonZeroU8;
use proptest::prelude::*;

#[test]
fn fixed_encoding_and_two_level_boundaries() {
    let codec = HandleCodec::new(0xa);
    let parts = HandleParts {
        index: 0xabcde,
        generation: NonZeroU8::new(0x37).unwrap(),
    };
    assert_eq!(codec.encode(parts).unwrap().as_raw(), 0xabcde370);
    for index in [0, 1, 1023, 1024, 1025, HANDLE_CAPACITY - 1] {
        for generation in [1, 127, 128, 255] {
            let parts = HandleParts {
                index,
                generation: NonZeroU8::new(generation).unwrap(),
            };
            assert_eq!(codec.decode(codec.encode(parts).unwrap()), Ok(parts));
            assert!(parts.page() < 1024 && parts.slot() < 1024);
            assert_eq!(parts.page() * 1024 + parts.slot(), index as usize);
        }
    }
    assert_eq!(codec.decode(Handle::INVALID), Err(Status::BAD_HANDLE));
    assert_eq!(
        codec.encode(HandleParts {
            index: HANDLE_CAPACITY,
            ..parts
        }),
        Err(Status::INVALID_ARGS)
    );
    // A correctly checksummed payload with generation zero is still invalid.
    assert_eq!(codec.decode(Handle::from_raw(0xa)), Err(Status::BAD_HANDLE));
}

proptest! {
    #[test]
    fn roundtrip_and_all_single_bit_errors(
        index in 0..HANDLE_CAPACITY, generation in 1u8..=255, salt in 0u8..16
    ) {
        let codec = HandleCodec::new(salt);
        let parts = HandleParts { index, generation: NonZeroU8::new(generation).unwrap() };
        let handle = codec.encode(parts).unwrap();
        prop_assert_eq!(codec.decode(handle), Ok(parts));
        for bit in 0..32 {
            prop_assert_eq!(codec.decode(Handle::from_raw(handle.as_raw() ^ (1 << bit))), Err(Status::BAD_HANDLE));
        }
        for other in 0u8..16 {
            if other != salt {
                prop_assert_eq!(HandleCodec::new(other).decode(handle), Err(Status::BAD_HANDLE));
            }
        }
    }
}

#[test]
fn every_old_value_stays_distinct_then_the_slot_retires_forever() {
    for index in [0, 1023, 1024, HANDLE_CAPACITY - 1] {
        let codec = HandleCodec::new(7);
        let mut counter = SlotGeneration::new();
        let mut old = Vec::new();
        for expected in 1..=u8::MAX {
            assert!(!counter.exhausted());
            let generation = counter.issue().unwrap();
            assert_eq!(generation.get(), expected);
            let handle = codec.encode(HandleParts { index, generation }).unwrap();
            assert!(!old.contains(&handle));
            old.push(handle);
        }
        assert!(counter.exhausted());
        for _ in 0..1024 {
            assert_eq!(counter.issue(), Err(Status::NO_RESOURCES));
            assert!(counter.exhausted());
        }
    }
}
