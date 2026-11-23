//! C and C++ rules: `cc_binary`, `cc_static_library`, `cc_shared_library`
//! and `cc_prebuilt_library`.
//!
//! One build path serves all three: compile each source (cached through the
//! `.d` file), then archive, link a shared library, or link an executable.
//! Libraries pass include dirs, defines and libraries on to dependents;
//! executables get the shared libraries they need placed next to them.

#![allow(unused_variables)]
#![allow(dead_code)]
#![allow(unused_imports)]
#![allow(unused_mut)]

use crate::anubis::{self, AnubisTarget, JobCacheKey};
use crate::util::normalize_path;
use crate::rules::declared_headers::{self, HeaderSet};
use crate::rules::rule_utils::{ensure_directory, ensure_directory_for_file, run_command_verbose, write_response_file, ws_relative, ARCHIVER_RSP_QUOTING};
use crate::util::{self, SlashFix, format_duration};
use crate::{anubis::RuleTypename, Anubis, Rule, RuleTypeInfo};
use crate::{job_system::*, toolchain};
use anyhow::Context;
use camino::{Utf8Path, Utf8PathBuf};
use indexmap::IndexSet;
use itertools::Itertools;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::papyrus::*;
use crate::toolchain::Toolchain;
use crate::{anyhow_loc, bail_loc, bail_loc_if, function_name};
use crate::{anyhow_with_context, bail_with_context, timed_span};
use serde::{de, Deserializer};

// ----------------------------------------------------------------------------
// Public Enums
// ----------------------------------------------------------------------------
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CcLanguage {
    C,
    Cpp,
}

impl CcLanguage {
    fn file_description(&self) -> &'static str {
        match self {
            CcLanguage::C => "c",
            CcLanguage::Cpp => "cpp",
        }
    }
}

impl<'de> Deserialize<'de> for CcLanguage {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        match s.as_str() {
            "c" => Ok(CcLanguage::C),
            "cpp" => Ok(CcLanguage::Cpp),
            _ => Err(de::Error::custom(format!(
                "unknown language '{}', expected 'c' or 'cpp'",
                s
            ))),
        }
    }
}

// ----------------------------------------------------------------------------
// Public Structs
// ----------------------------------------------------------------------------
/// Unified C/C++ binary rule. Use `cc_binary` in ANUBIS files with an explicit
/// `lang` field set to "c" or "cpp" to select the toolchain.
#[rustfmt::skip]
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CcBinary {
    pub name: String,
    pub lang: CcLanguage,
    pub srcs: Vec<Utf8PathBuf>,

    #[serde(default)] pub deps: Vec<AnubisTarget>,
    #[serde(default)] pub compiler_flags: Vec<String>,
    #[serde(default)] pub compiler_defines: Vec<String>,
    #[serde(default)] pub include_dirs: Vec<Utf8PathBuf>,
    /// Every header this binary's own sources may read (see `declared_headers`).
    /// Required when `include_dirs` is set.
    #[serde(default)] pub headers: Option<Vec<Utf8PathBuf>>,
    #[serde(default)] pub libraries: Vec<Utf8PathBuf>,
    #[serde(default)] pub library_dirs: Vec<Utf8PathBuf>,
    /// Apple frameworks to link (`-framework X`); Mach-O targets only.
    #[serde(default)] pub frameworks: Vec<String>,
    /// Extra arguments for this binary's link, after the toolchain's
    /// `linker_flags` and spelled like them: as the linker takes them
    /// (`-sMODULARIZE=1` for an Emscripten target). A file a flag names is
    /// in the link's cache key (see `link_inputs`); name it with `RelPath`.
    #[serde(default)] pub linker_flags: Vec<String>,
    #[serde(default)] pub exe_name: Option<String>,
    /// Files the program reads at run time (Buck's `resources`), staged next
    /// to it at their path relative to this ANUBIS file's directory, e.g.
    /// `assets/cube.obj` -> `bin/assets/cube.obj`. Packaged with it too.
    #[serde(default)] pub resources: Vec<Utf8PathBuf>,

    #[serde(skip_deserializing)]
    target: anubis::AnubisTarget,
}

/// C/C++ library rule, declared as `cc_static_library`, `cc_shared_library`
/// or `py_extension` in ANUBIS files (same fields; `kind` records which).
/// `lang` is "c" or "cpp".
///
/// A `py_extension` is a shared library named `<module><ext_suffix>` (from
/// the toolchain's `python` part) that also depends on the toolchain's
/// Python headers target.
///
/// A shared library links its static deps into itself, so dependents link
/// only the shared library (its import lib on Windows), never those deps.
#[rustfmt::skip]
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CcLibrary {
    pub name: String,
    pub lang: CcLanguage,
    pub srcs: Vec<Utf8PathBuf>,

    #[serde(default)] pub deps: Vec<AnubisTarget>,

    #[serde(default)] pub public_compiler_flags: Vec<String>,
    #[serde(default)] pub public_defines: Vec<String>,
    #[serde(default)] pub public_include_dirs: Vec<Utf8PathBuf>,
    /// Headers dependents may read, transitively like `public_include_dirs`.
    /// Required when `public_include_dirs` is set.
    #[serde(default)] pub public_headers: Option<Vec<Utf8PathBuf>>,
    #[serde(default)] pub public_libraries: Vec<Utf8PathBuf>,
    #[serde(default)] pub public_library_dirs: Vec<Utf8PathBuf>,
    /// Apple frameworks dependents link (`-framework X`), transitively;
    /// Mach-O targets only.
    #[serde(default)] pub public_frameworks: Vec<String>,

    #[serde(default)] pub private_compiler_flags: Vec<String>,
    #[serde(default)] pub private_defines: Vec<String>,
    #[serde(default)] pub private_include_dirs: Vec<Utf8PathBuf>,
    /// Headers only this library's sources may read. Required when
    /// `private_include_dirs` is set.
    #[serde(default)] pub private_headers: Option<Vec<Utf8PathBuf>>,

    /// `py_extension` only: the module name, if it differs from `name`.
    #[serde(default)] pub module: Option<String>,
    /// `cc_shared_library` only: the file name stem, if it differs from
    /// `name` (`lib<output_name>.so`, `<output_name>.dll`). A `select()`
    /// gives a mode its own soname, e.g. a double-precision build.
    #[serde(default)] pub output_name: Option<String>,

    #[serde(skip_deserializing)]
    pub kind: CcLibraryKind,

    #[serde(skip_deserializing)]
    target: anubis::AnubisTarget,
}

/// A library Anubis doesn't build, e.g. the MSVC CRT DLLs or a vendor SDK.
/// Dependents link `libraries` (import libs, static libs, `.so` files),
/// compile with its public include dirs and defines, and get
/// `runtime_files` (`.dll`/`.so`) staged next to their executables, exactly
/// as for a `cc_shared_library`.
#[rustfmt::skip]
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CcPrebuiltLibrary {
    pub name: String,
    #[serde(default)] pub libraries: Vec<Utf8PathBuf>,
    #[serde(default)] pub runtime_files: Vec<Utf8PathBuf>,
    #[serde(default)] pub public_include_dirs: Vec<Utf8PathBuf>,
    /// Required when `public_include_dirs` is set.
    #[serde(default)] pub public_headers: Option<Vec<Utf8PathBuf>>,
    #[serde(default)] pub public_defines: Vec<String>,

    #[serde(skip_deserializing)]
    target: anubis::AnubisTarget,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CcLibraryKind {
    #[default]
    Static,
    Shared,
    PythonExtension,
}

#[derive(Debug)]
pub struct CcObjectArtifact {
    pub object_path: Utf8PathBuf,
}

#[derive(Debug)]
pub struct CcObjectsArtifact {
    pub object_paths: Vec<Utf8PathBuf>,
}

/// Unified artifact for C/C++ build outputs.
/// Contains the build output along with transitive dependency information.
#[derive(Debug, Clone, Default)]
pub struct CcBuildOutput {
    /// Object files produced (for compile steps)
    pub object_files: Vec<Utf8PathBuf>,

    /// This target's library file (for static library archive steps)
    pub library: Option<Utf8PathBuf>,

    /// Transitive library dependencies (accumulated from deps)
    pub transitive_libraries: Vec<Utf8PathBuf>,

    /// Startup objects (e.g. glibc's `crt1.o`) linked into executables only,
    /// never into shared libraries.
    pub startup_objects: Vec<Utf8PathBuf>,

    /// Shared libraries (`.so`/`.dll`) needed at run time, transitively.
    /// Executables get them copied next to themselves.
    pub runtime_files: Vec<Utf8PathBuf>,

    /// Debug files of `runtime_files`, transitively: see [`DebugFile`].
    pub debug_files: Vec<DebugFile>,
}

/// A file that holds a binary's debug symbols outside the binary: a `.pdb`
/// (Windows) or a file of a `.dSYM` bundle (macOS). Linux has none: its
/// debug info is inside the binary. `(path, name)`: `name` is where the
/// file goes relative to the binary's directory (`greet.pdb`,
/// `libgreet.dylib.dSYM/Contents/Info.plist`), which is where debuggers
/// look first. Never needed to run; a package may leave them out
/// (`py_wheel`'s `strip_symbols`).
pub type DebugFile = (Utf8PathBuf, String);

// ----------------------------------------------------------------------------
// Private Structs
// ----------------------------------------------------------------------------

/// Marker artifact for the deps blocker job.
/// This job simply waits for all dependencies to complete before allowing
/// source compilation to begin (ensures generated files exist).
#[derive(Debug)]
struct DepsCompleteMarker;

#[derive(Clone, Debug, Default)]
struct CcExtraArgs {
    pub compiler_flags: IndexSet<String>,
    pub defines: IndexSet<String>,
    pub include_dirs: IndexSet<Utf8PathBuf>,
    /// Declared headers the target's compiles may read.
    pub headers: IndexSet<Utf8PathBuf>,
    pub libraries: IndexSet<Utf8PathBuf>,
    pub library_dirs: IndexSet<Utf8PathBuf>,
    pub frameworks: IndexSet<String>,
}

/// Artifact produced when linking an executable
#[derive(Debug)]
pub struct CompileExeArtifact {
    pub output_file: Utf8PathBuf,
    /// Shared libraries it needs at run time, staged next to it.
    pub runtime_files: Vec<Utf8PathBuf>,
    /// `resources`: (staged path, path relative to the executable's dir).
    pub resources: Vec<(Utf8PathBuf, String)>,
    /// Its own debug files and those of `runtime_files`, staged next to it.
    pub debug_files: Vec<DebugFile>,
}

/// What a C/C++ target produces once its sources are compiled. Everything
/// before that final step (deps, args, compiles) is shared.
#[derive(Clone, Debug)]
enum CcOutputKind {
    Executable,
    StaticLibrary,
    SharedLibrary,
    /// A shared library with an exact file name (a Python extension module).
    Module { file_name: String },
}

/// Inputs to [`build_cc_target`], filled in by each rule type.
struct CcTargetSpec {
    target: AnubisTarget,
    /// Output base name (exe name or library name)
    name: String,
    lang: CcLanguage,
    srcs: Vec<Utf8PathBuf>,
    deps: Vec<AnubisTarget>,
    /// The target's own args, added after its deps' public args.
    own_args: CcExtraArgs,
    kind: CcOutputKind,
    /// Executables: run-time files, as (source, path relative to the exe).
    resources: Vec<(Utf8PathBuf, String)>,
    /// Executables: the target's own `linker_flags`.
    linker_flags: Vec<String>,
}

// ----------------------------------------------------------------------------
// Private Enums
// ----------------------------------------------------------------------------
enum Substep {
    Id(JobId),
    Job(Job),
}

// ----------------------------------------------------------------------------
// Private Traits
// ----------------------------------------------------------------------------
trait CcContextExt<'a> {
    fn get_toolchain(&'a self) -> anyhow::Result<&'a Toolchain>;
    fn get_cc_toolchain(&'a self, lang: CcLanguage) -> anyhow::Result<&'a crate::toolchain::CcToolchain>;
    fn get_args(&self, lang: CcLanguage) -> anyhow::Result<Vec<String>>;
    fn get_compiler(&self, lang: CcLanguage) -> anyhow::Result<&Utf8Path>;
    fn get_linker(&self, lang: CcLanguage) -> anyhow::Result<&Utf8Path>;
    fn get_archiver(&self, lang: CcLanguage) -> anyhow::Result<&Utf8Path>;
}

// ----------------------------------------------------------------------------
// Struct Implementations
// ----------------------------------------------------------------------------
impl CcExtraArgs {
    fn extend_library_public(&mut self, other: &CcLibrary) {
        self.compiler_flags.extend(other.public_compiler_flags.iter().cloned());
        self.defines.extend(other.public_defines.iter().cloned());
        self.include_dirs.extend(other.public_include_dirs.iter().cloned());
        self.headers.extend(other.public_headers.iter().flatten().cloned());
        self.libraries.extend(other.public_libraries.iter().cloned());
        self.library_dirs.extend(other.public_library_dirs.iter().cloned());
        self.frameworks.extend(other.public_frameworks.iter().cloned());
    }

    fn extend_library_private(&mut self, other: &CcLibrary) {
        self.compiler_flags.extend(other.private_compiler_flags.iter().cloned());
        self.defines.extend(other.private_defines.iter().cloned());
        self.include_dirs.extend(other.private_include_dirs.iter().cloned());
        self.headers.extend(other.private_headers.iter().flatten().cloned());
    }

    fn extend(&mut self, other: &CcExtraArgs) {
        self.compiler_flags.extend(other.compiler_flags.iter().cloned());
        self.defines.extend(other.defines.iter().cloned());
        self.include_dirs.extend(other.include_dirs.iter().cloned());
        self.headers.extend(other.headers.iter().cloned());
        self.libraries.extend(other.libraries.iter().cloned());
        self.library_dirs.extend(other.library_dirs.iter().cloned());
        self.frameworks.extend(other.frameworks.iter().cloned());
    }

    fn extend_binary(&mut self, other: &CcBinary) {
        self.compiler_flags.extend(other.compiler_flags.iter().cloned());
        self.defines.extend(other.compiler_defines.iter().cloned());
        self.include_dirs.extend(other.include_dirs.iter().cloned());
        self.headers.extend(other.headers.iter().flatten().cloned());
        self.libraries.extend(other.libraries.iter().cloned());
        self.library_dirs.extend(other.library_dirs.iter().cloned());
        self.frameworks.extend(other.frameworks.iter().cloned());
    }
}

// ----------------------------------------------------------------------------
// Trait Implementations
// ----------------------------------------------------------------------------
impl<'a> CcContextExt<'a> for Arc<JobContext> {
    fn get_toolchain(&'a self) -> anyhow::Result<&'a Toolchain> {
        Ok(self.toolchain.as_ref().ok_or_else(|| anyhow_loc!("No toolchain specified"))?.as_ref())
    }

    fn get_cc_toolchain(&'a self, lang: CcLanguage) -> anyhow::Result<&'a crate::toolchain::CcToolchain> {
        let toolchain = self.get_toolchain()?;
        match lang {
            CcLanguage::C => toolchain.c(),
            CcLanguage::Cpp => toolchain.cpp(),
        }
    }

    fn get_args(&self, lang: CcLanguage) -> anyhow::Result<Vec<String>> {
        let cc_toolchain = self.get_cc_toolchain(lang)?;

        let mut args: Vec<String> = Default::default();
        for flag in &cc_toolchain.compiler_flags {
            args.push(flag.clone());
        }
        for inc_dir in &cc_toolchain.system_include_dirs {
            args.push("-isystem".to_owned());
            args.push(inc_dir.to_string());
        }
        for fw_dir in &cc_toolchain.system_framework_dirs {
            args.push("-iframework".to_owned());
            args.push(fw_dir.to_string());
        }
        // Library dirs and libraries are link-only; link_exe adds them.
        // Passing them here would also make link-only changes invalidate
        // every cached compile.
        for define in &cc_toolchain.defines {
            args.push(format!("-D{}", define));
        }

        Ok(args)
    }

    fn get_compiler(&self, lang: CcLanguage) -> anyhow::Result<&Utf8Path> {
        let cc_toolchain = self.get_cc_toolchain(lang)?;
        Ok(&cc_toolchain.compiler)
    }

    fn get_linker(&self, lang: CcLanguage) -> anyhow::Result<&Utf8Path> {
        let cc_toolchain = self.get_cc_toolchain(lang)?;
        Ok(&cc_toolchain.linker)
    }

    fn get_archiver(&self, lang: CcLanguage) -> anyhow::Result<&Utf8Path> {
        let cc_toolchain = self.get_cc_toolchain(lang)?;
        Ok(&cc_toolchain.archiver)
    }
}

impl anubis::Rule for CcBinary {
    fn is_runnable(&self) -> bool {
        true
    }

    fn name(&self) -> String {
        self.name.clone()
    }

    fn target(&self) -> AnubisTarget {
        self.target.clone()
    }

    fn build(&self, arc_self: Arc<dyn Rule>, ctx: Arc<JobContext>) -> anyhow::Result<Job> {
        bail_loc_if!(ctx.mode.is_none(), "Can not create CcBinary job without a mode");

        let binary = arc_self
            .clone()
            .downcast_arc::<CcBinary>()
            .map_err(|_| anyhow_loc!("Failed to downcast rule [{:?}] to CcBinary", arc_self))?;

        let target_name = self.target.target_name().to_string();
        let target_path = self.target.target_path().to_string();
        let mode_name = ctx.as_ref().mode.as_ref().map_or("modeless", |m| &m.name).to_string();
        Ok(ctx.new_job(
            format!("Build CcBinary Target {} with mode {}", &target_path, &mode_name),
            JobDisplayInfo { verb: "Building", short_name: target_name, detail: target_path },
            Box::new(move |job| build_cc_binary(&binary, job)),
        ))
    }

    fn preload(&self, ctx: Arc<JobContext>) -> anyhow::Result<Vec<JobId>> {
        let results : Vec<JobId> = self.deps.iter()  
            .cloned()
            .map(|dep| ctx.anubis.preload_rule(dep, &ctx))
            .collect::<anyhow::Result<Vec<_>, _>>()?;
        Ok(results)
    }
}

impl crate::papyrus::PapyrusObjectType for CcBinary {
    fn name() -> &'static str {
        &"cc_binary"
    }
}

impl anubis::Rule for CcLibrary {
    fn name(&self) -> String {
        self.name.clone()
    }

    fn target(&self) -> AnubisTarget {
        self.target.clone()
    }

    fn build(&self, arc_self: Arc<dyn Rule>, ctx: Arc<JobContext>) -> anyhow::Result<Job> {
        bail_loc_if!(ctx.mode.is_none(), "Can not create CcLibrary job without a mode");

        let lib = arc_self
            .clone()
            .downcast_arc::<CcLibrary>()
            .map_err(|_| anyhow_loc!("Failed to downcast rule [{:?}] to CcLibrary", arc_self))?;

        let target_name = self.target.target_name().to_string();
        let target_path = self.target.target_path().to_string();
        let mode_name = ctx.as_ref().mode.as_ref().map_or("modeless", |m| &m.name).to_string();
        Ok(ctx.new_job(
            format!("Build {:?} CcLibrary Target {} with mode {}", self.kind, &target_path, &mode_name),
            JobDisplayInfo { verb: "Building", short_name: target_name, detail: target_path },
            Box::new(move |job| build_cc_library(&lib, job)),
        ))
    }

    fn preload(&self, ctx: Arc<JobContext>) -> anyhow::Result<Vec<JobId>> {
        let results : Vec<JobId> = self.deps.iter()
            .cloned()
            .map(|dep| ctx.anubis.preload_rule(dep, &ctx))
            .collect::<anyhow::Result<Vec<_>, _>>()?;
        Ok(results)
    }
}

impl anubis::Rule for CcPrebuiltLibrary {
    fn name(&self) -> String {
        self.name.clone()
    }

    fn target(&self) -> AnubisTarget {
        self.target.clone()
    }

    fn build(&self, arc_self: Arc<dyn Rule>, ctx: Arc<JobContext>) -> anyhow::Result<Job> {
        let rule = arc_self
            .clone()
            .downcast_arc::<CcPrebuiltLibrary>()
            .map_err(|_| anyhow_loc!("Failed to downcast rule [{:?}] to CcPrebuiltLibrary", arc_self))?;
        let target_name = self.target.target_name().to_string();
        let target_path = self.target.target_path().to_string();
        Ok(ctx.new_job(
            format!("Build CcPrebuiltLibrary Target {}", &target_path),
            JobDisplayInfo { verb: "Checking", short_name: target_name, detail: target_path },
            Box::new(move |job| {
                let missing: Vec<&Utf8PathBuf> =
                    rule.libraries.iter().chain(&rule.runtime_files).filter(|f| !f.is_file()).collect();
                bail_loc_if!(
                    !missing.is_empty(),
                    "cc_prebuilt_library {}: files do not exist:\n  {}",
                    rule.target,
                    missing.iter().join("\n  ")
                );
                declared_headers::require(&rule.target, &rule.public_headers, "public_headers", &rule.public_include_dirs, "public_include_dirs")?;
                job.ctx.anubis.verify_directories(&rule.public_include_dirs, "Include")?;
                Ok(JobOutcome::Success(Arc::new(CcBuildOutput {
                    transitive_libraries: rule.libraries.clone(),
                    runtime_files: rule.runtime_files.clone(),
                    ..Default::default()
                })))
            }),
        ))
    }

    fn preload(&self, _ctx: Arc<JobContext>) -> anyhow::Result<Vec<JobId>> {
        Ok(vec![])
    }
}

impl crate::papyrus::PapyrusObjectType for CcPrebuiltLibrary {
    fn name() -> &'static str {
        "cc_prebuilt_library"
    }
}

fn parse_cc_prebuilt_library(t: AnubisTarget, v: &crate::papyrus::Value) -> anyhow::Result<Arc<dyn Rule>> {
    let de = crate::papyrus_serde::ValueDeserializer::new(v);
    let mut rule = CcPrebuiltLibrary::deserialize(de).map_err(|e| anyhow_loc!("{}", e))?;
    rule.target = t;
    Ok(Arc::new(rule))
}

impl JobArtifact for CompileExeArtifact {}
impl JobArtifact for CcObjectArtifact {}
impl JobArtifact for CcObjectsArtifact {}
impl JobArtifact for CcBuildOutput {}
impl JobArtifact for DepsCompleteMarker {}

// ----------------------------------------------------------------------------
// Private Functions
// ----------------------------------------------------------------------------
fn parse_cc_binary(t: AnubisTarget, v: &crate::papyrus::Value) -> anyhow::Result<Arc<dyn Rule>> {
    let de = crate::papyrus_serde::ValueDeserializer::new(v);
    let mut binary = CcBinary::deserialize(de).map_err(|e| anyhow_loc!("{}", e))?;
    binary.target = t;
    Ok(Arc::new(binary))
}

fn parse_cc_library(t: AnubisTarget, v: &crate::papyrus::Value, kind: CcLibraryKind) -> anyhow::Result<Arc<dyn Rule>> {
    let de = crate::papyrus_serde::ValueDeserializer::new(v);
    let mut lib = CcLibrary::deserialize(de).map_err(|e| anyhow_loc!("{}", e))?;
    bail_loc_if!(
        lib.module.is_some() && kind != CcLibraryKind::PythonExtension,
        "`module` is only valid on py_extension [{}]",
        t.target_path()
    );
    bail_loc_if!(
        lib.output_name.is_some() && kind != CcLibraryKind::Shared,
        "`output_name` is only valid on cc_shared_library [{}]",
        t.target_path()
    );
    lib.target = t;
    lib.kind = kind;
    Ok(Arc::new(lib))
}

fn parse_cc_static_library(t: AnubisTarget, v: &crate::papyrus::Value) -> anyhow::Result<Arc<dyn Rule>> {
    parse_cc_library(t, v, CcLibraryKind::Static)
}

fn parse_cc_shared_library(t: AnubisTarget, v: &crate::papyrus::Value) -> anyhow::Result<Arc<dyn Rule>> {
    parse_cc_library(t, v, CcLibraryKind::Shared)
}

fn parse_py_extension(t: AnubisTarget, v: &crate::papyrus::Value) -> anyhow::Result<Arc<dyn Rule>> {
    parse_cc_library(t, v, CcLibraryKind::PythonExtension)
}

fn build_cc_binary(binary: &CcBinary, job: Job) -> anyhow::Result<JobOutcome> {
    declared_headers::require(&binary.target, &binary.headers, "headers", &binary.include_dirs, "include_dirs")?;
    let mut own_args = CcExtraArgs::default();
    own_args.extend_binary(binary);
    let dir = binary.target.get_config_absdir(&job.ctx.anubis.root);
    let resources = binary
        .resources
        .iter()
        .map(|src| {
            let rel = util::strip_prefix(src, &dir)
                .map_err(|_| anyhow_loc!("resource {src} is not under {dir} [{}]", binary.target.target_path()))?;
            Ok((src.clone(), rel.as_str().replace('\\', "/")))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    build_cc_target(
        CcTargetSpec {
            target: binary.target.clone(),
            name: binary.exe_name.clone().unwrap_or_else(|| binary.name.clone()),
            lang: binary.lang,
            srcs: binary.srcs.clone(),
            deps: binary.deps.clone(),
            own_args,
            kind: CcOutputKind::Executable,
            resources,
            linker_flags: binary.linker_flags.clone(),
        },
        job,
    )
}

fn build_cc_library(lib: &CcLibrary, job: Job) -> anyhow::Result<JobOutcome> {
    declared_headers::require(&lib.target, &lib.public_headers, "public_headers", &lib.public_include_dirs, "public_include_dirs")?;
    declared_headers::require(&lib.target, &lib.private_headers, "private_headers", &lib.private_include_dirs, "private_include_dirs")?;
    let mut own_args = CcExtraArgs::default();
    own_args.extend_library_public(lib);
    own_args.extend_library_private(lib);
    let mut deps = lib.deps.clone();
    let kind = match lib.kind {
        CcLibraryKind::Static => CcOutputKind::StaticLibrary,
        CcLibraryKind::Shared => CcOutputKind::SharedLibrary,
        CcLibraryKind::PythonExtension => {
            let python = job.ctx.get_toolchain()?.python()?;
            if let Some(headers) = &python.headers {
                deps.insert(0, headers.clone());
            }
            let module = lib.module.as_deref().unwrap_or(&lib.name);
            CcOutputKind::Module { file_name: format!("{module}{}", python.ext_suffix) }
        }
    };
    build_cc_target(
        CcTargetSpec {
            target: lib.target.clone(),
            name: lib.output_name.clone().unwrap_or_else(|| lib.name.clone()),
            lang: lib.lang,
            srcs: lib.srcs.clone(),
            deps,
            own_args,
            kind,
            resources: Vec::new(),
            linker_flags: Vec::new(),
        },
        job,
    )
}

/// Shared by every C/C++ rule: build deps, compile sources, then defer to a
/// final archive (static library) or link (executable, shared library) step.
fn build_cc_target(spec: CcTargetSpec, job: Job) -> anyhow::Result<JobOutcome> {
    let mode = job
        .ctx
        .mode
        .as_ref()
        .ok_or_else(|| anyhow_loc!("build_cc_target called without a mode. [{}]", spec.target.target_path()))?;
    let lang = spec.lang;
    let cc_toolchain = job.ctx.get_cc_toolchain(lang)?;

    // A C target that links C++ static libraries links as C++, so it gets
    // the C++ runtime those objects need (as clang++ or Bazel would).
    let link_lang = if lang == CcLanguage::C && links_cpp_statically(&job.ctx, mode, &spec.deps)? {
        CcLanguage::Cpp
    } else {
        lang
    };

    // Linked outputs also depend on the toolchain's runtime (libc etc.).
    // A runtime the toolchain builds itself (e.g. a shared libc++) is one
    // of those exe_deps, and can't depend on itself.
    let mut deps = spec.deps.clone();
    if !matches!(spec.kind, CcOutputKind::StaticLibrary) {
        let link_toolchain = job.ctx.get_cc_toolchain(link_lang)?;
        deps.extend(link_toolchain.exe_deps.iter().filter(|dep| **dep != spec.target).cloned());
    }

    // Public args of every library reachable through deps, then our own.
    let mut extra_args = CcExtraArgs::default();
    collect_transitive_public_args(&job.ctx, mode, &deps, &mut extra_args)?;
    extra_args.extend(&spec.own_args);

    let mut child_jobs: Vec<JobId> = Default::default();
    for dep in &deps {
        child_jobs.push(job.ctx.anubis.build_rule(dep, &job.ctx)?);
    }

    job.ctx.anubis.verify_directories(&extra_args.include_dirs, "Include")?;
    job.ctx.anubis.verify_directories(&extra_args.library_dirs, "Library")?;
    job.ctx.anubis.verify_directories(&cc_toolchain.system_include_dirs, "System include")?;
    job.ctx.anubis.verify_directories(&cc_toolchain.system_framework_dirs, "System framework")?;
    job.ctx.anubis.verify_directories(&cc_toolchain.library_dirs, "Toolchain library")?;

    // Checked here, not at preload: this job starts after any
    // `deploy_into_workspace` dep below it has written its files.
    let missing: Vec<&str> = spec.srcs.iter().filter(|src| !src.is_file()).map(|src| src.as_str()).collect();
    bail_loc_if!(
        !missing.is_empty(),
        "[{}] source files do not exist:\n  {}\nA file generated by a deploy_into_workspace rule must be named with RelPath/RelPaths (not glob, \
         which runs before the deploy), and the deploy must be in this target's deps.",
        spec.target.target_path(),
        missing.join("\n  ")
    );

    // Every compile of this target sees the same declared headers. Moved
    // out, so the per-source clone of `extra_args` doesn't copy them.
    let headers = Arc::new(HeaderSet::new(&std::mem::take(&mut extra_args.headers), job.ctx.anubis.build_cache.as_ref()));
    for src in &spec.srcs {
        let src_lang = source_lang(src, lang, &spec.target)?;
        match build_cc_file(src.clone(), &spec.target, job.ctx.clone(), extra_args.clone(), headers.clone(), src_lang)? {
            Substep::Job(child_job) => {
                child_jobs.push(child_job.id);
                job.ctx.job_system.add_job(child_job)?;
            }
            Substep::Id(child_job_id) => child_jobs.push(child_job_id),
        }
    }

    // Continuation: archive or link everything the child jobs produced.
    let (verb, step) = match spec.kind {
        CcOutputKind::StaticLibrary => ("Archiving", "create archive"),
        CcOutputKind::Executable | CcOutputKind::SharedLibrary | CcOutputKind::Module { .. } => ("Linking", "link"),
    };
    let display = JobDisplayInfo {
        verb,
        short_name: spec.name.clone(),
        detail: spec.target.target_path().to_string(),
    };
    let blocked_by = child_jobs.clone();
    let final_step = move |final_job: Job| -> anyhow::Result<JobOutcome> {
        let ctx = final_job.ctx.clone();
        match spec.kind {
            CcOutputKind::StaticLibrary => archive_static_library(&child_jobs, &spec.target, &spec.name, ctx, lang),
            _ => link_cc(&child_jobs, &spec.target, &spec.kind, &spec.name, ctx, &extra_args, link_lang, &spec.resources, &spec.linker_flags),
        }
    };
    let continuation_job = job.ctx.new_job(format!("{} ({})", job.desc, step), display, Box::new(final_step));

    Ok(JobOutcome::Deferred(JobDeferral {
        blocked_by,
        continuation_job,
    }))
}

/// The toolchain that compiles `src`: the target's, except Objective-C
/// (`.m`), which is a C dialect and compiles with the C toolchain in any
/// target. Objective-C++ (`.mm`) needs the C++ toolchain and runtime, so it
/// belongs in a `lang = "cpp"` target. Clang picks the dialect from the
/// extension; the toolchains' `objc_flags` (e.g. `-fobjc-arc`) are added.
fn source_lang(src: &Utf8Path, lang: CcLanguage, target: &AnubisTarget) -> anyhow::Result<CcLanguage> {
    match src.extension() {
        Some("m") => Ok(CcLanguage::C),
        Some("mm") if lang == CcLanguage::Cpp => Ok(CcLanguage::Cpp),
        Some("mm") => bail_loc!(
            "{} is Objective-C++; it needs lang = \"cpp\". [{}]",
            src,
            target.target_path()
        ),
        _ => Ok(lang),
    }
}

/// Add the public args (flags, defines, include dirs, libraries) of every
/// `CcLibrary` reachable from `deps`, not just the direct ones, the way
/// CMake's PUBLIC and Bazel's `cc_library` propagate. Pre-order DFS, so a
/// direct dep's args come before those of its own deps; each library is
/// visited once.
/// True if linking `deps` pulls in C++ objects: a C++ static library
/// reachable through static libraries. A shared library brings its own
/// runtime along, so the walk stops there.
fn links_cpp_statically(ctx: &Arc<JobContext>, mode: &crate::toolchain::Mode, deps: &[AnubisTarget]) -> anyhow::Result<bool> {
    let mut visited: HashSet<AnubisTarget> = HashSet::new();
    let mut stack: Vec<AnubisTarget> = deps.to_vec();
    while let Some(dep) = stack.pop() {
        if !visited.insert(dep.clone()) {
            continue;
        }
        if let Ok(lib) = ctx.anubis.get_rule(&dep, mode)?.downcast_arc::<CcLibrary>() {
            if lib.kind == CcLibraryKind::Static {
                if lib.lang == CcLanguage::Cpp {
                    return Ok(true);
                }
                stack.extend(lib.deps.iter().cloned());
            }
        }
    }
    Ok(false)
}

fn collect_transitive_public_args(
    ctx: &Arc<JobContext>,
    mode: &crate::toolchain::Mode,
    deps: &[AnubisTarget],
    extra_args: &mut CcExtraArgs,
) -> anyhow::Result<()> {
    let mut visited: HashSet<AnubisTarget> = HashSet::new();
    let mut stack: Vec<AnubisTarget> = deps.iter().rev().cloned().collect();
    while let Some(dep) = stack.pop() {
        if !visited.insert(dep.clone()) {
            continue;
        }
        let dep_rule = ctx.anubis.get_rule(&dep, mode)?;
        if let Some(lib) = dep_rule.clone().downcast_arc::<CcLibrary>().ok() {
            extra_args.extend_library_public(&lib);
            stack.extend(lib.deps.iter().rev().cloned());
        } else if let Ok(lib) = dep_rule.downcast_arc::<CcPrebuiltLibrary>() {
            extra_args.include_dirs.extend(lib.public_include_dirs.iter().cloned());
            extra_args.headers.extend(lib.public_headers.iter().flatten().cloned());
            extra_args.defines.extend(lib.public_defines.iter().cloned());
        }
    }
    Ok(())
}

/// What the child jobs of a C/C++ target produced, gathered for the final
/// archive or link step.
#[derive(Default)]
struct CollectedInputs {
    object_files: Vec<Utf8PathBuf>,
    /// Libraries in link order: direct deps first, then theirs.
    libraries: IndexSet<Utf8PathBuf>,
    startup_objects: IndexSet<Utf8PathBuf>,
    runtime_files: IndexSet<Utf8PathBuf>,
    debug_files: IndexSet<DebugFile>,
}

fn collect_inputs(ctx: &Arc<JobContext>, child_jobs: &[JobId]) -> anyhow::Result<CollectedInputs> {
    let mut c = CollectedInputs::default();
    for job_id in child_jobs {
        let job_result = ctx.job_system.get_result(*job_id)?;
        if let Ok(r) = job_result.cast::<CcBuildOutput>() {
            c.object_files.extend(r.object_files.iter().cloned());
            if let Some(lib) = &r.library {
                c.libraries.insert(lib.clone());
            }
            c.libraries.extend(r.transitive_libraries.iter().cloned());
            c.startup_objects.extend(r.startup_objects.iter().cloned());
            c.runtime_files.extend(r.runtime_files.iter().cloned());
            c.debug_files.extend(r.debug_files.iter().cloned());
        } else if let Ok(r) = job_result.cast::<CcObjectArtifact>() {
            // A single object or library (nasm_static_library, ifs_stub_library)
            c.libraries.insert(r.object_path.clone());
        } else if let Ok(r) = job_result.cast::<CcObjectsArtifact>() {
            // Multiple objects (nasm_objects)
            c.object_files.extend(r.object_paths.iter().cloned());
        }
    }
    Ok(c)
}

fn build_cc_file(
    src_abspath: Utf8PathBuf,
    target: &AnubisTarget,
    ctx: Arc<JobContext>,
    extra_args: CcExtraArgs,
    headers: Arc<HeaderSet>,
    lang: CcLanguage,
) -> anyhow::Result<Substep> {
    let src_filename = crate::file_name!(src_abspath)?.to_string();
    // One flat directory per target; the object's name carries a hash of
    // the source's path (see `Anubis::intermediate_name`).
    let build_dir = ctx.anubis.out_dir(&ctx.mode, &target, "cc_build").slash_fix();
    let obj_ext = ctx.mode.as_ref().ok_or_else(|| anyhow_loc!("C/C++ compile needs a mode"))?.object_extension();
    let output_file = build_dir.join(ctx.anubis.intermediate_name(&src_abspath, obj_ext)).slash_fix();
    ensure_directory(build_dir.as_ref())?;

    // Scheduling hint key: the object path names mode, target and source;
    // make it workspace-relative so it survives moving the checkout.
    let hint_key = format!(
        "cc_compile:{}",
        output_file.strip_prefix(&ctx.anubis.root).map(|p| p.as_str()).unwrap_or(output_file.as_str())
    );
    let priority = ctx.anubis.hints.expected_ms(&hint_key);

    let ctx2 = ctx.clone();
    let src_abspath2 = src_abspath.clone();
    let job_fn = move |job| -> anyhow::Result<JobOutcome> {
        let mut args = ctx2.get_args(lang)?;

        args.push("-c".into()); // compile object file, do not link

        // Keep the workspace's location out of the object (#272): debug
        // info and `__FILE__` name files relative to the workspace root,
        // and CodeView doesn't record the compiler's command line.
        let root = &ctx2.anubis.root;
        args.push(format!("-ffile-prefix-map={root}/="));
        args.push("-ffile-compilation-dir=.".into());
        if obj_ext == "obj" {
            args.push("-gno-codeview-command-line".into()); // unused (a -Werror) elsewhere
        }

        if matches!(src_abspath2.extension(), Some("m" | "mm")) {
            args.extend(ctx2.get_cc_toolchain(lang)?.objc_flags.iter().cloned());
        }

        for dir in &extra_args.include_dirs {
            args.push(format!("-I{}", dir));
        }

        for flag in &extra_args.compiler_flags {
            args.push(flag.clone());
        }

        for define in &extra_args.defines {
            args.push(format!("-D{}", define));
        }

        // The .d lists every file the compile read (see declared_headers).
        let dep_file = output_file.with_extension("d");
        args.push("-MF".into());
        args.push(ws_relative(&dep_file, root).to_string());

        // Relative: CodeView records the object's path as given.
        args.push("-o".into());
        args.push(ws_relative(&output_file, root).to_string());

        if ctx2.anubis.verbose_tools {
            args.push("-v".into()); // verbose
            args.push("-H".into()); // include hierarchy
        }

        args.push(src_abspath2.to_string());

        let compiler = ctx2.get_compiler(lang)?;
        let success = || -> anyhow::Result<JobOutcome> {
            Ok(JobOutcome::Success(Arc::new(CcBuildOutput {
                object_files: vec![output_file.clone()],
                ..Default::default()
            })))
        };

        // Cache lookup. The manifest key covers tool, argv (with this
        // action's output dir abstracted away), the source and the names of
        // the declared headers it can see; the headers the compile read are
        // checked against the manifest's entries.
        let cache = ctx2.anubis.build_cache.as_ref();
        let make_manifest_key = |cache: &crate::build_cache::BuildCache| -> anyhow::Result<Option<crate::build_cache::Digest>> {
            let mut kb = cache.key_for_command(CC_COMPILE_KEY, compiler, &args, Some(ws_relative(&build_dir, root)))?;
            if !cache.key_add_files(&mut kb, std::slice::from_ref(&src_abspath2))? {
                return Ok(None); // missing source: let the compiler report it
            }
            headers.key_add(&mut kb)?;
            Ok(Some(kb.finish()))
        };
        let manifest_key = match cache {
            Some(cache) => make_manifest_key(cache)?,
            None => None,
        };
        if let (Some(cache), Some(mk)) = (cache, manifest_key.as_ref()) {
            if let Some(result_key) = cache.lookup_manifest(mk)? {
                if cache.restore(&result_key, &build_dir)? {
                    cache.record_hit();
                    tracing::debug!("cache hit: {output_file}");
                    return success();
                }
            }
            cache.record_miss();
            tracing::debug!("cache miss: {output_file}");
        }

        crate::build_cache::remove_outputs([output_file.as_path()])?;
        let verbose = ctx2.anubis.verbose_tools;
        let started = std::time::SystemTime::now();
        let (output, compile_duration) = {
            let _span = tracing::info_span!("compile", file = %src_filename).entered();
            let compile_start = std::time::Instant::now();
            let output = run_command_verbose(compiler.as_ref(), &args, verbose, &ctx2.anubis.root)?;
            (output, compile_start.elapsed())
        };

        if output.status.success() {
            ctx2.anubis.hints.record(&hint_key, compile_duration);
            let cc_tc = ctx2.get_cc_toolchain(lang)?;
            let system_dirs: Vec<Utf8PathBuf> =
                cc_tc.system_include_dirs.iter().chain(&cc_tc.system_framework_dirs).chain(&cc_tc.system_files).cloned().collect();
            let dep_paths = declared_headers::check_depfile(&dep_file, &ctx2.anubis.root, &src_abspath2, &headers, &system_dirs)?;

            let cmd_filepath = output_file.with_extension("command.txt");
            let cmd_str : String = std::iter::once(compiler.as_str())
                .chain(args.iter().map(|a| a.as_str()))
                .join(" ");
            fs::write(cmd_filepath, cmd_str)?;

            if let (Some(cache), Some(mk)) = (cache, manifest_key.as_ref()) {
                // Not stored if a file the compile read (the source included)
                // changed after it started. A declared header deleted during
                // the compile is not caught (see #207, #209).
                if let Some((result_key, inputs)) = cache.compile_result_key(mk, &dep_paths, started)? {
                    cache.store(
                        &result_key,
                        &build_dir,
                        &[crate::build_cache::ActionOutput { path: output_file.clone(), optional: false }],
                    )?;
                    cache.record_manifest(mk, inputs, &result_key)?;
                }
            }

            success()
        } else {
            tracing::error!(
                source_file = %src_filename,
                exit_code = output.status.code(),
                compile_time_ms = compile_duration.as_millis(),
                stdout = %String::from_utf8_lossy(&output.stdout),
                stderr = %String::from_utf8_lossy(&output.stderr),
                "Compilation failed"
            );

            bail_loc!(
                "Command completed with error status [{}].\n  Args: {}\n  stdout: {}\n  stderr: {}",
                output.status,
                args.join(" "),
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            )
        }
    };

    let filename = src_abspath.file_name().unwrap_or(src_abspath.as_str()).to_string();
    let compile_display = JobDisplayInfo {
        verb: "Compiling",
        short_name: filename,
        detail: src_abspath.to_string(),
    };
    Ok(Substep::Job(ctx.new_job(
        format!("Compile {} file [{}]", lang.file_description(), &src_abspath),
        compile_display,
        Box::new(job_fn),
    ).with_priority(priority)))
}

fn archive_static_library(
    child_jobs: &[JobId],
    target: &AnubisTarget,
    name: &str,
    ctx: Arc<JobContext>,
    lang: CcLanguage,
) -> anyhow::Result<JobOutcome> {
    // Objects go in the archive; everything else passes through to dependents.
    let CollectedInputs { object_files, libraries: transitive_libraries, startup_objects, runtime_files, debug_files } =
        collect_inputs(&ctx, child_jobs)?;
    check_runtime_file_names(target, &runtime_files)?;

    let mut args: Vec<String> = vec![ARCHIVER_RSP_QUOTING.to_owned()];
    if ctx.anubis.verbose_tools {
        args.push("rcsv".to_owned());
    } else {
        args.push("rcs".to_owned());
    }

    let build_dir = ctx.anubis.out_dir(&ctx.mode, target, "lib").slash_fix();
    ensure_directory(build_dir.as_ref())?;

    let output_file = build_dir.join(name).with_extension("lib").slash_fix();
    args.push(output_file.to_string());

    let response_filepath = build_dir.join(name).with_extension("rsp").slash_fix();
    args.push(format!("@{}", response_filepath));

    let archiver = ctx.get_archiver(lang)?;
    let success = || -> anyhow::Result<JobOutcome> {
        Ok(JobOutcome::Success(Arc::new(CcBuildOutput {
            object_files: Vec::new(), // Archive doesn't expose object files
            library: Some(output_file.clone()),
            transitive_libraries: transitive_libraries.iter().cloned().collect(),
            startup_objects: startup_objects.iter().cloned().collect(),
            runtime_files: runtime_files.iter().cloned().collect(),
            debug_files: debug_files.iter().cloned().collect(),
        })))
    };

    // Cache: archiver + args + the ordered object digests.
    let cache = ctx.anubis.build_cache.as_ref();
    let cache_key = match cache {
        Some(cache) => {
            let mut kb = cache.key_for_command("cc_archive", archiver, &args, Some(&build_dir))?;
            cache.key_add_files(&mut kb, &object_files)?.then(|| kb.finish())
        }
        None => None,
    };
    if let (Some(cache), Some(key)) = (cache, cache_key.as_ref()) {
        if cache.restore(key, &build_dir)? {
            cache.record_hit();
            return success();
        }
        cache.record_miss();
        tracing::debug!("cache miss: {output_file}");
    }

    // Delete existing archive to ensure clean build (llvm-ar updates in place)
    crate::build_cache::remove_outputs([output_file.as_path()])?;

    let object_args: Vec<String> = object_files.iter().map(|p| p.to_string()).collect();
    write_response_file(&response_filepath, &object_args, false)?;
    let link_args_str = object_args.join(" ");

    let verbose = ctx.anubis.verbose_tools;
    let output = {
        let _span = tracing::info_span!("archive", target = %name).entered();
        run_command_verbose(archiver.as_ref(), &args, verbose, &ctx.anubis.root)?
    };

    if output.status.success() {
        if let (Some(cache), Some(key)) = (cache, cache_key.as_ref()) {
            cache.store(key, &build_dir, &[crate::build_cache::ActionOutput { path: output_file.clone(), optional: false }])?;
        }
        success()
    } else {
        tracing::error!(
            target = %target.target_path(),
            binary_name = %name,
            exit_code = output.status.code(),
            stdout = %String::from_utf8_lossy(&output.stdout),
            stderr = %String::from_utf8_lossy(&output.stderr),
            "Archive creation failed"
        );

        bail_loc!(
            "Archive command completed with error status [{}].\n  Args: {}\n  stdout: {}\n  stderr: {}",
            output.status,
            args.join(" ") + " " + &link_args_str,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    }
}

/// Link an executable or a shared library from the child jobs' outputs.
///
/// Output layout, in the target's `bin` dir:
/// - executable: `<name>` / `<name>.exe` (+ `.pdb`)
/// - Linux shared library: `lib<name>.so` (soname `lib<name>.so`)
/// - Windows shared library: `<name>.dll` + import lib `<name>.lib` (+ `.pdb`)
///
/// Shared libraries an executable needs at run time are copied (hard
/// linked) next to it; on Linux, executables and shared libraries also get
/// `RUNPATH=$ORIGIN` so they find each other there.
fn link_cc(
    child_jobs: &[JobId],
    target: &AnubisTarget,
    kind: &CcOutputKind,
    name: &str,
    ctx: Arc<JobContext>,
    extra_args: &CcExtraArgs,
    lang: CcLanguage,
    resources: &[(Utf8PathBuf, String)],
    target_linker_flags: &[String],
) -> anyhow::Result<JobOutcome> {
    let shared = matches!(kind, CcOutputKind::SharedLibrary | CcOutputKind::Module { .. });
    let inputs = collect_inputs(&ctx, child_jobs)?;

    let mode = ctx.mode.as_ref().unwrap();
    let flavor = LinkerFlavor::for_mode(mode)?;
    let is_msvc_linker = flavor == LinkerFlavor::Coff;
    // The linker is `emcc`, a compiler driver: it takes `-Wl,` flags as
    // they are, and writes `<name>.js` with `<name>.wasm` next to it.
    let is_emcc = flavor == LinkerFlavor::Emscripten;
    bail_loc_if!(
        is_emcc && shared,
        "{}: Emscripten targets link statically; shared libraries and Python extensions aren't supported in mode {}",
        target.target_path(),
        mode.name
    );

    // Build linker-specific arguments (NOT compiler args)
    let mut args: Vec<String> = Vec::new();
    let cc_toolchain = ctx.get_cc_toolchain(lang)?;

    // The target's own flags follow the toolchain's, so they win (`-O1`
    // after `-O2`), and are spelled the same way.
    for flag in cc_toolchain.linker_flags.iter().chain(target_linker_flags) {
        if is_emcc {
            // `emcc` runs Emscripten's `file_packager` launcher for these,
            // which starts whatever `python3` it finds and writes into the
            // install.
            bail_loc_if!(
                flag.starts_with("--embed-file") || flag.starts_with("--preload-file"),
                "{}: {flag} isn't supported: it runs a Python Anubis doesn't control",
                target.target_path()
            );
            args.push(flag.clone());
        } else if let Some(stripped) = flag.strip_prefix("-Wl,") {
            // Split comma-separated flags that were passed through -Wl,
            args.extend(stripped.split(',').filter(|p| !p.is_empty()).map(str::to_owned));
        } else if shared && flag.starts_with("--dynamic-linker") {
            // The program interpreter belongs to executables only.
        } else {
            args.push(flag.clone());
        }
    }

    let lib_dir_arg = |dir: &Utf8Path| {
        if is_msvc_linker { format!("/LIBPATH:{}", dir) } else { format!("-L{}", dir) }
    };
    args.extend(cc_toolchain.library_dirs.iter().map(|d| lib_dir_arg(d)));
    args.extend(extra_args.library_dirs.iter().map(|d| lib_dir_arg(d)));

    // Library names in any casing (`#pragma comment(lib, "Ole32.lib")`)
    // on a case-sensitive host: see `lib_overlay`.
    let lib_overlay = if is_msvc_linker && cc_toolchain.case_insensitive_library_dirs {
        // lld-link uses only the last /vfsoverlay, which would be ours.
        bail_loc_if!(
            args.iter().any(|a| a.get(1..12).is_some_and(|f| f.eq_ignore_ascii_case("vfsoverlay:"))),
            "Toolchain linker_flags pass /vfsoverlay, which `case_insensitive_library_dirs` replaces. Use one or the other."
        );
        let dirs: Vec<Utf8PathBuf> =
            cc_toolchain.library_dirs.iter().chain(extra_args.library_dirs.iter()).cloned().collect();
        let overlay = super::lib_overlay::lib_overlay(&ctx.anubis.root, &dirs)?;
        args.push(format!("/vfsoverlay:{}", overlay.path));
        Some(overlay)
    } else {
        None
    };

    args.extend(inputs.object_files.iter().map(|p| p.to_string()));
    if !shared {
        args.extend(inputs.startup_objects.iter().map(|p| p.to_string()));
    }
    // Libraries: direct deps + transitive deps in order
    args.extend(inputs.libraries.iter().map(|p| p.to_string()));

    // Libraries by name: toolchain, then target
    for lib in cc_toolchain.libraries.iter().chain(extra_args.libraries.iter()) {
        let lib_str = lib.as_str();
        if !is_msvc_linker {
            args.push(format!("-l{}", lib_str));
        } else if lib_str.ends_with(".lib") {
            args.push(lib_str.to_owned());
        } else {
            args.push(format!("{}.lib", lib_str));
        }
    }

    // Apple frameworks: toolchain, then target (transitively from deps).
    let frameworks: IndexSet<&String> = cc_toolchain.frameworks.iter().chain(extra_args.frameworks.iter()).collect();
    if !frameworks.is_empty() {
        if flavor != LinkerFlavor::MachO {
            bail_loc!(
                "{} links frameworks ({}), which only exist for macOS targets; select them on target_platform",
                target.target_path(),
                frameworks.iter().join(", ")
            );
        }
        for fw in frameworks {
            args.push("-framework".into());
            args.push(fw.clone());
        }
    }

    let bin_dir = ctx.anubis.out_dir(&ctx.mode, target, "bin").slash_fix();
    // An executable links into its own directory and `bin/` is staged from
    // it plus the runtime libraries (see `stage`), so `bin/` holds only
    // what the stage placed. A shared library links straight into `bin/`.
    let link_dir = if shared { bin_dir.clone() } else { ctx.anubis.out_dir(&ctx.mode, target, "link").slash_fix() };
    ensure_directory(link_dir.as_ref())?;
    let output_file = match (kind, flavor) {
        (CcOutputKind::Module { file_name }, _) => link_dir.join(file_name),
        (CcOutputKind::SharedLibrary, LinkerFlavor::Coff) => link_dir.join(format!("{name}.dll")),
        (CcOutputKind::SharedLibrary, LinkerFlavor::Elf) => link_dir.join(format!("lib{name}.so")),
        (CcOutputKind::SharedLibrary, LinkerFlavor::MachO) => link_dir.join(format!("lib{name}.dylib")),
        (_, LinkerFlavor::Coff) => link_dir.join(format!("{name}.exe")),
        (_, LinkerFlavor::Emscripten) => link_dir.join(format!("{name}.js")),
        (_, _) => link_dir.join(name),
    };
    // A shared library's own file goes next to the executable with its deps'.
    check_runtime_file_names(target, shared.then_some(&output_file).into_iter().chain(&inputs.runtime_files))?;
    // What dependents link against: the .so/.dylib itself, or the DLL's import lib.
    let link_library = match (shared, is_msvc_linker) {
        (true, true) => Some(output_file.with_extension("lib")),
        (true, false) => Some(output_file.clone()),
        (false, _) => None,
    };

    let mut outputs = vec![crate::build_cache::ActionOutput { path: output_file.clone(), optional: false }];
    if is_emcc {
        // Optional: `-sSINGLE_FILE` puts the module inside the `.js`.
        outputs.push(crate::build_cache::ActionOutput { path: output_file.with_extension("wasm"), optional: true });
    }
    // The outputs that are debug files (see `DebugFile`).
    let mut debug_outputs: Vec<Utf8PathBuf> = Vec::new();
    if shared {
        match flavor {
            LinkerFlavor::Coff => {
                let implib = output_file.with_extension("lib");
                args.push("/DLL".into());
                args.push(format!("/IMPLIB:{}", implib));
                outputs.push(crate::build_cache::ActionOutput { path: implib, optional: false });
                outputs.push(crate::build_cache::ActionOutput { path: output_file.with_extension("exp"), optional: true });
            }
            LinkerFlavor::Elf => {
                args.push("-shared".into());
                if let CcOutputKind::Module { file_name } = kind {
                    args.push(format!("-soname={file_name}"));
                    // Export only the module's init function, as a Windows .pyd
                    // does: everything else (our code, static deps, libc++)
                    // stays private to this module.
                    let module = file_name.split('.').next().unwrap_or(file_name);
                    let script = ctx.anubis.out_dir(&ctx.mode, target, "link").join(format!("{name}.exports"));
                    ensure_directory(script.parent().unwrap().as_ref())?;
                    // Written only when it changes, so a build with nothing to
                    // do touches no file.
                    let text = format!("{{ global: PyInit_{module}; local: *; }};\n");
                    if std::fs::read_to_string(&script).ok().as_deref() != Some(text.as_str()) {
                        std::fs::write(&script, &text).with_context(|| format!("writing {script}"))?;
                        if let Some(cache) = &ctx.anubis.build_cache {
                            cache.invalidate(&script);
                        }
                    }
                    args.push(format!("--version-script={script}"));
                } else {
                    args.push(format!("-soname=lib{name}.so"));
                }
            }
            LinkerFlavor::MachO => {
                bail_loc_if!(matches!(kind, CcOutputKind::Module { .. }), "{target}: Python extensions aren't supported for macOS yet");
                // Found through the loader's rpath, like an ELF soname
                // through $ORIGIN.
                args.push("-dylib".into());
                args.push("-install_name".into());
                args.push(format!("@rpath/lib{name}.dylib"));
            }
            LinkerFlavor::Emscripten => unreachable!("checked above"),
        }
    }
    if shared || !inputs.runtime_files.is_empty() {
        match flavor {
            LinkerFlavor::Coff | LinkerFlavor::Emscripten => {}
            LinkerFlavor::Elf => args.push("-rpath=$ORIGIN".into()),
            // The directory of the binary doing the loading: the executable,
            // or a dylib loading its own deps. Both sit in one directory.
            LinkerFlavor::MachO => {
                args.push("-rpath".into());
                args.push("@loader_path".into());
            }
        }
    }
    // Mach-O keeps debug info in the object files, and the binary points at
    // them by path (the "debug map"). Make those paths workspace-relative,
    // so the output doesn't depend on where the checkout is, and gather the
    // DWARF into a .dSYM next to the binary when the toolchain has dsymutil.
    let dsym = match (flavor, &cc_toolchain.dsymutil) {
        (LinkerFlavor::MachO, dsymutil) if !dsymutil.as_str().is_empty() && !matches!(kind, CcOutputKind::StaticLibrary) => {
            let bundle = Utf8PathBuf::from(format!("{output_file}.dSYM"));
            let file_name = crate::file_name!(output_file)?.to_owned();
            debug_outputs.push(bundle.join("Contents/Info.plist"));
            debug_outputs.push(bundle.join("Contents/Resources/DWARF").join(&file_name));
            debug_outputs.push(bundle.join("Contents/Resources/Relocations/aarch64").join(format!("{file_name}.yml")));
            outputs.push(crate::build_cache::ActionOutput { path: bundle.join("Contents/Info.plist"), optional: false });
            outputs.push(crate::build_cache::ActionOutput {
                path: bundle.join("Contents/Resources/DWARF").join(&file_name),
                optional: false,
            });
            // LLVM's dsymutil also writes the relocations it applied, for
            // tools that rebuild the dSYM later.
            outputs.push(crate::build_cache::ActionOutput {
                path: bundle.join("Contents/Resources/Relocations/aarch64").join(format!("{file_name}.yml")),
                optional: true,
            });
            Some((dsymutil.clone(), bundle))
        }
        _ => None,
    };
    if flavor == LinkerFlavor::MachO {
        args.push("-oso_prefix".into());
        args.push(format!("{}/", ctx.anubis.root.as_str().trim_end_matches('/')));
    }
    if is_msvc_linker {
        let pdb = output_file.with_extension("pdb");
        // The PE and PDB name the PDB and sources relative to the workspace
        // root, not by absolute path (#272).
        args.push(format!("/pdbaltpath:{}", ws_relative(&pdb, &ctx.anubis.root)));
        args.push("/pdbsourcepath:.".into());
        debug_outputs.push(pdb.clone());
        outputs.push(crate::build_cache::ActionOutput { path: pdb, optional: true });
        args.push(format!("/OUT:{}", output_file));
    } else {
        args.push("-o".into());
        args.push(output_file.to_string());
    }

    // `produced`: the link outputs this action actually has, so a PDB an
    // older link left in `link/` is never staged next to a newer exe.
    let finish = |produced: &[Utf8PathBuf]| -> anyhow::Result<JobOutcome> {
        // This link's debug files, named relative to the binary (a `.dSYM`
        // is a directory of files), then the runtime libraries'.
        let mut debug_files: Vec<DebugFile> = Vec::new();
        for path in produced.iter().filter(|p| debug_outputs.contains(p)) {
            let name = path.strip_prefix(&link_dir).map_err(|_| anyhow_loc!("Link output {path} is outside {link_dir}"))?;
            debug_files.push((path.clone(), name.as_str().replace('\\', "/")));
        }
        debug_files.extend(inputs.debug_files.iter().cloned());
        if shared {
            let mut runtime_files = vec![output_file.clone()];
            runtime_files.extend(inputs.runtime_files.iter().cloned());
            Ok(JobOutcome::Success(Arc::new(CcBuildOutput {
                library: link_library.clone(),
                runtime_files,
                debug_files,
                ..Default::default()
            })))
        } else {
            let (staged_exe, mut runtime_files, resources, debug_files) =
                stage_executable(&ctx, produced, &inputs.runtime_files, &debug_files, resources, &bin_dir)?;
            if is_emcc {
                // The `.js` loads the `.wasm` next to it: it ships with it.
                for extra in produced.iter().skip(1) {
                    runtime_files.push(bin_dir.join(crate::file_name!(extra)?));
                }
            }
            Ok(JobOutcome::Success(Arc::new(CompileExeArtifact { output_file: staged_exe, runtime_files, resources, debug_files })))
        }
    };

    let linker = ctx.get_linker(lang)?;

    // Cache: linker + args + digests of every input the link can read:
    // explicit object/library paths and libraries found by name in the
    // library search path. The output path stays in the key (no `out:`),
    // because a PE embeds its PDB path.
    let cache = ctx.anubis.build_cache.as_ref();
    let cache_key = match cache {
        Some(cache) => {
            let link_inputs = link_inputs(&ctx.anubis.root, &args, flavor, &output_file, lib_overlay.as_deref());
            let mut kb = cache.key_for_command("cc_link", linker, &args, None)?;
            if let Some((dsymutil, _)) = &dsym {
                kb.field(cache.tool_identity(dsymutil)?);
            }
            if is_emcc {
                // What runs `emcc` and what it runs: its config, Python,
                // node, and the LLVM and Binaryen it is configured with.
                let em = ctx.get_toolchain()?.emscripten()?;
                kb.field(super::emscripten::config_text(&ctx.anubis.root, em));
                kb.field(cache.tool_identity(&em.python)?);
                kb.field(cache.tool_identity(&em.node)?);
                for install in cache.natron_installs_in_args(&[em.llvm_root.to_string(), em.binaryen_root.to_string()]) {
                    kb.field(install);
                }
            }
            cache.key_add_files(&mut kb, &link_inputs)?.then(|| kb.finish())
        }
        None => None,
    };
    if let (Some(cache), Some(key)) = (cache, cache_key.as_ref()) {
        if let Some(restored) = cache.restore_outputs(key, &link_dir)? {
            cache.record_hit();
            return finish(&restored);
        }
        cache.record_miss();
        tracing::debug!("cache miss: {output_file}");
    }

    crate::build_cache::remove_outputs(outputs.iter().map(|o| o.path.as_path()))?;
    let verbose = ctx.anubis.verbose_tools;
    // Big links overflow Windows' 32K command line, so pass a response file.
    let response_file = ctx.anubis.out_dir(&ctx.mode, target, "link").join(format!("{name}.rsp"));
    ensure_directory(response_file.parent().unwrap().as_ref())?;
    if is_msvc_linker || is_emcc {
        // A PDB records every path lld-link is given, and emcc's debug info
        // and generated JavaScript name files as given, so give them
        // relative to the workspace root, where the link runs (#272).
        let root = format!("{}/", ctx.anubis.root.clone().slash_fix());
        let args: Vec<String> = args.iter().map(|a| a.replacen(&root, "", 1)).collect();
        write_response_file(&response_file, &args, is_msvc_linker)?;
    } else {
        write_response_file(&response_file, &args, false)?;
    }
    let (output, link_duration) = {
        let _span = tracing::info_span!("link", target = %name).entered();
        let link_start = std::time::Instant::now();
        let output = if is_emcc {
            let em = ctx.get_toolchain()?.emscripten()?;
            let config = super::emscripten::config_file(&ctx.anubis.root, em)?;
            // -E, -s, -B: Python reads no PYTHON* variable (there are none)
            // or user site-packages, and writes no bytecode into the install.
            let args = ["-E", "-s", "-B", linker.as_str(), "--em-config", config.as_str(), &format!("@{response_file}")];
            run_command_verbose(em.python.as_ref(), &args.map(String::from), verbose, &ctx.anubis.root)?
        } else {
            run_command_verbose(linker.as_ref(), &[format!("@{response_file}")], verbose, &ctx.anubis.root)?
        };
        (output, link_start.elapsed())
    };

    if output.status.success() {
        if let Some((dsymutil, bundle)) = &dsym {
            run_dsymutil(&ctx, dsymutil, &output_file, bundle)?;
        }
        if let (Some(cache), Some(key)) = (cache, cache_key.as_ref()) {
            cache.store(key, &link_dir, &outputs)?;
        }
        // Every output was removed before the link, so what exists now is
        // what this link wrote.
        let produced: Vec<Utf8PathBuf> =
            outputs.iter().filter(|o| !o.optional || o.path.is_file()).map(|o| o.path.clone()).collect();
        finish(&produced)
    } else {
        tracing::error!(
            target = %target.target_path(),
            binary_name = %name,
            exit_code = output.status.code(),
            link_time_ms = link_duration.as_millis(),
            stdout = %String::from_utf8_lossy(&output.stdout),
            stderr = %String::from_utf8_lossy(&output.stderr),
            "Linking failed"
        );

        bail_loc!(
            "Command completed with error status [{}].\n  Args: {}\n  stdout: {}\n  stderr: {}",
            output.status,
            args.join(" "),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    }
}

/// Object format of the link, from the mode's `target_platform`: decides
/// the linker's argument spelling and the output names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LinkerFlavor {
    /// PE/COFF via lld-link (Windows).
    Coff,
    /// ELF via ld.lld (Linux).
    Elf,
    /// Mach-O via ld64.lld (macOS).
    MachO,
    /// WebAssembly plus the JavaScript that hosts it, via `emcc`.
    Emscripten,
}

impl LinkerFlavor {
    pub(crate) fn for_mode(mode: &crate::toolchain::Mode) -> anyhow::Result<Self> {
        match mode.vars.get("target_platform").map(|s| s.as_str()) {
            Some("windows") => Ok(Self::Coff),
            Some("macos") => Ok(Self::MachO),
            Some("emscripten") => Ok(Self::Emscripten),
            // Any other platform (linux, a user's freebsd or android mode) links as ELF.
            Some(_) => Ok(Self::Elf),
            None => bail_loc!("mode {} sets no target_platform", mode.name),
        }
    }
}

/// Gather a Mach-O binary's DWARF (still in the object files its debug map
/// names, relative to the workspace root thanks to `-oso_prefix`) into
/// `bundle`. dsymutil only *warns* when it can't open an object and then
/// writes a dSYM without that object's debug info, which the cache would
/// keep; treat those warnings as failures.
fn run_dsymutil(ctx: &Arc<JobContext>, dsymutil: &Utf8Path, binary: &Utf8Path, bundle: &Utf8Path) -> anyhow::Result<()> {
    let file_name = crate::file_name!(binary)?;
    let relocations = bundle.join("Contents/Resources/Relocations/aarch64").join(format!("{file_name}.yml"));
    crate::build_cache::remove_outputs([
        bundle.join("Contents/Info.plist").as_path(),
        bundle.join("Contents/Resources/DWARF").join(file_name).as_path(),
        relocations.as_path(),
    ])?;
    // Root-relative (the tool runs at the root): dsymutil writes the binary's
    // path as given into the relocations file, which is cached.
    let rel = |p: &Utf8Path| p.strip_prefix(&ctx.anubis.root).unwrap_or(p).as_str().replace('\\', "/");
    let args = vec![rel(binary), "-o".to_owned(), rel(bundle)];
    let output = run_command_verbose(dsymutil.as_ref(), &args, ctx.anubis.verbose_tools, &ctx.anubis.root)?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let missing_object = |s: &str| s.contains("unable to open object file") || s.contains("No such file");
    if !output.status.success() || missing_object(&stderr) || missing_object(&stdout) {
        bail_loc!("dsymutil failed for {binary} [{}]:\n  stdout: {stdout}\n  stderr: {stderr}", output.status);
    }
    if let Some(cache) = &ctx.anubis.build_cache {
        cache.invalidate(&bundle.join("Contents/Info.plist"));
        cache.invalidate(&bundle.join("Contents/Resources/DWARF").join(file_name));
        cache.invalidate(&relocations);
    }
    Ok(())
}

/// Stage `bin/`: the link's outputs (executable first, then its PDB or
/// `.dSYM` files when this link wrote them), every runtime shared library,
/// the debug files of both and the `resources` (at their relative paths),
/// so the executable runs and debugs from `bin/` on any platform. Returns
/// the staged executable, runtime libraries, resources and debug files
/// (staged path, path relative to `bin/`).
///
/// `debug_files` are the link's own (which are in `link_outputs` too), then
/// the runtime libraries'. Two binaries can want one debug file name
/// (`app.exe` and `app.dll` both write `app.pdb`): the first keeps it and
/// the other's is left out, since a debug file is never needed to run.
fn stage_executable(
    ctx: &Arc<JobContext>,
    link_outputs: &[Utf8PathBuf],
    runtime_files: &IndexSet<Utf8PathBuf>,
    debug_files: &[DebugFile],
    resources: &[(Utf8PathBuf, String)],
    bin_dir: &Utf8Path,
) -> anyhow::Result<(Utf8PathBuf, Vec<Utf8PathBuf>, Vec<(Utf8PathBuf, String)>, Vec<DebugFile>)> {
    use super::stage::{stage_dir, StageEntry};
    let exe_src = link_outputs.first().ok_or_else(|| anyhow_loc!("Link produced no executable"))?;
    let link_dir = exe_src.parent().ok_or_else(|| anyhow_loc!("Link output {exe_src} has no directory"))?;
    let mut entries = Vec::new();
    for src in link_outputs {
        // Relative to the link dir: a `.dSYM` is a directory of files.
        let name = src.strip_prefix(link_dir).map_err(|_| anyhow_loc!("Link output {src} is outside {link_dir}"))?;
        // One spelling of the source whatever built the path (a link and a
        // cache restore join differently on Windows): it is in the stage key.
        entries.push(StageEntry::image(name.as_str().replace('\\', "/"), src.clone().slash_fix()));
    }
    let exe = bin_dir.join(&entries.first().ok_or_else(|| anyhow_loc!("Link produced no executable"))?.name);
    let mut staged_runtime = Vec::new();
    for src in runtime_files {
        let name = crate::file_name!(src)?.to_owned();
        staged_runtime.push(bin_dir.join(&name));
        entries.push(StageEntry::image(name, src.clone()));
    }
    let mut staged_resources = Vec::new();
    for (src, rel) in resources {
        staged_resources.push((bin_dir.join(rel), rel.clone()));
        entries.push(StageEntry::link(rel.clone(), src.clone()));
    }
    let staged_debug = add_debug_entries(&mut entries, debug_files, bin_dir);
    stage_dir(ctx.anubis.build_cache.as_ref(), bin_dir, &entries)?;
    Ok((exe, staged_runtime, staged_resources, staged_debug))
}

/// Add `debug_files` to a stage's `entries`, except those whose name another
/// file already has. Returns the ones that are staged, as (staged path,
/// path relative to `bin_dir`).
fn add_debug_entries(
    entries: &mut Vec<super::stage::StageEntry>,
    debug_files: &[DebugFile],
    bin_dir: &Utf8Path,
) -> Vec<DebugFile> {
    use super::stage::{StageEntry, StageSource};
    let mut staged = Vec::new();
    for (src, rel) in debug_files {
        let src = src.clone().slash_fix();
        match entries.iter().find(|e| e.name.eq_ignore_ascii_case(rel)) {
            // The link's own, already an entry.
            Some(e) if matches!(&e.source, StageSource::Link(s) | StageSource::Copy(s) if *s == src) => {}
            Some(_) => continue,
            None => entries.push(StageEntry::link(rel.clone(), src)),
        }
        staged.push((bin_dir.join(rel), rel.clone()));
    }
    staged
}

/// Fail when two different runtime files (`.so`/`.dll`/`.dylib`, a
/// prebuilt's `runtime_files`) of one target share a file name, before
/// anything links: they would land on one name next to the executable, and
/// two shared libraries with one soname make lld fail with an undefined
/// symbol that doesn't point at the cause. Names compare ignoring ASCII
/// case and paths exactly, as `stage.rs` does when it stages them.
fn check_runtime_file_names<'a>(
    target: &AnubisTarget,
    runtime_files: impl IntoIterator<Item = &'a Utf8PathBuf>,
) -> anyhow::Result<()> {
    let mut seen: HashMap<String, &Utf8PathBuf> = HashMap::new();
    for file in runtime_files {
        let name = crate::file_name!(file)?;
        match seen.insert(name.to_ascii_lowercase(), file) {
            Some(prev) if prev != file => bail_loc!(
                "{}: two runtime files are both named {name}: {prev} and {file}. Rename one (e.g. output_name) or drop one dep.",
                target.target_path()
            ),
            _ => {}
        }
    }
    Ok(())
}

/// Files a link reads, in command-line order: every argument that names an
/// existing file, plus libraries given by name (`foo.lib`, `-lfoo`)
/// resolved against the library search path the way the linker would.
/// An argument names a file as a whole (`pre.js`), after its `=`
/// (`--version-script=v.map`) or after `=@` (`-sEXPORTED_FUNCTIONS=@list`);
/// a relative name is relative to `root`, where the link runs.
/// With a `lib_overlay`, names resolve in any casing, as the linker's do.
/// The output itself is excluded.
fn link_inputs(
    root: &Utf8Path,
    args: &[String],
    flavor: LinkerFlavor,
    output_file: &Utf8Path,
    lib_overlay: Option<&super::lib_overlay::LibOverlay>,
) -> Vec<Utf8PathBuf> {
    let is_msvc_linker = flavor == LinkerFlavor::Coff;
    let mut lib_dirs: Vec<Utf8PathBuf> = Vec::new();
    for a in args {
        let dir = if is_msvc_linker {
            a.strip_prefix("/LIBPATH:").or_else(|| a.strip_prefix("-LIBPATH:"))
        } else {
            a.strip_prefix("-L")
        };
        if let Some(d) = dir {
            lib_dirs.push(Utf8PathBuf::from(d));
        }
    }
    let find = |names: &[String]| -> Option<Utf8PathBuf> {
        lib_dirs.iter().find_map(|d| {
            names.iter().map(|n| d.join(n)).find(|p| p.is_file())
        })
    };

    let mut inputs = Vec::new();
    for a in args {
        if Utf8Path::new(a) == output_file {
            continue;
        }
        let value = a.split_once('=').map_or(a.as_str(), |(_, v)| v.strip_prefix('@').unwrap_or(v));
        let named = [a.as_str(), value].map(|p| root.join(p)); // `join` keeps an absolute path
        if let Some(file) = named.into_iter().find(|p| p.is_file()) {
            inputs.push(file);
        } else if is_msvc_linker && !a.starts_with('/') && !a.starts_with('-') && a.to_ascii_lowercase().ends_with(".lib") {
            // Names the overlay doesn't list (`sub/foo.lib`, a file written
            // after the listing) are looked up as written.
            let found = lib_overlay
                .and_then(|overlay| overlay.find(a))
                .or_else(|| find(&[a.clone(), a.to_ascii_lowercase()]));
            if let Some(found) = found {
                inputs.push(found);
            }
        } else if let Some(name) = a.strip_prefix("-l").filter(|_| !is_msvc_linker) {
            let candidates = match flavor {
                // ld64.lld's order within each directory.
                LinkerFlavor::MachO => {
                    vec![format!("lib{name}.tbd"), format!("lib{name}.dylib"), format!("lib{name}.so"), format!("lib{name}.a")]
                }
                _ => vec![format!("lib{name}.so"), format!("lib{name}.a")],
            };
            if let Some(found) = find(&candidates) {
                inputs.push(found);
            }
        }
    }
    inputs
}

/// Manifest key kind for compiles. v3: the key includes the declared
/// header names (`declared_headers`).
const CC_COMPILE_KEY: &str = "cc_compile-v3";

// ----------------------------------------------------------------------------
// Public functions
// ----------------------------------------------------------------------------
pub fn register_rule_typeinfos(anubis: &Anubis) -> anyhow::Result<()> {
    anubis.register_rule_typeinfo(RuleTypeInfo {
        name: RuleTypename("cc_binary".to_owned()),
        parse_rule: parse_cc_binary,
    })?;

    anubis.register_rule_typeinfo(RuleTypeInfo {
        name: RuleTypename("cc_static_library".to_owned()),
        parse_rule: parse_cc_static_library,
    })?;

    anubis.register_rule_typeinfo(RuleTypeInfo {
        name: RuleTypename("cc_shared_library".to_owned()),
        parse_rule: parse_cc_shared_library,
    })?;

    anubis.register_rule_typeinfo(RuleTypeInfo {
        name: RuleTypename("py_extension".to_owned()),
        parse_rule: parse_py_extension,
    })?;

    anubis.register_rule_typeinfo(RuleTypeInfo {
        name: RuleTypename("cc_prebuilt_library".to_owned()),
        parse_rule: parse_cc_prebuilt_library,
    })?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A link's own debug files are already staged as link outputs; a
    /// runtime library's are added; one whose name is taken is left out.
    #[test]
    fn debug_files_are_staged_once_per_name() {
        use crate::rules::stage::StageEntry;
        let bin = Utf8Path::new("/out/bin");
        let mut entries = vec![
            StageEntry::image("app.exe", "/out/link/app.exe"),
            StageEntry::image("app.pdb", "/out/link/app.pdb"),
            StageEntry::image("greet.dll", "/out/greet/greet.dll"),
        ];
        let debug: Vec<DebugFile> = vec![
            ("/out/link/app.pdb".into(), "app.pdb".into()),
            ("/out/greet/greet.pdb".into(), "greet.pdb".into()),
            // app.dll's: the executable's app.pdb has the name.
            ("/out/applib/App.pdb".into(), "App.pdb".into()),
            ("/out/greet/greet.dylib.dSYM/Contents/Info.plist".into(), "greet.dylib.dSYM/Contents/Info.plist".into()),
        ];
        let staged = add_debug_entries(&mut entries, &debug, bin);
        let names: Vec<&str> = staged.iter().map(|(_, rel)| rel.as_str()).collect();
        assert_eq!(names, ["app.pdb", "greet.pdb", "greet.dylib.dSYM/Contents/Info.plist"]);
        assert_eq!(staged[1].0, bin.join("greet.pdb"));
        assert_eq!(entries.len(), 5);
        assert!(entries.contains(&StageEntry::link("greet.pdb", "/out/greet/greet.pdb")));
    }

    /// Two different runtime files with one name (in any casing) fail the
    /// link up front, naming both; the same file twice is fine.
    #[test]
    fn same_named_runtime_files() {
        let target = AnubisTarget::new("//app:main").unwrap();
        let files = |paths: &[&str]| paths.iter().map(Utf8PathBuf::from).collect::<IndexSet<_>>();
        let ok = files(&["out/a/libgreet.so", "out/b/libother.so"]);
        check_runtime_file_names(&target, ok.iter().chain(&ok)).unwrap();

        for clash in [["out/a/libgreet.so", "out/b/libgreet.so"], ["out/a/greet.dll", "out/b/Greet.DLL"]] {
            let err = check_runtime_file_names(&target, &files(&clash)).unwrap_err().to_string();
            assert!(err.contains("//app:main: two runtime files are both named"), "{err}");
            assert!(err.contains(clash[0]) && err.contains(clash[1]), "{err}");
        }
    }

    /// Libraries named on a Windows link line are digested for its cache
    /// key: through the overlay in any casing, and as written when the
    /// overlay doesn't list them (a subdirectory in the name).
    #[test]
    fn link_inputs_with_lib_overlay() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).unwrap();
        let libs = root.join("libs");
        std::fs::create_dir_all(libs.join("sub")).unwrap();
        std::fs::write(libs.join("Vendor.Lib"), b"v").unwrap();
        std::fs::write(libs.join("sub/foo.lib"), b"f").unwrap();
        let overlay = crate::rules::lib_overlay::lib_overlay(&root, &[libs.clone()]).unwrap();

        let out = root.join("a.exe");
        let args: Vec<String> = [format!("/LIBPATH:{libs}"), "VENDOR.LIB".into(), "sub/foo.lib".into(), format!("/OUT:{out}")].into();
        assert_eq!(
            link_inputs(&root, &args, LinkerFlavor::Coff, &out, Some(&overlay)),
            [libs.join("Vendor.Lib"), libs.join("sub/foo.lib")]
        );
    }

    /// A file a flag names is an input however the flag spells it.
    #[test]
    fn link_inputs_include_files_named_by_flags() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).unwrap();
        for name in ["pre.js", "v.map", "exports.txt", "abs.js"] {
            std::fs::write(root.join(name), b"x").unwrap();
        }
        let out = root.join("a.js");
        let abs = root.join("abs.js");
        let args: Vec<String> = [
            "--pre-js".into(), "pre.js".into(), "--version-script=v.map".into(), "-sEXPORTED_FUNCTIONS=@exports.txt".into(),
            format!("--post-js={abs}"), "-sMODULARIZE=1".into(), "-o".into(), out.to_string(),
        ].into();
        assert_eq!(
            link_inputs(&root, &args, LinkerFlavor::Emscripten, &out, None),
            [root.join("pre.js"), root.join("v.map"), root.join("exports.txt"), abs]
        );
    }
}
