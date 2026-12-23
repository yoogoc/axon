package example @1;

protocol Telemetry {
    @effect(read) @idempotent increment(value: u64) -> u64;
}

struct Greeting { message: string }

protocol Hello {
    @effect(read) @idempotent greet(name: string) -> Greeting;
}
