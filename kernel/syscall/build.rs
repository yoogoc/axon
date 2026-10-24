fn main() {
    axon_syscall_gen::build(
        "../../libs/axon-abi/syscalls.toml",
        axon_syscall_gen::Output::Kernel,
    );
}
