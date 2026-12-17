//! Embeds every `harnesses/<name>/` folder of the repo: writes
//! `$OUT_DIR/harnesses.rs` with one `(name, &[(relative path, bytes)])`
//! entry per folder.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

fn main() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../harnesses");
    let root = root.canonicalize().unwrap_or_else(|e| panic!("{}: {e}", root.display()));
    println!("cargo:rerun-if-changed={}", root.display());
    let mut out = String::from("static EMBEDDED: &[(&str, &[(&str, &[u8])])] = &[\n");
    for dir in sorted(&root).into_iter().filter(|p| p.is_dir()) {
        let name = dir.file_name().unwrap().to_string_lossy().into_owned();
        assert!(dir.join("harness.toml").is_file(), "harnesses/{name} has no harness.toml");
        let mut files = Vec::new();
        walk(&dir, &mut files);
        writeln!(out, "    ({name:?}, &[").unwrap();
        for f in files {
            let rel = f.strip_prefix(&dir).unwrap().to_string_lossy().into_owned();
            writeln!(out, "        ({rel:?}, include_bytes!({:?})),", f.display().to_string()).unwrap();
        }
        out.push_str("    ]),\n");
    }
    out.push_str("];\n");
    std::fs::write(PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("harnesses.rs"), out).unwrap();
}

/// `dir`'s entries without dotfiles, by name.
fn sorted(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| !p.file_name().unwrap().to_string_lossy().starts_with('.'))
        .collect();
    v.sort();
    v
}

/// Every file under `dir`, depth first, by name; each one, and each folder,
/// reruns the build when it changes.
fn walk(dir: &Path, files: &mut Vec<PathBuf>) {
    println!("cargo:rerun-if-changed={}", dir.display());
    for p in sorted(dir) {
        if p.is_dir() {
            walk(&p, files);
        } else {
            println!("cargo:rerun-if-changed={}", p.display());
            files.push(p);
        }
    }
}
