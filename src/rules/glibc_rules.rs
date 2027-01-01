//! `glibc`: what a Linux link needs from glibc, built from the data and
//! sources Zig ships, with the toolchain's own clang, ld.lld and llvm-ar.
//!
//! ```text
//! glibc(
//!     name = "glibc",
//!     glibc_dir = RelPath("zig/lib/libc"),
//!     target_triple = "x86_64-linux-gnu",
//!     glibc_version = "2.28",
//! )
//! ```
//!
//! It makes, exactly the way Zig's `src/libs/glibc.zig` does:
//! - **Stub shared libraries** (`libc.so.6`, `libm.so.6`, ...): every symbol
//!   and symbol version the real library has up to `glibc_version`, and no
//!   code. Read from `glibc/abilists`, Zig's table of every glibc release's
//!   symbols ([`parse_abilists`]), written out as assembly and linked.
//! - **The start files** (`start-2.33.S`, `abi-note.S`, `init.c`: `_start`
//!   and the ABI note), linked into every executable.
//! - **`libc_nonshared.a`**: the bits of glibc that are always linked
//!   statically (`atexit`, the `stat` wrappers before 2.33, ...).
//!
//! The compile command lines are Zig's (`buildCrtFile`, `add_include_dirs`),
//! not the C toolchain's: glibc's sources need their own include order,
//! `-O2` and no `-DSHARED`. One cached action, shared by every mode that
//! resolves the rule the same way. Only x86_64 Linux is supported.
//!
//! The cache key holds every command line and the digest of `abilists`, but
//! not the glibc sources and headers the compiles read (they write no `.d`):
//! those are covered by the Natron install `glibc_dir` is in, whose
//! fingerprint the key holds, so a `glibc_dir` outside a Natron install is
//! an error.

use crate::anubis::{self, AnubisTarget};
use crate::build_cache::{remove_outputs, ActionOutput, KeyBuilder};
use crate::job_system::*;
use crate::rules::cc_rules::CcBuildOutput;
use crate::rules::rule_utils::{ensure_directory, run_command_verbose, ws_relative};
use crate::{anubis::RuleTypename, Anubis, Rule, RuleTypeInfo};
use crate::{anyhow_loc, bail_loc, function_name};
use anyhow::Context;
use camino::{Utf8Path, Utf8PathBuf};
use serde::Deserialize;
use std::fmt::Write as _;
use std::sync::Arc;

/// Bump when the generated stubs or the command lines change in a way the
/// cache key doesn't see (the stub generator is Anubis code).
const GENERATOR_VERSION: &str = "1";

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Glibc {
    pub name: String,
    /// Zig's `lib/libc`: `glibc/` (abilists and sources) and `include/`.
    pub glibc_dir: Utf8PathBuf,
    pub target_triple: String,
    pub glibc_version: String,

    #[serde(skip_deserializing)]
    target: anubis::AnubisTarget,
}

/// A glibc library: name in `abilists`, soname version, and the release
/// that merged it into libc (its stub isn't built from then on). Zig's
/// order, which is also the link order.
struct Lib {
    name: &'static str,
    sover: u8,
    removed_in: Option<(u8, u8, u8)>,
}

const LIBS: [Lib; 8] = [
    Lib { name: "m", sover: 6, removed_in: None },
    Lib { name: "pthread", sover: 0, removed_in: Some((2, 34, 0)) },
    Lib { name: "c", sover: 6, removed_in: None },
    Lib { name: "dl", sover: 2, removed_in: Some((2, 34, 0)) },
    Lib { name: "rt", sover: 1, removed_in: Some((2, 34, 0)) },
    Lib { name: "ld", sover: 2, removed_in: None },
    Lib { name: "util", sover: 1, removed_in: Some((2, 34, 0)) },
    Lib { name: "resolv", sover: 2, removed_in: None },
];

/// `libc_nonshared.a`'s sources (under `glibc/`) and the last glibc version
/// that needs each; `None` means every version.
const NONSHARED_SOURCES: [(&str, Option<(u8, u8, u8)>); 15] = [
    ("stdlib/atexit.c", None),
    ("stdlib/at_quick_exit.c", None),
    ("sysdeps/pthread/pthread_atfork.c", None),
    ("debug/stack_chk_fail_local.c", None),
    // Redirected to xstat until 2.33 versioned them like other symbols.
    ("io/stat-2.32.c", Some((2, 32, 0))),
    ("io/fstat-2.32.c", Some((2, 32, 0))),
    ("io/lstat-2.32.c", Some((2, 32, 0))),
    ("io/stat64-2.32.c", Some((2, 32, 0))),
    ("io/fstat64-2.32.c", Some((2, 32, 0))),
    ("io/lstat64-2.32.c", Some((2, 32, 0))),
    ("io/fstatat-2.32.c", Some((2, 32, 0))),
    ("io/fstatat64-2.32.c", Some((2, 32, 0))),
    ("io/mknodat-2.32.c", Some((2, 32, 0))),
    ("io/mknod-2.32.c", Some((2, 32, 0))),
    // __libc_start_main took static init/fini callbacks until 2.34.
    ("csu/elf-init-2.33.c", Some((2, 33, 0))),
];

impl crate::papyrus::PapyrusObjectType for Glibc {
    fn name() -> &'static str {
        "glibc"
    }
}

impl anubis::Rule for Glibc {
    fn name(&self) -> String {
        self.name.clone()
    }

    fn target(&self) -> AnubisTarget {
        self.target.clone()
    }

    /// The fields and the tools: not the mode, so every Linux mode shares
    /// one job and one output directory.
    fn shared_key(&self, ctx: &Arc<JobContext>) -> anyhow::Result<Option<String>> {
        Ok(Some(self.inputs_id(ctx)?))
    }

    fn build(&self, arc_self: Arc<dyn Rule>, ctx: Arc<JobContext>) -> anyhow::Result<Job> {
        let rule = arc_self
            .clone()
            .downcast_arc::<Glibc>()
            .map_err(|_| anyhow_loc!("Failed to downcast rule [{:?}] to Glibc", arc_self))?;
        Ok(ctx.new_job(
            format!("Build Glibc: {}", self.target),
            JobDisplayInfo {
                verb: "Building",
                short_name: format!("glibc {} {}", self.target_triple, self.glibc_version),
                detail: format!("Glibc {}", self.target),
            },
            Box::new(move |job| build_glibc(rule.clone(), job)),
        ))
    }

    fn preload(&self, _ctx: Arc<JobContext>) -> anyhow::Result<Vec<JobId>> {
        Ok(vec![])
    }
}

/// The C toolchain's clang, ld.lld and llvm-ar.
struct Tools {
    clang: Utf8PathBuf,
    lld: Utf8PathBuf,
    ar: Utf8PathBuf,
}

impl Glibc {
    fn tools(ctx: &JobContext) -> anyhow::Result<Tools> {
        let c = ctx.toolchain.as_ref().ok_or_else(|| anyhow_loc!("No toolchain specified"))?.c()?;
        Ok(Tools { clang: c.compiler.clone(), lld: c.linker.clone(), ar: c.archiver.clone() })
    }

    /// Names the output directory: everything the outputs depend on that
    /// the rule resolves (workspace-relative, so it's the same wherever the
    /// workspace is).
    fn inputs_id(&self, ctx: &JobContext) -> anyhow::Result<String> {
        let tools = Self::tools(ctx)?;
        let root = &ctx.anubis.root;
        let mut h = xxhash_rust::xxh3::Xxh3::new();
        for part in [
            ws_relative(&self.glibc_dir, root).as_str(),
            &self.target_triple,
            &self.glibc_version,
            ws_relative(&tools.clang, root).as_str(),
            ws_relative(&tools.lld, root).as_str(),
            ws_relative(&tools.ar, root).as_str(),
        ] {
            h.update(part.as_bytes());
            h.update(&[0]);
        }
        Ok(format!("{:016x}", h.digest()))
    }
}

fn parse_glibc(t: AnubisTarget, v: &crate::papyrus::Value) -> anyhow::Result<Arc<dyn Rule>> {
    let de = crate::papyrus_serde::ValueDeserializer::new(v);
    let mut rule = Glibc::deserialize(de).map_err(|e| anyhow_loc!("{}", e))?;
    rule.target = t;
    Ok(Arc::new(rule))
}

pub fn register_rule_typeinfos(anubis: &Anubis) -> anyhow::Result<()> {
    anubis.register_rule_typeinfo(RuleTypeInfo {
        name: RuleTypename("glibc".to_owned()),
        parse_rule: parse_glibc,
    })?;
    Ok(())
}

// ----------------------------------------------------------------------------
// Building
// ----------------------------------------------------------------------------

/// One tool run.
struct Cmd {
    tool: Utf8PathBuf,
    args: Vec<String>,
}

fn parse_version(s: &str) -> anyhow::Result<(u8, u8, u8)> {
    let parts: Vec<&str> = s.split('.').collect();
    let n = |i: usize| -> anyhow::Result<u8> {
        match parts.get(i) {
            None => Ok(0),
            Some(p) => p.parse().map_err(|_| anyhow_loc!("glibc_version [{s}] is not a version like 2.28")),
        }
    };
    if parts.len() < 2 || parts.len() > 3 {
        bail_loc!("glibc_version [{s}] is not a version like 2.28");
    }
    Ok((n(0)?, n(1)?, n(2)?))
}

fn build_glibc(rule: Arc<Glibc>, job: Job) -> anyhow::Result<JobOutcome> {
    let ctx = &job.ctx;
    let root = ctx.anubis.root.clone();
    // Only x86_64's include dirs and start file are written out below.
    if rule.target_triple != "x86_64-linux-gnu" {
        bail_loc!("glibc {}: target_triple [{}] is not supported (only x86_64-linux-gnu)", rule.target, rule.target_triple);
    }
    let version = parse_version(&rule.glibc_version)?;
    let tools = Glibc::tools(ctx)?;
    let out_dir = ctx.anubis.out_dir(&None, &rule.target, "glibc").join(rule.inputs_id(ctx)?);
    let obj_dir = out_dir.join("obj");

    // Paths in argv are workspace-relative (tools run in the root), so the
    // objects and the cache key don't depend on where the workspace is.
    let rel = |p: &Utf8Path| ws_relative(p, &root).as_str().replace('\\', "/");
    let libc_dir = rel(&rule.glibc_dir);
    let g = format!("{libc_dir}/glibc");
    let abilists = rule.glibc_dir.join("glibc").join("abilists");
    let out = rel(&out_dir);
    let obj = rel(&obj_dir);

    // --- the command lines (Zig's `buildCrtFile` / `add_include_dirs`) ---
    let s = format!("{g}/sysdeps");
    let l = format!("{s}/unix/sysv/linux");
    let i = format!("{libc_dir}/include");
    let mut inc = Vec::new();
    for d in [
        format!("{g}/include"),
        format!("{l}/x86_64"),
        format!("{l}/x86"),
        format!("{s}/x86_64/nptl"),
        format!("{s}/x86/nptl"),
        format!("{l}/generic"),
        format!("{l}/include"),
        l.clone(),
        format!("{s}/nptl"),
        format!("{s}/pthread"),
        format!("{s}/unix/sysv"),
        format!("{s}/unix/x86_64"),
        format!("{s}/unix/x86"),
        format!("{s}/unix"),
        format!("{s}/x86_64"),
        format!("{s}/x86"),
        format!("{s}/generic"),
        g.clone(),
        format!("{i}/x86-linux-gnu"),
        format!("{i}/generic-glibc"),
        format!("{i}/x86-linux-any"),
        format!("{i}/any-linux-any"),
    ] {
        inc.push("-I".to_owned());
        inc.push(d);
    }
    // What Zig passes every C compile it makes for a non-debug runtime
    // (`ZIG_VERBOSE_CC=1`): no stack protector or unwind tables, -O2, no
    // system headers (-nostdlibinc keeps clang's own).
    let base: Vec<String> = [
        "--no-default-config",
        "-target",
        "x86_64-unknown-linux-gnu",
        "-fPIC",
        "-fno-stack-protector",
        "-fno-unwind-tables",
        "-fno-asynchronous-unwind-tables",
        "-fno-omit-frame-pointer",
        "-nostdlibinc",
        "-DNDEBUG",
        "-O2",
    ]
    .map(String::from)
    .to_vec();
    let libc_defines = |extra: &[&str]| -> Vec<String> {
        let mut v: Vec<String> = vec![
            "-D_LIBC_REENTRANT".into(),
            "-include".into(),
            format!("{g}/include/libc-modules.h"),
            "-DMODULE_NAME=libc".into(),
            "-Wno-nonportable-include-path".into(),
            "-include".into(),
            format!("{g}/include/libc-symbols.h"),
            "-DPIC".into(),
        ];
        v.extend(extra.iter().map(|s| s.to_string()));
        v.push("-DTOP_NAMESPACE=glibc".into());
        v
    };
    let compile = |src: String, o: &str, flags: Vec<String>| -> Cmd {
        let mut args = base.clone();
        args.extend(flags);
        args.extend(["-c".into(), src, "-o".into(), format!("{obj}/{o}")]);
        Cmd { tool: tools.clang.clone(), args }
    };

    let mut compiles = Vec::new();
    let mut links = Vec::new();
    let mut libraries = Vec::new();
    let mut outputs = Vec::new();
    let mut stub_names = Vec::new();

    // Stub libraries: assemble `<lib>.s`, link with the version script.
    for lib in LIBS.iter().filter(|lib| lib.removed_in.is_none_or(|r| version < r)) {
        stub_names.push(lib.name);
        compiles.push(Cmd {
            tool: tools.clang.clone(),
            args: [
                "--no-default-config",
                "-target",
                "x86_64-unknown-linux-gnu",
                "-c",
                &format!("{obj}/{}.s", lib.name),
                "-o",
                &format!("{obj}/{}.o", lib.name),
            ]
            .map(String::from)
            .to_vec(),
        });
        let file = format!("lib{}.so.{}", lib.name, lib.sover);
        let soname = if lib.name == "ld" { "ld-linux-x86-64.so.2".to_owned() } else { file.clone() };
        // Zig's link line. --gc-sections drops libc's unreferenced
        // `.quad _IO_stdin_used` (see `stub_assembly`).
        links.push(Cmd {
            tool: tools.lld.clone(),
            args: [
                "--build-id=none",
                "--gc-sections",
                "-s",
                "-znow",
                "-m",
                "elf_x86_64",
                "-shared",
                "-o",
                &format!("{out}/{file}"),
                "-soname",
                &soname,
                "--version-script",
                &format!("{obj}/all.map"),
                "--no-undefined-version",
                &format!("{obj}/{}.o", lib.name),
            ]
            .map(String::from)
            .to_vec(),
        });
        libraries.push(out_dir.join(&file));
    }

    // Start files, in link order.
    let start = if version <= (2, 33, 0) { "start-2.33.S" } else { "start.S" };
    let mut start_flags = inc.clone();
    start_flags.extend(libc_defines(&["-DSHARED"]));
    start_flags.extend(["-DASSEMBLER".into(), "-Wa,--noexecstack".into()]);
    compiles.push(compile(format!("{s}/x86_64/{start}"), "start.o", start_flags));
    let mut note_flags = vec!["-I".to_owned(), format!("{g}/csu")];
    note_flags.extend(inc.clone());
    note_flags.extend(
        ["-D_LIBC_REENTRANT", "-DMODULE_NAME=libc", "-DTOP_NAMESPACE=glibc", "-DASSEMBLER", "-Wa,--noexecstack"]
            .map(String::from),
    );
    compiles.push(compile(format!("{g}/csu/abi-note.S"), "abi-note.o", note_flags));
    compiles.push(compile(format!("{g}/csu/init.c"), "init.o", vec![]));
    let startup_objects: Vec<Utf8PathBuf> =
        ["start.o", "abi-note.o", "init.o"].iter().map(|o| obj_dir.join(o)).collect();

    // libc_nonshared.a
    let mut nonshared_objs = Vec::new();
    for (src, last) in NONSHARED_SOURCES {
        if last.is_some_and(|last| version > last) {
            continue;
        }
        let mut flags: Vec<String> = [
            "-std=gnu11",
            "-fgnu89-inline",
            "-fmerge-all-constants",
            "-frounding-math",
            "-Wno-unsupported-floating-point-opt",
            "-fno-common",
            "-fmath-errno",
            "-ftls-model=initial-exec",
            "-Wno-ignored-attributes",
            "-Qunused-arguments",
        ]
        .map(String::from)
        .to_vec();
        flags.extend(inc.clone());
        flags.push("-DNO_INITFINI".into());
        flags.extend(libc_defines(&["-DLIBC_NONSHARED=1"]));
        let o = format!("ns_{}.o", Utf8Path::new(src).file_stem().unwrap_or(src));
        compiles.push(compile(format!("{g}/{src}"), &o, flags));
        nonshared_objs.push(format!("{obj}/{o}"));
    }
    let mut ar_args = vec!["rcsD".to_owned(), format!("{out}/libc_nonshared.a")];
    ar_args.extend(nonshared_objs.iter().cloned());
    links.push(Cmd { tool: tools.ar.clone(), args: ar_args });
    libraries.push(out_dir.join("libc_nonshared.a"));

    outputs.extend(libraries.iter().cloned());
    outputs.extend(startup_objects.iter().cloned());
    let result = || {
        Ok(JobOutcome::Success(Arc::new(CcBuildOutput {
            transitive_libraries: libraries.clone(),
            startup_objects: startup_objects.clone(),
            ..Default::default()
        })))
    };

    // --- cache: every command, plus abilists (read by Anubis, not a tool) ---
    let cache = ctx.anubis.build_cache.as_ref();
    let cache_key = match cache {
        Some(cache) => {
            // The sources and headers the compiles read are covered only by
            // this fingerprint (see the module comment).
            let Some(install) = cache.natron_install_of(rule.glibc_dir.as_str()) else {
                bail_loc!(
                    "glibc {}: glibc_dir {} is not in a Natron install, so the build cache can't see edits to its sources",
                    rule.target,
                    rule.glibc_dir
                );
            };
            let mut kb = KeyBuilder::new("glibc");
            kb.field(GENERATOR_VERSION);
            kb.field(install);
            for cmd in compiles.iter().chain(links.iter()) {
                kb.field(cache.tool_identity(&cmd.tool)?);
                kb.field((cmd.args.len() as u64).to_le_bytes());
                for a in &cmd.args {
                    kb.field(cache.normalize_arg(a, None));
                }
                for install in cache.natron_installs_in_args(&cmd.args) {
                    kb.field(install);
                }
            }
            if !cache.key_add_files(&mut kb, &[abilists.clone()])? {
                bail_loc!("glibc {}: can't read {abilists}", rule.target);
            }
            Some(kb.finish())
        }
        None => None,
    };
    if let (Some(cache), Some(key)) = (cache, cache_key.as_ref()) {
        if cache.restore(key, &out_dir)? {
            cache.record_hit();
            return result();
        }
        cache.record_miss();
    }

    // --- run ---
    ensure_directory(obj_dir.as_ref())?;
    // Outputs restored from the cache are hard links to read-only blobs.
    remove_outputs(outputs.iter().map(|p| p.as_path()))?;
    let data = std::fs::read(&abilists).with_context(|| format!("reading {abilists}"))?;
    let abi = parse_abilists(&data).with_context(|| format!("{abilists} is not a glibc abilists file Anubis can read"))?;
    let stubs = abi.stubs(&rule.target_triple, version, &stub_names)?;
    std::fs::write(obj_dir.join("all.map"), &stubs.version_script)?;
    for (name, text) in &stubs.assembly {
        std::fs::write(obj_dir.join(format!("{name}.s")), text)?;
    }
    run_all(&compiles, ctx)?;
    run_all(&links, ctx)?;

    if let (Some(cache), Some(key)) = (cache, cache_key.as_ref()) {
        let outs: Vec<_> = outputs.iter().map(|p| ActionOutput { path: p.clone(), optional: false }).collect();
        cache.store(key, &out_dir, &outs)?;
    }
    result()
}

/// Run the commands in order, inside this job (so within `--workers`);
/// stop at the first failure.
fn run_all(cmds: &[Cmd], ctx: &JobContext) -> anyhow::Result<()> {
    for cmd in cmds {
        let output = run_command_verbose(cmd.tool.as_ref(), &cmd.args, ctx.anubis.verbose_tools, &ctx.anubis.root)?;
        if !output.status.success() {
            bail_loc!(
                "glibc: {} failed [{}]\n  args: {}\n  stdout: {}\n  stderr: {}",
                cmd.tool,
                output.status,
                cmd.args.join(" "),
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }
    Ok(())
}

// ----------------------------------------------------------------------------
// abilists
// ----------------------------------------------------------------------------

/// Zig's `lib/libc/glibc/abilists` (format: `loadMetaData` and
/// `buildSharedObjects` in Zig's `src/libs/glibc.zig`):
///
/// - libraries: `u8` count, then NUL-terminated names
/// - versions: `u8` count, then `(major, minor, patch)` bytes
/// - targets: `u8` count, then NUL-terminated `arch-linux-abi` names
/// - functions, then objects: `u16` LE count of inclusions. An inclusion is
///   a symbol name (NUL-terminated, only when the previous inclusion was
///   the symbol's last), a ULEB128 target bit set, for objects a ULEB128
///   size, a library index byte (high bit: the symbol's last inclusion),
///   then version indices (high bit: the last one).
struct Abilists<'a> {
    libs: Vec<&'a str>,
    versions: Vec<(u8, u8, u8)>,
    targets: Vec<&'a str>,
    inclusions: &'a [u8],
}

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn byte(&mut self) -> anyhow::Result<u8> {
        let b = *self.data.get(self.pos).ok_or_else(|| anyhow_loc!("unexpected end of data"))?;
        self.pos += 1;
        Ok(b)
    }

    fn u16(&mut self) -> anyhow::Result<u16> {
        Ok(u16::from_le_bytes([self.byte()?, self.byte()?]))
    }

    fn str(&mut self) -> anyhow::Result<&'a str> {
        let rest = &self.data[self.pos..];
        let len = rest.iter().position(|&b| b == 0).ok_or_else(|| anyhow_loc!("unterminated string"))?;
        self.pos += len + 1;
        std::str::from_utf8(&rest[..len]).map_err(|_| anyhow_loc!("string is not UTF-8"))
    }

    fn uleb(&mut self) -> anyhow::Result<u64> {
        let mut value = 0u64;
        for shift in (0..64).step_by(7) {
            let b = self.byte()?;
            value |= u64::from(b & 0x7f) << shift;
            if b & 0x80 == 0 {
                return Ok(value);
            }
        }
        bail_loc!("ULEB128 value too long")
    }
}

fn parse_abilists(data: &[u8]) -> anyhow::Result<Abilists<'_>> {
    let mut r = Reader { data, pos: 0 };
    let n = r.byte()?;
    let libs = (0..n).map(|_| r.str()).collect::<anyhow::Result<_>>()?;
    let n = r.byte()?;
    let versions = (0..n).map(|_| Ok((r.byte()?, r.byte()?, r.byte()?))).collect::<anyhow::Result<_>>()?;
    let n = r.byte()?;
    let targets: Vec<&str> = (0..n).map(|_| r.str()).collect::<anyhow::Result<_>>()?;
    if targets.len() > 64 {
        bail_loc!("{} targets, but target sets are 64-bit", targets.len());
    }
    Ok(Abilists { libs, versions, targets, inclusions: &data[r.pos..] })
}

/// What the stub libraries are made of.
struct Stubs {
    /// `GLIBC_2.0 { };` ... for every version up to the target one.
    version_script: String,
    /// `(library name, assembly)` for each library asked for.
    assembly: Vec<(&'static str, String)>,
}

fn version_name((major, minor, patch): (u8, u8, u8)) -> String {
    if patch == 0 { format!("{major}.{minor}") } else { format!("{major}.{minor}.{patch}") }
}

impl Abilists<'_> {
    /// The text Zig's `buildSharedObjects` writes for `target` at `version`.
    fn stubs(&self, target: &str, version: (u8, u8, u8), libs: &[&str]) -> anyhow::Result<Stubs> {
        let target_index = self
            .targets
            .iter()
            .position(|t| *t == target)
            .ok_or_else(|| anyhow_loc!("abilists has no target [{target}] (it has {:?})", self.targets))?;
        let version_index = self.versions.iter().position(|v| *v == version).ok_or_else(|| {
            anyhow_loc!(
                "abilists has no glibc {} (it has {})",
                version_name(version),
                self.versions.iter().map(|v| version_name(*v)).collect::<Vec<_>>().join(", ")
            )
        })?;

        let mut version_script = String::new();
        for v in &self.versions[..=version_index] {
            writeln!(version_script, "GLIBC_{} {{ }};", version_name(*v))?;
        }

        let mut assembly = Vec::new();
        for &name in libs {
            let lib = LIBS.iter().find(|l| l.name == name).ok_or_else(|| anyhow_loc!("unknown library {name}"))?;
            let lib_index = self
                .libs
                .iter()
                .position(|l| *l == name)
                .ok_or_else(|| anyhow_loc!("abilists has no library [{name}] (it has {:?})", self.libs))?;
            let mut text = String::from(".text\n");
            let mut r = Reader { data: self.inclusions, pos: 0 };
            self.write_symbols(&mut r, &mut text, false, lib_index, target_index, version_index)?;
            text.push_str(".rodata\n");
            // Zig puts a reference to `_IO_stdin_used` in libc, so the real
            // libc's weak reference to it shows up in the dynamic symbol
            // table; --gc-sections drops it again from the stub.
            if name == "c" {
                text.push_str(".balign 8\n.globl _IO_stdin_used\n.quad _IO_stdin_used\n");
            }
            text.push_str(".data\n");
            self.write_symbols(&mut r, &mut text, true, lib_index, target_index, version_index)?;
            assembly.push((lib.name, text));
        }
        Ok(Stubs { version_script, assembly })
    }

    /// One section's inclusions (functions, or objects when `objects`).
    fn write_symbols(
        &self,
        r: &mut Reader,
        out: &mut String,
        objects: bool,
        lib_index: usize,
        target_index: usize,
        version_index: usize,
    ) -> anyhow::Result<()> {
        let count = r.u16()?;
        let mut symbol: Option<&str> = None;
        // (version index, size) of the symbol's inclusions that apply.
        let mut versions: Vec<(usize, u64)> = Vec::new();
        for _ in 0..count {
            let name = match symbol {
                Some(n) => n,
                None => {
                    versions.clear();
                    *symbol.insert(r.str()?)
                }
            };
            let targets = r.uleb()?;
            let size = if objects { r.uleb()? } else { 0 };
            let lib_byte = r.byte()?;
            if usize::from(lib_byte & 0x7f) >= self.libs.len() {
                bail_loc!("symbol {name}: library index {} out of range", lib_byte & 0x7f);
            }
            let last_inclusion = lib_byte & 0x80 != 0;
            let applies = usize::from(lib_byte & 0x7f) == lib_index && (targets >> target_index) & 1 != 0;
            loop {
                let b = r.byte()?;
                let v = usize::from(b & 0x7f);
                if v >= self.versions.len() {
                    bail_loc!("symbol {name}: version index {v} out of range");
                }
                if applies && v <= version_index {
                    versions.push((v, size));
                }
                if b & 0x80 != 0 {
                    break;
                }
            }
            if !last_inclusion {
                continue;
            }
            symbol = None;
            // The newest version is the default (`@@`). A version listed by
            // two inclusions is written once.
            let Some(default) = versions.iter().map(|(v, _)| *v).max() else { continue };
            let mut written = Vec::new();
            for &(v, size) in &versions {
                if written.contains(&v) {
                    continue;
                }
                written.push(v);
                let ver = self.versions[v];
                let sym = format!("{name}_{}", version_name(ver).replace('.', "_"));
                let at = if v == default { "@@" } else { "@" };
                let ver = version_name(ver);
                if objects {
                    // Zig takes an object's size from the last inclusion
                    // that lists the version.
                    let size = versions.iter().rev().find(|(w, _)| *w == v).map_or(size, |(_, s)| *s);
                    write!(
                        out,
                        ".balign 8\n.globl {sym}\n.type {sym}, %object\n.size {sym}, {size}\n\
                         .symver {sym}, {name}{at}GLIBC_{ver}, remove\n{sym}: .fill {size}, 1, 0\n"
                    )?;
                } else {
                    write!(
                        out,
                        ".balign 8\n.globl {sym}\n.type {sym}, %function\n\
                         .symver {sym}, {name}{at}GLIBC_{ver}, remove\n{sym}: .quad 0\n"
                    )?;
                }
            }
        }
        if let Some(name) = symbol {
            bail_loc!("symbol {name}: section ends before its last inclusion");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The pinned Zig's abilists, when toolchains are installed.
    fn pinned_abilists() -> Option<Vec<u8>> {
        let path = Utf8Path::new(env!("CARGO_MANIFEST_DIR")).join("toolchains/zig/lib/libc/glibc/abilists");
        std::fs::read(path).ok()
    }

    #[test]
    fn stubs_for_2_28() {
        let Some(data) = pinned_abilists() else {
            eprintln!("skipped: no toolchains/zig (run install-toolchains)");
            return;
        };
        let abi = parse_abilists(&data).unwrap();
        let stubs = abi.stubs("x86_64-linux-gnu", (2, 28, 0), &["c", "pthread"]).unwrap();
        let libc = &stubs.assembly[0].1;
        let libpthread = &stubs.assembly[1].1;
        assert!(libc.contains(".symver memcpy_2_14, memcpy@@GLIBC_2.14, remove\n"));
        assert!(libc.contains(".symver memcpy_2_2_5, memcpy@GLIBC_2.2.5, remove\n"));
        assert!(libc.contains(".symver reallocarray_2_26, reallocarray@@GLIBC_2.26, remove\n"));
        assert!(!libc.contains("arc4random"), "arc4random is 2.36");
        assert!(libpthread.contains("pthread_create@@GLIBC_2.2.5"));
        assert!(!libc.contains("pthread_create@"), "pthread_create is in libpthread before 2.34");
        // Objects carry their size.
        assert!(libc.contains(".symver stdin_2_2_5, stdin@@GLIBC_2.2.5, remove\nstdin_2_2_5: .fill 8, 1, 0\n"));
        assert!(stubs.version_script.starts_with("GLIBC_2.0 { };\n"));
        assert!(stubs.version_script.ends_with("GLIBC_2.27 { };\nGLIBC_2.28 { };\n"));
    }

    #[test]
    fn unknown_target_and_version_are_errors() {
        let Some(data) = pinned_abilists() else { return };
        let abi = parse_abilists(&data).unwrap();
        assert!(abi.stubs("x86_64-linux-musl", (2, 28, 0), &["c"]).is_err());
        assert!(abi.stubs("x86_64-linux-gnu", (2, 99, 0), &["c"]).is_err());
    }

    #[test]
    fn truncated_data_is_an_error() {
        assert!(parse_abilists(&[]).is_err());
        assert!(parse_abilists(&[1, b'c']).is_err());
        // Header for one library, one version, one target, then no inclusions.
        let header = [1, b'c', 0, 1, 2, 0, 0, 1, b'x', 0];
        let abi = parse_abilists(&header).unwrap();
        assert!(abi.stubs("x", (2, 0, 0), &["c"]).is_err());
    }

    /// A one-library, one-version, one-target file with one function
    /// inclusion (`lib`, `version` bytes) and no objects.
    fn fixture(lib: u8, version: u8) -> Vec<u8> {
        let mut d = vec![1, b'c', 0, 1, 2, 28, 0, 1, b'x', 0];
        d.extend([1, 0]); // one function inclusion
        d.extend(b"foo\0");
        d.extend([1, lib, version]); // targets, library, version
        d.extend([0, 0]); // no objects
        d
    }

    #[test]
    fn fixture_stubs() {
        let data = fixture(0x80, 0x80);
        let stubs = parse_abilists(&data).unwrap().stubs("x", (2, 28, 0), &["c"]).unwrap();
        assert_eq!(stubs.version_script, "GLIBC_2.28 { };\n");
        assert!(stubs.assembly[0].1.contains(".symver foo_2_28, foo@@GLIBC_2.28, remove"));
    }

    #[test]
    fn malformed_inclusions_are_errors() {
        let stubs = |data: Vec<u8>| parse_abilists(&data).unwrap().stubs("x", (2, 28, 0), &["c"]).map(|_| ());
        // Library index 127 with one library.
        assert!(stubs(fixture(0x80 | 127, 0x80)).is_err());
        // Version index 5 with one version.
        assert!(stubs(fixture(0x80, 0x80 | 5)).is_err());
        // Not the last inclusion, but the section ends.
        assert!(stubs(fixture(0, 0x80)).is_err());
    }

    #[test]
    fn versions() {
        assert_eq!(parse_version("2.28").unwrap(), (2, 28, 0));
        assert_eq!(parse_version("2.2.5").unwrap(), (2, 2, 5));
        assert!(parse_version("2").is_err());
        assert!(parse_version("2.x").is_err());
    }
}
