use axon_axi::{Document, check_compatibility_detailed, parse_and_validate};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
    process::Command,
};

type Error = Box<dyn std::error::Error>;

fn parse(source: &str, label: &str) -> Result<Document, Error> {
    parse_and_validate(source).map_err(|e| {
        format!(
            "{label}:{}:{}: invalid AXI schema: {:?}",
            e.position.line, e.position.column, e.kind
        )
        .into()
    })
}

fn compare(baseline: &Document, current: &Document, path: &str) -> Result<(), Error> {
    check_compatibility_detailed(baseline, current)
        .map_err(|(_, reason)| format!("{path}: incompatible AXI schema: {reason}").into())
}

fn git(root: &Path, args: &[&str]) -> Result<String, Error> {
    let output = Command::new("git").current_dir(root).args(args).output()?;
    if !output.status.success() {
        return Err(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        )
        .into());
    }
    Ok(String::from_utf8(output.stdout)?)
}

// Resolve once. Only a successful tree listing can establish that a file is new;
// a missing commit, failed object read or invalid baseline must fail the check.
fn baseline_files(root: &Path, reference: &str) -> Result<BTreeMap<String, String>, Error> {
    if reference.trim().is_empty() {
        return Err("empty AXI baseline reference".into());
    }
    let commit = git(
        root,
        &[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{reference}^{{commit}}"),
        ],
    )?;
    let tree = git(
        root,
        &["ls-tree", "-rz", "--full-tree", commit.trim(), "--", "axi/"],
    )?;
    let mut files = BTreeMap::new();
    for entry in tree.split_terminator('\0') {
        let (header, path) = entry.split_once('\t').ok_or("invalid git ls-tree entry")?;
        if !path.ends_with(".axi") {
            continue;
        }
        let mut parts = header.split_whitespace();
        if !matches!(parts.next(), Some("100644" | "100755")) || parts.next() != Some("blob") {
            return Err(format!("{reference}:{path}: expected a regular AXI file").into());
        }
        files.insert(
            path.to_owned(),
            parts.next().ok_or("missing blob ID")?.to_owned(),
        );
    }
    Ok(files)
}

fn current_files(root: &Path, path: &str, files: &mut BTreeSet<String>) -> Result<(), Error> {
    let metadata = fs::symlink_metadata(root.join(path))?;
    if metadata.is_symlink() {
        return Err(format!("{path}: symlinks are not supported under axi/").into());
    }
    if metadata.is_dir() {
        for entry in fs::read_dir(root.join(path))? {
            let name = entry?
                .file_name()
                .into_string()
                .map_err(|_| "non-UTF-8 path under axi/")?;
            current_files(root, &format!("{path}/{name}"), files)?;
        }
    } else if path.ends_with(".axi") {
        if !metadata.is_file() {
            return Err(format!("{path}: expected a regular AXI file").into());
        }
        files.insert(path.to_owned());
    }
    Ok(())
}

fn check_file(
    root: &Path,
    path: &str,
    reference: Option<&str>,
    blob: Option<String>,
) -> Result<&'static str, Error> {
    let source = fs::read_to_string(root.join(path)).map_err(|e| format!("{path}: {e}"))?;
    let current = parse(&source, path)?;
    let Some(reference) = reference else {
        return Ok("validated");
    };
    let Some(blob) = blob else {
        return Ok("added");
    };
    let previous =
        git(root, &["cat-file", "blob", &blob]).map_err(|e| format!("{reference}:{path}: {e}"))?;
    let baseline = parse(&previous, &format!("{reference}:{path}"))?;
    compare(&baseline, &current, path)?;
    Ok(if baseline == current {
        "unchanged"
    } else {
        "compatible change"
    })
}

fn check_tree(root: &Path, reference: Option<&str>) -> Result<(), Error> {
    let mut old = match reference {
        Some(reference) => baseline_files(root, reference)?,
        None => BTreeMap::new(),
    };
    let mut files = BTreeSet::new();
    if root.join("axi").try_exists()? {
        current_files(root, "axi", &mut files)?;
    }
    let mut errors = Vec::new();
    for path in &files {
        match check_file(root, path, reference, old.remove(path)) {
            Ok(status) => println!("{status}: {path}"),
            Err(error) => errors.push(error.to_string()),
        }
    }
    for path in old.keys() {
        errors.push(format!("deleted AXI file: {path}"));
    }
    if !errors.is_empty() {
        return Err(errors.join("\n").into());
    }
    if files.is_empty() {
        return Err("no .axi files found under axi/".into());
    }
    Ok(())
}

pub fn check(args: &[String]) -> Result<(), Error> {
    match args {
        [flag, reference] if flag == "--baseline" => return check_tree(Path::new("."), Some(reference)),
        [flag] if flag == "--validate-only" => return check_tree(Path::new("."), None),
        [current, flag, _, ..] if !current.starts_with("--") && flag == "--baseline" => {}
        _ => return Err("usage: cargo xtask axi-check --baseline <git-ref> | --validate-only | <current.idl> --baseline <baseline.idl> [--protocol <name>] [--import <file.axi>]... [--markdown <out>] [--json <out>] [--rust <out>]".into()),
    }
    let baseline = parse(&fs::read_to_string(&args[2])?, &args[2])?;
    let current = parse(&fs::read_to_string(&args[0])?, &args[0])?;
    compare(&baseline, &current, &args[0])?;
    if args.len() == 3 {
        return Ok(());
    }
    let mut selected = None;
    let mut imports: Vec<Document> = Vec::new();
    let mut outputs = Vec::new();
    for pair in args[3..].chunks(2) {
        let [flag, value] = pair else {
            return Err("missing axi-check option value".into());
        };
        match flag.as_str() {
            "--protocol" if selected.is_none() => selected = Some(value.as_str()),
            "--import" => {
                let doc = parse(&fs::read_to_string(value)?, value)?;
                if imports.iter().any(|other| {
                    other.package == doc.package && other.package_version == doc.package_version
                }) {
                    return Err(format!("duplicate AXI import: {value}").into());
                }
                imports.push(doc);
            }
            "--markdown" | "--json" | "--rust" => outputs.push((flag.as_str(), value)),
            _ => return Err(format!("invalid axi-check option: {flag}").into()),
        }
    }
    let protocol = match selected {
        Some(name) => current
            .protocols
            .iter()
            .find(|p| p.name == name)
            .ok_or_else(|| format!("unknown protocol: {name}"))?,
        None => current.protocols.first().ok_or("schema has no protocols")?,
    };
    let imports: Vec<_> = imports.iter().collect();
    for (flag, output) in outputs {
        let name = &protocol.name;
        let text = match flag {
            "--markdown" => current.to_markdown(name).ok_or("unknown protocol")?,
            "--json" => current
                .json_schema_with_imports(name, &imports)
                .map_err(|e| format!("{name}: cannot resolve JSON schema: {e:?}"))?,
            "--rust" => current
                .generate_rust_with_imports(name, &imports)
                .ok_or("cannot generate Rust bindings")?,
            _ => unreachable!(),
        };
        fs::write(output, text)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn m2_schema_regressions_are_detected_beyond_the_first_protocol() {
        for (source, protocol, method) in [
            (include_str!("../../axi/axon.fs.axi"), "Directory", "lookup"),
            (include_str!("../../axi/axon.net.axi"), "Resolver", "lookup"),
            (
                include_str!("../../axi/axon.realm.axi"),
                "Manager",
                "apply_patch",
            ),
        ] {
            let baseline = parse_and_validate(source).unwrap();
            let mut changed = baseline.clone();
            let target = changed
                .protocols
                .iter_mut()
                .find(|p| p.name == protocol)
                .unwrap();
            target.methods.retain(|m| m.name != method);
            let error = compare(&baseline, &changed, &baseline.package).unwrap_err();
            assert!(
                error.to_string().contains(&format!("{protocol}.{method}")),
                "{error}"
            );
            let extended = parse_and_validate(&format!(
                "{source}\nprotocol Extension {{ status() -> bool; }}"
            ))
            .unwrap();
            compare(&baseline, &extended, &baseline.package).unwrap();
        }
    }

    #[test]
    fn git_baseline_distinguishes_additions_changes_deletions_and_errors() {
        let dir = std::env::temp_dir().join(format!(
            "axon-axi-git-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&dir).unwrap();
        let run = |args: &[&str]| git(&dir, args).unwrap();
        run(&["init", "--quiet"]);
        let commit = |path: &str| {
            run(&["add", "--", path]);
            run(&[
                "-c",
                "user.name=AXI Test",
                "-c",
                "user.email=axi@example.invalid",
                "commit",
                "-m",
                "fixture (T2.2)",
                "-m",
                "Co-Authored-By: Claude <noreply@anthropic.com>",
                "--",
                path,
            ]);
        };
        fs::write(dir.join("other"), "not a schema").unwrap();
        commit("other");
        let check_ref = |reference| check_tree(&dir, Some(reference));
        assert!(check_ref("HEAD").is_err());
        let nested = dir.join("axi/nested dir");
        fs::create_dir_all(&nested).unwrap();
        let file = nested.join("one.axi");
        fs::write(&file, "package p; protocol S { ping(); }").unwrap();
        check_ref("HEAD").unwrap();
        commit("axi/nested dir/one.axi");
        run(&["tag", "baseline"]);
        check_ref("HEAD^").unwrap();
        check_ref("baseline").unwrap();
        for invalid in ["", "missing-ref", "--help", "HEAD:axi/nested dir/one.axi"] {
            assert!(check_ref(invalid).is_err(), "{invalid}");
        }
        let added = dir.join("axi/new.axi");
        fs::write(&added, "package q; protocol Q { bad(a: vec<>); }").unwrap();
        assert!(
            check_ref("HEAD")
                .unwrap_err()
                .to_string()
                .contains("axi/new.axi")
        );
        fs::write(&added, "package q; protocol Q { method(); }").unwrap();
        fs::write(&file, "package p; protocol S { ping(); extra(); }").unwrap();
        check_ref("baseline").unwrap();
        fs::write(&file, "package p; protocol S { extra(); }").unwrap();
        assert!(
            check_ref("baseline")
                .unwrap_err()
                .to_string()
                .contains("S.ping")
        );
        fs::remove_file(&file).unwrap();
        assert!(
            check_ref("HEAD")
                .unwrap_err()
                .to_string()
                .contains("deleted AXI file: axi/nested dir/one.axi")
        );
        fs::write(&file, "not valid AXI").unwrap();
        commit("axi/nested dir/one.axi");
        fs::write(&file, "package p; protocol S { ping(); }").unwrap();
        assert!(
            check_ref("HEAD")
                .unwrap_err()
                .to_string()
                .contains("HEAD:axi/nested dir/one.axi")
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn selects_nonfirst_protocol_and_resolves_explicit_imports_before_writing() {
        let dir = std::env::temp_dir().join(format!("axon-axi-select-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let source = dir.join("current.axi");
        let import = dir.join("types.axi");
        let out = dir.join("api.json");
        fs::write(
            &source,
            "package p; import q @2; protocol A {} protocol B { get() -> q.Data; }",
        )
        .unwrap();
        fs::write(&import, "package q @2; struct Data { n: i32 }").unwrap();
        let mut args = vec![
            source.display().to_string(),
            "--baseline".into(),
            source.display().to_string(),
            "--json".into(),
            out.display().to_string(),
            "--protocol".into(),
            "B".into(),
        ];
        assert!(
            check(&args)
                .unwrap_err()
                .to_string()
                .contains("UnknownType")
        );
        assert!(!out.exists());
        args.extend(["--import".into(), import.display().to_string()]);
        check(&args).unwrap();
        let catalog = fs::read_to_string(&out).unwrap();
        assert!(catalog.contains(r#""title":"B""#));
        assert!(catalog.contains(r#""minimum":-2147483648"#));
        args[6] = "Missing".into();
        assert!(check(&args).is_err());
        assert_eq!(fs::read_to_string(&out).unwrap(), catalog);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn accepts_compatible_idl_files() {
        let dir = std::env::temp_dir().join(format!("axon-axi-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let base = dir.join("base.idl");
        let current = dir.join("current.idl");
        fs::write(&base, "package p @1; protocol S { ping(); }").unwrap();
        fs::write(&current, "package p @1; protocol S { ping(); extra(); }").unwrap();
        let markdown = dir.join("schema.md");
        let json = dir.join("schema.json");
        let rust = dir.join("schema.rs");
        let args = vec![
            current.to_string_lossy().into_owned(),
            "--baseline".into(),
            base.to_string_lossy().into_owned(),
            "--markdown".into(),
            markdown.to_string_lossy().into_owned(),
            "--json".into(),
            json.to_string_lossy().into_owned(),
            "--rust".into(),
            rust.to_string_lossy().into_owned(),
        ];
        assert!(check(&args).is_ok());
        assert!(fs::read_to_string(markdown).unwrap().contains("# S"));
        assert!(
            fs::read_to_string(json)
                .unwrap()
                .contains("\"title\":\"S\"")
        );
        assert!(fs::read_to_string(rust).unwrap().contains("trait SServer"));
        let _ = fs::remove_dir_all(dir);
    }
}
