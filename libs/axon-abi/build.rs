fn main() {
    axon_syscall_gen::build("syscalls.toml", axon_syscall_gen::Output::Abi);
}
