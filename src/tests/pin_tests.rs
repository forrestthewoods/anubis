//! Pins in `natron.toml` that must move together.

/// `version` of each `[[toolchain]]` entry, by name.
fn versions() -> std::collections::HashMap<String, String> {
    let text = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/natron.toml")).unwrap();
    let field = |entry: &str, key: &str| {
        entry.lines().find_map(|l| {
            let (k, v) = l.split_once('=')?;
            (k.trim() == key).then(|| v.trim().trim_matches('"').to_owned())
        })
    };
    text.split("[[toolchain]]")
        .skip(1)
        .filter_map(|entry| Some((field(entry, "name")?, field(entry, "version")?)))
        .collect()
}

/// clang reads `__builtin_cpu_supports`' tables with its own numbering, which
/// compiler-rt's cpu_model/x86.c must share, and it changes between releases.
#[test]
fn compiler_rt_matches_llvm() {
    let v = versions();
    for llvm in ["llvm_linux", "llvm_windows", "llvm_macos"] {
        assert_eq!(v.get(llvm), v.get("compiler_rt_src"), "{llvm} and compiler_rt_src must be the same LLVM release");
    }
}
