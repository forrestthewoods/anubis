//! The Linux runtime Anubis builds itself (#331): builds
//! `//tests/linux_runtime:main` in a dynamic and a static runtime mode,
//! checks its ELF files with the toolchain's `llvm-readelf`, and on a Linux
//! host runs it (the program checks compiler-rt builtins, libm and a C++
//! exception across a shared library).
//!
//! - The executable has glibc's start files: one `_start`, one
//!   `_IO_stdin_used`, an ABI note.
//! - It calls glibc's `sqrt` and `log` (imported, versioned), not copies
//!   linked in from the builtins archive (#337).
//! - The shared library exports no runtime: no `_start`, `_IO_stdin_used`,
//!   compiler-rt builtin (`__divti3`, ...) or unwinder (`_Unwind_*`) symbol.
//!
//! Needs the toolchains (`anubis install-toolchains`), so it is `#[ignore]`d:
//!
//!     cargo test --release --test linux_runtime -- --ignored

use std::path::{Path, PathBuf};
use std::process::Command;

fn root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn run(cmd: &mut Command) -> String {
    let output = cmd.output().unwrap();
    let text = format!("{}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
    assert!(output.status.success(), "{cmd:?} failed:\n{text}");
    text
}

/// The files `anubis build --outputs-json` lists for the target in `mode`.
fn build(mode: &str) -> Vec<PathBuf> {
    let name = mode.trim_start_matches("//mode:");
    let json = std::env::temp_dir().join(format!("anubis_linux_runtime_{}_{name}.json", std::process::id()));
    run(Command::new(env!("CARGO_BIN_EXE_anubis")).current_dir(root()).args([
        "build",
        "--no-tui",
        "-m",
        mode,
        "-t",
        "//tests/linux_runtime:main",
        "--outputs-json",
        json.to_str().unwrap(),
    ]));
    let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&json).unwrap()).unwrap();
    std::fs::remove_file(&json).ok();
    v[0]["files"].as_array().unwrap().iter().map(|f| PathBuf::from(f.as_str().unwrap())).collect()
}

/// A symbol table entry from `llvm-readelf`: (name with any `@version`,
/// whether it is defined here, binding).
struct Symbol {
    name: String,
    defined: bool,
    bind: String,
}

fn readelf(args: &[&str], file: &Path) -> String {
    let exe = if cfg!(windows) { "llvm-readelf.exe" } else { "llvm-readelf" };
    run(Command::new(root().join("toolchains/llvm/bin").join(exe)).args(args).arg(file))
}

/// `--dyn-syms` or `--symbols` (`.symtab`) of `file`.
fn symbols(file: &Path, table: &str) -> Vec<Symbol> {
    readelf(&["--wide", table], file)
        .lines()
        .filter_map(|line| {
            // Num: Value Size Type Bind Vis Ndx Name
            let cols: Vec<&str> = line.split_whitespace().collect();
            if cols.len() < 8 || !cols[0].ends_with(':') || cols[0] == "Num:" {
                return None;
            }
            Some(Symbol { name: cols[7].to_owned(), defined: cols[6] != "UND", bind: cols[4].to_owned() })
        })
        .collect()
}

fn base_name(name: &str) -> &str {
    name.split('@').next().unwrap()
}

fn check(mode: &str) {
    let files = build(mode);
    let exe = files.iter().find(|f| f.file_name().unwrap() == "main").unwrap();
    let lib = files.iter().find(|f| f.file_name().unwrap() == "libthrower.so").unwrap();

    // Start files.
    let symtab = symbols(exe, "--symbols");
    let defined = |name: &str| symtab.iter().filter(|s| s.defined && base_name(&s.name) == name).count();
    assert_eq!(defined("_start"), 1, "{mode}: _start");
    assert_eq!(defined("_IO_stdin_used"), 1, "{mode}: _IO_stdin_used");
    assert!(readelf(&["--notes"], exe).contains("NT_GNU_ABI_TAG"), "{mode}: no ABI note");

    // #337: libm from glibc. A local definition in .symtab would mean a
    // copy was linked in.
    for f in ["sqrt", "log"] {
        assert_eq!(defined(f), 0, "{mode}: {f} is defined in the executable");
        let dynsym = symbols(exe, "--dyn-syms");
        assert!(
            dynsym.iter().any(|s| !s.defined && s.name.starts_with(&format!("{f}@GLIBC_"))),
            "{mode}: {f} is not imported from glibc"
        );
    }

    // No mem functions from the builtins either.
    let lib_symtab = symbols(lib, "--symbols");
    for f in ["memcpy", "memset", "memmove"] {
        assert_eq!(defined(f), 0, "{mode}: {f} is defined in the executable");
        assert!(!lib_symtab.iter().any(|s| s.defined && base_name(&s.name) == f), "{mode}: {f} is defined in libthrower.so");
    }

    // The shared library has its own copy of the builtins it uses, hidden.
    let modti3: Vec<&Symbol> = lib_symtab.iter().filter(|s| s.defined && base_name(&s.name) == "__modti3").collect();
    assert!(!modti3.is_empty() && modti3.iter().all(|s| s.bind == "LOCAL"), "{mode}: libthrower.so's __modti3");

    // The shared library exports none of the runtime.
    let runtime = |name: &str| {
        name == "_start"
            || name == "_IO_stdin_used"
            || name.starts_with("_Unwind_")
            || name.starts_with("__emutls")
            || ["__div", "__mod", "__udiv", "__umod", "__trunc", "__extend", "__float", "__fix", "__mul", "__add", "__sub"]
                .iter()
                .any(|p| name.starts_with(p))
    };
    let exported: Vec<String> = symbols(lib, "--dyn-syms")
        .into_iter()
        .filter(|s| s.defined && s.bind != "LOCAL" && runtime(base_name(&s.name)))
        .map(|s| s.name)
        .collect();
    assert!(exported.is_empty(), "{mode}: libthrower.so exports runtime symbols: {exported:?}");

    // The glibc floor: no file (the executable, its shared libraries, the
    // C++ runtime) needs a glibc newer than the stubs' 2.28.
    for f in &files {
        for s in symbols(f, "--dyn-syms").iter().filter(|s| !s.defined) {
            let Some((_, v)) = s.name.split_once("@GLIBC_") else { continue };
            let v: Vec<u32> = v.split('.').map(|n| n.parse().unwrap()).collect();
            assert!(v <= vec![2, 28], "{mode}: {} needs {}", f.display(), s.name);
        }
    }

    if cfg!(target_os = "linux") {
        let out = run(&mut Command::new(exe));
        assert!(out.contains("ok"), "{mode}: {out}");
    }
}

/// One test, so the two builds don't run at once in the same workspace.
#[test]
#[ignore]
fn linux_runtime() {
    check("//mode:linux_dev");
    check("//mode:linux_dev_static");
}
