//! Emscripten links (`target_platform = "emscripten"`).
//!
//! Compiles are ordinary: the toolchain's `compiler` is Emscripten's clang
//! with the flags `emcc -c -v` shows. Only the link goes through `emcc`,
//! which runs `wasm-ld`, generates the JavaScript that hosts the module and
//! optimizes both. `emcc` is a Python script configured by a Python file;
//! this module writes that file from the toolchain's `emscripten` part.
//!
//! `FROZEN_CACHE` makes `emcc` use the system libraries the Emscripten
//! package ships and fail on one it would have to build (an LTO variant, a
//! port): a link never builds or downloads anything, and never
//! writes into the install.

use crate::toolchain::EmscriptenToolchain;
use crate::util::SlashFix;
use anyhow::Context;
use camino::{Utf8Path, Utf8PathBuf};
use sha2::{Digest, Sha256};

/// Directory of the config files, under the workspace root.
const CONFIG_DIR: &str = ".anubis-out/emscripten";

/// The config file's text. Paths under the workspace root are spelled
/// relative to it and resolved from the file's own location, so the text
/// (and the link's cache key, which names the file by its hash) doesn't
/// depend on where the workspace is.
pub fn config_text(root: &Utf8Path, em: &EmscriptenToolchain) -> String {
    let path = |p: &Utf8Path| match p.strip_prefix(root) {
        Ok(rel) => format!("os.path.join(_root, {:?})", rel.to_owned().slash_fix().as_str()),
        Err(_) => format!("{:?}", p.to_owned().slash_fix().as_str()),
    };
    let up = "os.path.dirname(".repeat(CONFIG_DIR.split('/').count() + 1);
    let close = ")".repeat(CONFIG_DIR.split('/').count() + 1);
    format!(
        "# Written by Anubis from the toolchain's `emscripten` part.\n\
         import os, tempfile\n\
         _root = {up}os.path.abspath(__file__){close}\n\
         # emcc's scratch files go where Anubis's do. With the empty environment\n\
         # tools get, Python would otherwise pick /tmp, or on Windows the\n\
         # working directory: the workspace root.\n\
         tempfile.tempdir = os.path.join(_root, \".anubis-temp\", \"emscripten\")\n\
         os.makedirs(tempfile.tempdir, exist_ok=True)\n\
         # node on Windows aborts at startup without SYSTEMROOT (its random\n\
         # source). Ask Windows where it is, not the user's environment.\n\
         if os.name == \"nt\":\n\
         \x20   import ctypes\n\
         \x20   _windir = ctypes.create_unicode_buffer(260)\n\
         \x20   ctypes.windll.kernel32.GetSystemWindowsDirectoryW(_windir, 260)\n\
         \x20   os.environ[\"SYSTEMROOT\"] = _windir.value\n\
         LLVM_ROOT = {}\n\
         BINARYEN_ROOT = {}\n\
         NODE_JS = {}\n\
         FROZEN_CACHE = True\n",
        path(&em.llvm_root),
        path(&em.binaryen_root),
        path(&em.node),
    )
}

/// Write the config for `em` (once: the file's name is a hash of its text)
/// and return its path, for `emcc --em-config`.
pub fn config_file(root: &Utf8Path, em: &EmscriptenToolchain) -> anyhow::Result<Utf8PathBuf> {
    let text = config_text(root, em);
    let hash: String = Sha256::digest(text.as_bytes()).iter().take(8).map(|b| format!("{b:02x}")).collect();
    let dir = root.join(CONFIG_DIR);
    let path = dir.join(format!("{hash}.config"));
    // The name is the contents, so an existing file of the right size is it.
    if std::fs::metadata(&path).map(|m| m.len()).ok() != Some(text.len() as u64) {
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {dir}"))?;
        // Rename into place: other links may be writing the same file.
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.subsec_nanos());
        let tmp = dir.join(format!("{hash}.{}.{nanos}.{:?}.tmp", std::process::id(), std::thread::current().id()));
        std::fs::write(&tmp, &text).with_context(|| format!("writing {tmp}"))?;
        std::fs::rename(&tmp, &path).with_context(|| format!("renaming {tmp} to {path}"))?;
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_is_relative_to_the_workspace() {
        let em = |root: &str| EmscriptenToolchain {
            python: format!("{root}/toolchains/python/bin/python3").into(),
            node: format!("{root}/toolchains/node/bin/node").into(),
            llvm_root: format!("{root}/toolchains/emscripten/bin").into(),
            binaryen_root: format!("{root}/toolchains/emscripten").into(),
        };
        let a = config_text(Utf8Path::new("/a/ws"), &em("/a/ws"));
        assert_eq!(a, config_text(Utf8Path::new("/b/other"), &em("/b/other")));
        assert!(a.contains("LLVM_ROOT = os.path.join(_root, \"toolchains/emscripten/bin\")\n"), "{a}");
        assert!(a.contains("_root = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))\n"), "{a}");
        assert!(a.ends_with("FROZEN_CACHE = True\n"));
        // A tool outside the workspace keeps its path.
        let outside = config_text(Utf8Path::new("/b/other"), &em("/a/ws"));
        assert!(outside.contains("NODE_JS = \"/a/ws/toolchains/node/bin/node\"\n"), "{outside}");
    }
}
