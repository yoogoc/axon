use axon_vfsd::{Error, Mount, Namespace, NodeKind, PathSource, ResolveError, Tree};

fn mount(path: &'static str, filesystem: &'static str) -> Mount {
    Mount {
        path,
        filesystem,
        read_only: false,
    }
}

fn namespace() -> Namespace {
    let mut ns = Namespace::new();
    ns.mount(mount("/", "root")).unwrap();
    ns.mount(mount("/data", "disk")).unwrap();
    ns.mount(mount("/data/tmp", "scratch")).unwrap();
    ns
}

#[test]
fn realms_inherit_independent_views_and_change_only_exact_bindings() {
    let mut parent = namespace();
    let mut child = parent.inherit();
    let sibling = parent.inherit();
    child.remount_read_only("/data").unwrap();
    child.replace_mount(mount("/", "boot")).unwrap();
    parent.replace_mount(mount("/data", "other")).unwrap();
    assert_eq!(parent.resolve("/data").unwrap().filesystem, "other");
    assert_eq!(sibling.resolve("/data").unwrap(), mount("/data", "disk"));
    assert_eq!(sibling.resolve("/").unwrap().filesystem, "root");
    assert_eq!(child.resolve("/database").unwrap().filesystem, "boot");
    assert!(child.resolve("//data/./tmp/../file").unwrap().read_only);
    assert_eq!(
        child.resolve("/data/tmp/file").unwrap(),
        mount("/data/tmp", "scratch")
    );
    assert_eq!(child.resolve("/data/../../").unwrap().filesystem, "boot");
    assert_eq!(child.remount_read_only("/data/file"), Err(Error::NotFound));
    assert_eq!(
        child.replace_mount(mount("/missing", "disk")),
        Err(Error::NotFound)
    );
    assert!(!child.resolve("/").unwrap().read_only);
}

#[test]
fn ambiguous_mount_paths_are_rejected_without_changing_the_table() {
    let mut ns = Namespace::new();
    for path in [
        "", "relative", "//", "/a/", "/a//b", "/./b", "/a/../b", "/a\0b",
    ] {
        assert_eq!(ns.mount(mount(path, "disk")), Err(Error::InvalidPath));
        assert_eq!(ns.remount_read_only(path), Err(Error::InvalidPath));
    }
    assert!(ns.is_empty());
    assert_eq!(ns.resolve_path("/", &mut []), Err(ResolveError::NotFound));
    ns.mount(mount("/", "root")).unwrap();
    assert_eq!(
        ns.resolve_path("/", &mut []),
        Err(ResolveError::MissingSource)
    );
    assert_eq!(
        ns.resolve_path(
            "/",
            &mut [("root", &mut Tree::new()), ("root", &mut Tree::new())]
        ),
        Err(ResolveError::AmbiguousSource)
    );
}

#[test]
fn nested_mounts_cover_entries_and_dotdot_restores_the_visible_parent() {
    let mut ns = namespace();
    ns.remount_read_only("/data").unwrap();
    ns.mount(mount("/alias", "disk")).unwrap();
    let mut root = Tree::new();
    let r = root.root().id;
    root.create(r, "data", NodeKind::File).unwrap();
    root.symlink(r, "jump", "/data/tmp").unwrap();
    let mut disk = Tree::new();
    let d = disk.root().id;
    let dir = disk.create(d, "dir", NodeKind::Directory).unwrap();
    let file = disk.create(dir.id, "file", NodeKind::File).unwrap();
    disk.symlink(dir.id, "rel", "../tmp").unwrap();
    let mut tmp = Tree::new();
    let t = tmp.root().id;
    tmp.symlink(t, "out", "../dir").unwrap();
    tmp.symlink(t, "abs", "/alias/dir/file").unwrap();
    let sources: &mut [(&str, &mut dyn PathSource)] = &mut [
        ("root", &mut root),
        ("disk", &mut disk),
        ("scratch", &mut tmp),
    ];
    let nested = ns.resolve_path("//data/dir/rel/.", sources).unwrap();
    assert_eq!(nested.mount.filesystem, "scratch");
    assert_eq!(nested.local_path, b"/");
    assert_eq!(nested.kind, NodeKind::Directory);
    for path in [
        "/jump/out/file",
        "/data/tmp/../dir/file",
        "/jump/../dir//file",
    ] {
        let result = ns.resolve_path(path, sources).unwrap();
        assert_eq!(result.id, file.id);
        assert_eq!(result.kind, NodeKind::File);
        assert_eq!(result.local_path, b"/dir/file");
        assert!(result.mount.read_only);
    }
    let via_alias = ns.resolve_path("/jump/abs", sources).unwrap();
    assert_eq!(via_alias.mount, mount("/alias", "disk"));
    assert_eq!(via_alias.id, file.id);
    assert_eq!(via_alias.into_absolute_path(), b"/alias/dir/file");
    let top = ns.resolve_path("/data/dir/rel/../../..", sources).unwrap();
    assert_eq!(top.mount.path, "/");
    assert_eq!(top.local_path, b"/");
    assert_eq!(top.into_absolute_path(), b"/");
    assert_eq!(
        ns.resolve_path("/alias/dir/rel", sources),
        Err(ResolveError::NotFound)
    );
}

#[test]
fn symlink_budget_is_global_across_mounts_and_counts_repeated_visits() {
    let ns = namespace();
    let mut root = Tree::new();
    let r = root.root().id;
    root.symlink(r, "in", "/data").unwrap();
    root.symlink(r, "loop", "/data/loop").unwrap();
    let mut disk = Tree::new();
    let d = disk.root().id;
    disk.symlink(d, "out", "..").unwrap();
    disk.symlink(d, "loop", "/loop").unwrap();
    let sources: &mut [(&str, &mut dyn PathSource)] =
        &mut [("root", &mut root), ("disk", &mut disk)];
    let forty = "/in/out".repeat(20);
    assert_eq!(ns.resolve_path(&forty, sources).unwrap().mount.path, "/");
    for path in [&format!("{forty}/in"), "/loop"] {
        assert_eq!(
            ns.resolve_path(path, sources),
            Err(ResolveError::TooManySymlinks)
        );
    }
}

#[test]
fn paths_and_expansions_obey_byte_limits_and_do_not_skip_failed_lookups() {
    let ns = namespace();
    let mut tree = Tree::new();
    let r = tree.root().id;
    tree.symlink(r, "empty", "").unwrap();
    tree.symlink(r, "bad", "a\0b").unwrap();
    tree.symlink(r, "more", "//////").unwrap();
    tree.symlink(r, "dangling", "missing").unwrap();
    tree.create(r, "file", NodeKind::File).unwrap();
    let sources: &mut [(&str, &mut dyn PathSource)] = &mut [("root", &mut tree)];
    for path in ["", "relative", "/a\0b", "/empty", "/bad"] {
        assert_eq!(
            ns.resolve_path(path, sources),
            Err(ResolveError::InvalidPath)
        );
    }
    for path in ["/file/", "/file/.", "/file/..", "/file/sub"] {
        assert_eq!(
            ns.resolve_path(path, sources),
            Err(ResolveError::NotDirectory)
        );
    }
    for path in ["/missing/..", "/dangling", &format!("/{}", "x".repeat(255))] {
        assert_eq!(ns.resolve_path(path, sources), Err(ResolveError::NotFound));
    }
    assert_eq!(
        ns.resolve_path("/data", sources),
        Err(ResolveError::MissingSource)
    );
    assert!(ns.resolve_path("/".repeat(4096), sources).is_ok());
    assert!(
        ns.resolve_path(format!("/more{}", "/".repeat(4090)), sources)
            .is_ok()
    );
    for path in [
        "/".repeat(4097),
        format!("/more{}", "/".repeat(4091)),
        format!("/{}", "x".repeat(256)),
    ] {
        assert_eq!(
            ns.resolve_path(path, sources),
            Err(ResolveError::InvalidPath)
        );
    }
}
