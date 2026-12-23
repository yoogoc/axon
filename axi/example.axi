package example @1;

protocol Telemetry {
    @effect(read) @idempotent increment(value: u64) -> u64;
}
