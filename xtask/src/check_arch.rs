use proc_macro2::{TokenStream, TokenTree};
use std::{
    error::Error,
    fs,
    path::{Path, PathBuf},
};

fn forbidden(tokens: TokenStream) -> Option<String> {
    for token in tokens {
        match token {
            TokenTree::Ident(ident)
                if ["target_arch", "unsafe", "aarch64", "x86_64", "riscv64"]
                    .iter()
                    .any(|word| ident == word) =>
            {
                return Some(ident.to_string());
            }
            TokenTree::Group(group) => {
                if let Some(word) = forbidden(group.stream()) {
                    return Some(word);
                }
            }
            _ => {}
        }
    }
    None
}
fn collect(path: &Path, paths: &mut Vec<PathBuf>) -> Result<(), Box<dyn Error>> {
    if fs::metadata(path)?.is_dir() {
        for entry in fs::read_dir(path)? {
            collect(&entry?.path(), paths)?;
        }
    } else if path.extension().is_some_and(|ext| ext == "rs") {
        paths.push(path.to_owned());
    }
    Ok(())
}
pub fn run() -> Result<(), Box<dyn Error>> {
    let mut files = Vec::new();
    for path in [
        "kernel/src/sched",
        "kernel/src/user",
        "kernel/src/time.rs",
        "kernel/src/irq.rs",
        "kernel/src/runqueue.rs",
        "kernel/src/timequeue.rs",
        "kernel/object/src",
        "kernel/vm/src",
        "kernel/process/src",
        "kernel/syscall/src",
    ] {
        collect(Path::new(path), &mut files)?;
    }
    files.sort();
    for path in &files {
        let source = fs::read_to_string(path)?;
        let tokens: TokenStream = source
            .parse()
            .map_err(|error| format!("{}: {error}", path.display()))?;
        if let Some(word) = forbidden(tokens) {
            return Err(format!("{}: forbidden core token {word}", path.display()).into());
        }
    }
    println!(
        "Architecture boundary PASS: {} core source files",
        files.len()
    );
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::forbidden;
    #[test]
    fn finds_nested_architecture_conditions_but_ignores_comments_and_strings() {
        for source in [
            "#[cfg(any(test, target_arch = \"aarch64\"))] fn f() {}",
            "fn f() { unsafe {} }",
            "use axon_hal::aarch64::timer;",
        ] {
            assert!(forbidden(source.parse().unwrap()).is_some());
        }
        assert!(
            forbidden(
                "// unsafe target_arch\nfn f() { log(\"aarch64 unsafe\"); }"
                    .parse()
                    .unwrap()
            )
            .is_none()
        );
    }
}
