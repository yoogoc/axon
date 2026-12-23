package example @1;

protocol Telemetry {
    @effect(read) @idempotent increment(value: u64) -> u64;
    @effect(read) @idempotent calls() -> u64;
}

struct Greeting { message: string }

protocol Hello {
    @effect(read) @idempotent greet(name: string) -> Greeting;
}

protocol Statistics {
    @effect(read) @idempotent total() -> u64;
}
