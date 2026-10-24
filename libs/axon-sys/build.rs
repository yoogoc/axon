fn main() {
    println!("cargo:rustc-check-cfg=cfg(target_os, values(\"axon\"))");
    axon_syscall_gen::build("../axon-abi/syscalls.toml", axon_syscall_gen::Output::User);
}
