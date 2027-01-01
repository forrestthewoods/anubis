//! Build rules for Anubis.
//!
//! This module contains all the build rule implementations:
//! - `cc_rules`: C/C++ compilation rules. Use `cc_binary` and `cc_static_library`
//!   with an explicit `lang` field set to "c" or "cpp" to select the toolchain.
//! - `emscripten`: the config file an Emscripten link runs `emcc` with
//! - `declared_headers`: header lists, their cache key and the `.d` check
//! - `lib_overlay`: case-insensitive library lookup for Windows links on case-sensitive hosts
//! - `cmd_rules`: Command rules for running tools (anubis_cmd)
//! - `nasm_rules`: NASM assembly rules (nasm_objects)
//! - `py_rules`: `py_env` (experimental): run Python in a uv project with Anubis-built natives
//! - `py_wheel`: `py_wheel` (experimental): a Python wheel that carries a `py_package`'s native files
//! - `glibc_rules`: `glibc`, Linux's C library (stub libraries, start files) from Zig's glibc data and sources
//! - `archive_rules`: `archive_zip` and `archive_7z`, packaging files for distribution (need no mode)
//! - `apple_rules`: `macos_app` application bundles
//! - `stage`: staged directories (an executable next to its runtime libraries, an app bundle), keyed and redone whole
//! - `rule_utils`: Shared utility functions for rule implementations

pub mod apple_rules;
pub mod declared_headers;
pub mod cc_rules;
pub mod cmd_rules;
pub mod emscripten;
pub mod glibc_rules;
pub mod ifs_rules;
pub mod lib_overlay;
pub mod nasm_rules;
pub mod py_rules;
pub mod py_wheel;
pub mod rule_utils;
pub mod stage;
pub mod archive_rules;
