use axon_syscall_gen::{Output, generate};
const SOURCE: &str = include_str!("../../../libs/axon-abi/syscalls.toml");

#[test]
fn rejects_ambiguous_or_malformed_contracts_before_emitting_code() {
    for source in [
        SOURCE.replacen("version = 1", "version = 2", 1),
        SOURCE.replacen("version = 1", "version = 1\ntyop = 0", 1),
        SOURCE.replacen("number = 1", "number = 0", 1),
        SOURCE.replacen("number = 1", "number = 4294967296", 1),
        SOURCE.replacen("number = 1", "number = -1", 1),
        SOURCE.replacen("name = \"clock_get\"", "name = \"handle_close\"", 1),
        SOURCE.replacen("name = \"clock_get\"", "name = \"fn\"", 1),
        SOURCE.replacen("name = \"clock_get\"", "name = \"a();evil()\"", 1),
        SOURCE.replacen("type = \"instant\"", "type = \"pointer\"", 1),
        SOURCE.replacen("arg = \"handle\"", "arg = \"missing\"", 1),
        SOURCE.replacen(
            "rights = [{ arg = \"handle\", flags = [] }]",
            "rights = []",
            1,
        ),
        SOURCE.replacen("flags = [\"DUP\"]", "flags = [\"DUP\", \"DUP\"]", 1),
        SOURCE.replacen("flags = [\"DUP\"]", "flags = [\"TYPO\"]", 1),
        SOURCE.replacen("errors = []", "errors = [\"OK\"]", 1),
        SOURCE.replacen("errors = []", "errors = [\"BAD_STATE\"]", 1),
        SOURCE.replacen("errors = []", "errors = [\"TYPO\"]", 1),
        SOURCE.replacen("\"INVALID_ARGS\", ", "", 1),
        SOURCE.replacen(
            "args = []",
            "args = [{ name = \"a\", type = \"u64\" }, { name = \"a\", type = \"u64\" }]",
            1,
        ),
    ] {
        for output in [Output::Abi, Output::Kernel, Output::User] {
            assert!(
                generate(&source, output).is_err(),
                "accepted invalid schema: {source}"
            );
        }
    }
}
fn registers(args: usize, returns: usize) -> String {
    let params = |count: usize| {
        (0..count)
            .map(|i| {
                let ty = ["u64", "u32", "rights", "instant"][i % 4];
                format!("{{ name = \"p{i}\", type = \"{ty}\" }}")
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    format!(
        r#"
version = 1
common_errors = ["INVALID_ARGS", "BAD_STATE", "NOT_SUPPORTED"]
[[syscall]]
number = 4294967295
name = "maximum"
args = [{}]
returns = [{}]
rights = []
errors = []
"#,
        params(args),
        params(returns)
    )
}
#[test]
fn register_limits_and_generated_rust_syntax() {
    for output in [Output::Abi, Output::Kernel, Output::User] {
        for source in [SOURCE.to_owned(), registers(8, 7), registers(0, 0)] {
            syn::parse_file(&generate(&source, output).unwrap()).unwrap();
        }
        assert!(generate(&registers(9, 7), output).is_err());
        assert!(generate(&registers(8, 8), output).is_err());
    }
}
#[test]
fn file_order_does_not_allocate_numbers_or_change_generated_output() {
    let mut blocks = SOURCE.split("[[syscall]]");
    let header = blocks.next().unwrap();
    let mut calls = blocks.collect::<Vec<_>>();
    calls.reverse();
    let reordered = format!("{header}[[syscall]]{}", calls.join("[[syscall]]"));
    for output in [Output::Abi, Output::Kernel, Output::User] {
        assert_eq!(
            generate(SOURCE, output).unwrap(),
            generate(&reordered, output).unwrap()
        );
    }
}
