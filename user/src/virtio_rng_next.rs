#![no_std]
#![no_main]
mod rng_wire;
mod rng_worker;

const MAX_SAMPLE: usize = 128;
