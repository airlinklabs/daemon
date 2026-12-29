//! Hostile paths and links must never read anything outside of the server folder.
//! Only reads and lists: random writes or deletes could harm the machine if they found a mistake.
//! More cases: PROPTEST_CASES=100000 cargo test --release -p airlink-fs --test fuzz
use airlink_fs::{Root, components};
use proptest::prelude::*;
use std::io::Read;

const SECRET: &[u8] = b"outside";

fn part() -> impl Strategy<Value = String> {
    prop_oneof![
        3 => prop::sample::select(vec!["a", "b", "dir", "up", "abs", "file", "loop", "sub"]).prop_map(String::from),
        2 => prop::sample::select(vec!["..", ".", "", "/", "~", "\\", "..\\..", "\0", "%2e%2e", "…", "a\n", "-rf"]).prop_map(String::from),
        1 => ".{0,12}",
    ]
}
fn path() -> impl Strategy<Value = String> {
    (any::<bool>(), prop::collection::vec(part(), 0..7))
        .prop_map(|(abs, p)| format!("{}{}", if abs { "/" } else { "" }, p.join("/")))
}

proptest! {
    #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::default() })]
    #[test]
    fn parts_are_plain_names(p in path()) {
        if let Ok(c) = components(&p) {
            prop_assert!(c.iter().all(|c| !c.is_empty() && *c != "." && *c != ".." && !c.contains(['/', '\0'])));
        }
    }
    #[test]
    fn nothing_outside_is_read(paths in prop::collection::vec(path(), 1..20)) {
        let tmp = tempfile::tempdir().unwrap();
        let (server, out) = (tmp.path().join("server"), tmp.path().join("outside"));
        std::fs::create_dir_all(out.join("sub")).unwrap();
        std::fs::create_dir_all(server.join("dir")).unwrap();
        for f in ["file", "sub/file", "a"] {
            std::fs::write(out.join(f), SECRET).unwrap();
        }
        std::fs::write(server.join("a"), "inside").unwrap();
        for (target, link) in [("../outside", "up"), (out.to_str().unwrap(), "abs"), ("../../outside/file", "dir/file"), ("loop", "loop")] {
            std::os::unix::fs::symlink(target, server.join(link)).unwrap();
        }
        let root = Root::open(&server, 0, 0).unwrap();
        for p in paths {
            if let Ok(f) = root.read(&p) {
                let mut s = Vec::new();
                let _ = f.take(1 << 16).read_to_end(&mut s);
                prop_assert_ne!(&*s, SECRET, "read outside through {:?}", p);
            }
            if let Ok(l) = root.list(&p) {
                prop_assert!(!l.iter().any(|e| e.name == "sub"), "listed outside through {:?}", p);
            }
        }
    }
}
