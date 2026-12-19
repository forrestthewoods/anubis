//! Emscripten targets (`//mode:web_dev`, `//mode:web_release`): build the
//! samples to WebAssembly and run them with the toolchain's node.
//!
//! Needs the toolchains (`anubis install-toolchains`), so it is ignored by
//! default:
//!
//!     cargo test --release --test wasm -- --ignored

use std::path::Path;
use std::process::{Command, Output};

fn anubis(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_anubis"))
        .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")))
        .args(args)
        .output()
        .unwrap()
}

fn text(output: &Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr))
}

/// `anubis run` output of a sample, which must exit 0.
fn run(mode: &str, target: &str, args: &[&str]) -> String {
    let mut all = vec!["--no-tui", "run", "-m", mode, "-t", target, "--"];
    all.extend(args);
    let output = anubis(&all);
    let text = text(&output);
    assert!(output.status.success(), "anubis {all:?} failed:\n{text}");
    text
}

#[test]
#[ignore = "needs the toolchains; run with --ignored"]
fn emscripten_programs_build_and_run_under_node() {
    // C++ exceptions, inline JavaScript, a --pre-js file from the target's
    // linker_flags, and arguments passed through `anubis run`.
    for mode in ["//mode:web_dev", "//mode:web_release"] {
        let out = run(mode, "//samples/wasm/hello:main", &["one", "two"]);
        for line in ["caught: division by zero", "JavaScript says 42", "pre.js ran: yes", "arg: one", "arg: two"] {
            assert!(out.contains(line), "{mode}: missing {line:?} in:\n{out}");
        }
    }

    // The ordinary samples are Emscripten programs too: a C link (emcc), and
    // static libraries archived with Emscripten's llvm-ar.
    assert!(run("//mode:web_dev", "//samples/basic/trivial_c:main", &[]).contains("hello world from C"));
    assert!(run("//mode:web_dev", "//samples/basic/nested_staticlib_cpp:main", &[]).contains("bar::do_bar"));

    // The program is two files, and both are its outputs.
    let json = Path::new(env!("CARGO_TARGET_TMPDIR")).join("wasm_outputs.json");
    let build = anubis(&[
        "--no-tui", "build", "-m", "//mode:web_release", "-t", "//samples/wasm/hello:main",
        "--outputs-json", json.to_str().unwrap(),
    ]);
    assert!(build.status.success(), "{}", text(&build));
    let outputs: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&json).unwrap()).unwrap();
    let files: Vec<&str> = outputs[0]["files"].as_array().unwrap().iter().map(|f| f.as_str().unwrap()).collect();
    assert_eq!(files.len(), 2, "{files:?}");
    let names: Vec<_> = files.iter().map(|f| Path::new(f).file_name().unwrap().to_str().unwrap()).collect();
    assert_eq!(names, ["main.js", "main.wasm"], "{files:?}");
    assert!(files.iter().all(|f| Path::new(f).is_file()), "{files:?}");

    // Everything links into one module: a shared library is an error that says so.
    let shared = anubis(&["--no-tui", "build", "-m", "//mode:web_dev", "-t", "//samples/basic/shared_cpp:main"]);
    assert!(!shared.status.success());
    assert!(text(&shared).contains("Emscripten targets link statically"), "{}", text(&shared));
}
