mod registry;

use anyhow::{anyhow, bail, Context, Result};
use clap::{Args, Parser, Subcommand};
use registry::{is_commit, registry, Kind, Lib};
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

// ───────────────────────────── Manifesto ─────────────────────────────

#[derive(Deserialize)]
struct Manifest {
    package: Package,
    #[serde(default)]
    dependencies: BTreeMap<String, DepSpec>,
}

#[derive(Deserialize)]
struct Package {
    name: String,
    #[serde(default = "d_version")]
    #[allow(dead_code)]
    version: String,
    #[serde(rename = "type", default = "d_type")]
    kind: String, // exe | static | shared
    #[serde(default = "d_std")]
    std: u32,
    #[serde(default = "d_sources")]
    sources: Vec<String>,
    #[serde(default = "d_include")]
    include: Vec<String>,
    #[serde(default)]
    defines: Vec<String>,
    #[serde(default)]
    cxxflags: Vec<String>,
    #[serde(default)]
    libs: Vec<String>,
    assets: Option<String>,
}

fn d_version() -> String { "0.1.0".into() }
fn d_type() -> String { "exe".into() }
fn d_std() -> u32 { 20 }
fn d_sources() -> Vec<String> { vec!["src/*.cpp".into(), "src/*.c".into(), "src/*.cc".into()] }
fn d_include() -> Vec<String> { vec!["include".into(), "src".into()] }

/// `glfw = "*"` / `glfw = "3.3.9"`  ou  `minhalib = { git = "...", tag = "...", ... }`
#[derive(Deserialize)]
#[serde(untagged)]
enum DepSpec {
    Version(String),
    Custom(CustomDep),
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct CustomDep {
    git: String,
    tag: String,
    kind: Option<String>, // cmake | header | sources | system
    subdir: String,
    cmake: Vec<String>,
    libs: Vec<String>,
    libs_win: Vec<String>,
    sys: Vec<String>,
    sys_win: Vec<String>,
    inc: Vec<String>,
    defines: Vec<String>,
    deps: Vec<String>,
    sources: Vec<String>,
    shared: bool,
    sdk_env: String,
    sdk_dir: String,
    libdir: String,
    libdir_win: String,
    apt: Vec<String>,     // system -dev packages (Debian/Ubuntu)
    sys_inc: Vec<String>, // extra absolute include dirs
}

// ───────────────────────────── CLI ─────────────────────────────

#[derive(Parser)]
#[command(name = "rsfmake", version, about = "C++ package/build manager on top of CMake + Ninja")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Create a new project
    New { name: String },
    /// Create rsfmake.toml in the current directory
    Init,
    /// Build the project (and its dependencies)
    Build(BuildArgs),
    /// Build and run
    Run {
        #[command(flatten)]
        b: BuildArgs,
        #[arg(last = true)]
        args: Vec<String>,
    },
    /// Only download and build the dependencies
    Deps(BuildArgs),
    /// Remove bin/ (--all also removes redist/)
    Clean {
        #[arg(long)]
        all: bool,
    },
    /// List the built-in libraries
    List,
}

#[derive(Args, Clone)]
struct BuildArgs {
    /// Release build (default: debug)
    #[arg(short, long)]
    release: bool,
    /// linux | windows (default: the host)
    #[arg(long)]
    target: Option<String>,
    /// x64 | arm64 (default: the host's)
    #[arg(long)]
    arch: Option<String>,
}

// ───────────────────────────── Contexto ─────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq)]
enum Plat { Linux, Windows }
#[derive(Clone, Copy, PartialEq, Eq)]
enum Arch { X64, Arm64 }

impl Plat {
    fn s(self) -> &'static str { match self { Plat::Linux => "linux", Plat::Windows => "windows" } }
}
impl Arch {
    fn s(self) -> &'static str { match self { Arch::X64 => "x64", Arch::Arm64 => "arm64" } }
}

struct Ctx {
    root: PathBuf,
    target: Plat,
    arch: Arch,
    release: bool,
    env: Vec<(String, String)>,
    toolchain: Option<PathBuf>,
}

impl Ctx {
    fn new(root: PathBuf, a: &BuildArgs) -> Result<Self> {
        let host = if cfg!(windows) { Plat::Windows } else { Plat::Linux };
        let host_arch = if cfg!(target_arch = "aarch64") { Arch::Arm64 } else { Arch::X64 };
        let target = match a.target.as_deref() {
            None => host,
            Some("linux") => Plat::Linux,
            Some("windows") | Some("win") | Some("win32") => Plat::Windows,
            Some(o) => bail!("invalid target '{o}' (use linux or windows)"),
        };
        let arch = match a.arch.as_deref() {
            None => host_arch,
            Some("x64") | Some("x86_64") | Some("amd64") => Arch::X64,
            Some("arm64") | Some("aarch64") => Arch::Arm64,
            Some(o) => bail!("invalid arch '{o}' (use x64 or arm64)"),
        };
        Ok(Ctx { root, target, arch, release: a.release, env: vec![], toolchain: None })
    }

    fn cfg(&self) -> &'static str { if self.release { "release" } else { "debug" } }

    /// "linux", "windows", ou "linux_arm64" quando não é x64
    fn platdir(&self) -> String {
        if self.arch == Arch::X64 { self.target.s().into() } else { format!("{}_{}", self.target.s(), self.arch.s()) }
    }
    /// redist/<plataforma>/<arch>
    fn prefix(&self) -> PathBuf { self.root.join("redist").join(self.target.s()).join(self.arch.s()) }
    /// bin/<plataforma>+<config>
    fn out(&self) -> PathBuf { self.root.join("bin").join(format!("{}+{}", self.platdir(), self.cfg())) }
    /// bin/build_temp
    fn tmp(&self) -> PathBuf { self.root.join("bin").join("build_temp") }

    fn cmd(&self, prog: &str) -> Command {
        let mut c = Command::new(prog);
        for (k, v) in &self.env { c.env(k, v); }
        c
    }

    /// Escolhe/configura o toolchain conforme host → alvo.
    fn setup_toolchain(&mut self) -> Result<()> {
        let host_win = cfg!(windows);
        let host_arch = if cfg!(target_arch = "aarch64") { Arch::Arm64 } else { Arch::X64 };
        std::fs::create_dir_all(self.tmp())?;

        for t in ["cmake", "git"] {
            if which(t).is_none() { bail!("'{t}' not found in PATH"); }
        }
        if !host_win && which("ninja").is_none() {
            bail!("'ninja' not found (sudo apt install ninja-build)");
        }

        match (host_win, self.target) {
            (true, Plat::Linux) => bail!("building for Linux from Windows is not supported (use WSL)"),
            (true, Plat::Windows) => {
                if which("cl").is_none() {
                    eprintln!("[rsfmake] loading the MSVC environment...");
                    self.env = msvc_env(self.arch)?;
                }
            }
            (false, Plat::Windows) => {
                if self.arch != Arch::X64 { bail!("cross-compiling to Windows ARM64 is not supported from Linux"); }
                let pre = "x86_64-w64-mingw32";
                let pick = |b: &str| {
                    let posix = format!("{pre}-{b}-posix");
                    if which(&posix).is_some() { posix } else { format!("{pre}-{b}") }
                };
                let (cc, cxx) = (pick("gcc"), pick("g++"));
                if which(&cxx).is_none() { bail!("MinGW not found (sudo apt install g++-mingw-w64-x86-64)"); }
                let tc = format!(
                    "set(CMAKE_SYSTEM_NAME Windows)\nset(CMAKE_SYSTEM_PROCESSOR x86_64)\n\
set(CMAKE_C_COMPILER {cc})\nset(CMAKE_CXX_COMPILER {cxx})\n\
set(CMAKE_RC_COMPILER {pre}-windres)\n\
set(CMAKE_FIND_ROOT_PATH_MODE_PROGRAM NEVER)\n"
                );
                self.write_toolchain(&tc)?;
            }
            (false, Plat::Linux) => {
                if self.arch != host_arch {
                    let (triple, proc) = match self.arch {
                        Arch::Arm64 => ("aarch64-linux-gnu", "aarch64"),
                        Arch::X64 => ("x86_64-linux-gnu", "x86_64"),
                    };
                    if which(&format!("{triple}-g++")).is_none() {
                        bail!("cross compiler '{triple}-g++' not found (sudo apt install g++-{triple})");
                    }
                    let tc = format!(
                        "set(CMAKE_SYSTEM_NAME Linux)\nset(CMAKE_SYSTEM_PROCESSOR {proc})\n\
set(CMAKE_C_COMPILER {triple}-gcc)\nset(CMAKE_CXX_COMPILER {triple}-g++)\n\
set(CMAKE_FIND_ROOT_PATH_MODE_PROGRAM NEVER)\n"
                    );
                    self.write_toolchain(&tc)?;
                }
            }
        }
        Ok(())
    }

    fn write_toolchain(&mut self, content: &str) -> Result<()> {
        let p = self.tmp().join(format!("toolchain-{}.cmake", self.platdir()));
        std::fs::write(&p, content)?;
        self.toolchain = Some(p);
        Ok(())
    }
}

// ───────────────────────────── Utilitários ─────────────────────────────

fn fwd(p: &Path) -> String { p.to_string_lossy().replace('\\', "/") }

fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    let exts: &[&str] = if cfg!(windows) { &[".exe", ".cmd", ".bat", ""] } else { &[""] };
    for dir in std::env::split_paths(&path) {
        for e in exts {
            let p = dir.join(format!("{name}{e}"));
            if p.is_file() { return Some(p); }
        }
    }
    None
}

fn run(cmd: &mut Command, what: &str) -> Result<()> {
    let st = cmd.status().with_context(|| format!("could not run {what} (is it in PATH?)"))?;
    if !st.success() { bail!("{what} failed ({st})"); }
    Ok(())
}

fn dedup(v: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    v.into_iter().filter(|x| seen.insert(x.clone())).collect()
}

fn quote(v: &[String]) -> String {
    v.iter().map(|s| format!("\"{s}\"")).collect::<Vec<_>>().join(" ")
}

fn copy_dir(src: &Path, dst: &Path) -> Result<()> {
    std::fs::create_dir_all(dst)?;
    for e in std::fs::read_dir(src)? {
        let e = e?;
        let to = dst.join(e.file_name());
        if e.file_type()?.is_dir() { copy_dir(&e.path(), &to)?; } else { std::fs::copy(e.path(), to)?; }
    }
    Ok(())
}

#[cfg(windows)]
fn msvc_env(arch: Arch) -> Result<Vec<(String, String)>> {
    use std::os::windows::process::CommandExt;
    let pf = std::env::var("ProgramFiles(x86)").unwrap_or_else(|_| r"C:\Program Files (x86)".into());
    let vswhere = PathBuf::from(pf).join(r"Microsoft Visual Studio\Installer\vswhere.exe");
    let out = Command::new(&vswhere)
    .args(["-latest", "-products", "*", "-requires",
          "Microsoft.VisualStudio.Component.VC.Tools.x86.x64", "-property", "installationPath"])
    .output()
    .context("vswhere not found: install Visual Studio / Build Tools with the C++ workload")?;
    let inst = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if inst.is_empty() { bail!("Visual Studio with C++ tools not found"); }
    let bat = PathBuf::from(inst).join(r"VC\Auxiliary\Build\vcvarsall.bat");
    let a = match arch { Arch::X64 => "x64", Arch::Arm64 => "x64_arm64" };
    let out = Command::new("cmd")
    .raw_arg(format!("/C \"\"{}\" {} >nul && set\"", bat.display(), a))
    .output()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let vars: Vec<(String, String)> = text
    .lines()
    .filter_map(|l| l.split_once('='))
    .filter(|(k, _)| !k.is_empty() && !k.starts_with('='))
    .map(|(k, v)| (k.to_string(), v.trim_end().to_string()))
    .collect();
    if vars.is_empty() { bail!("failed to load the MSVC environment"); }
    Ok(vars)
}

#[cfg(not(windows))]
fn msvc_env(_: Arch) -> Result<Vec<(String, String)>> { bail!("MSVC only exists on Windows") }

// ───────────────────────────── Dependências ─────────────────────────────

fn custom_to_lib(name: &str, c: &CustomDep) -> Result<Lib> {
    let kind = match c.kind.as_deref() {
        Some("cmake") => Kind::Cmake,
        Some("header") => Kind::Header,
        Some("sources") => Kind::Sources,
        Some("system") => Kind::System,
        Some("prebuilt") => Kind::Prebuilt,
        Some(o) => bail!("invalid kind '{o}' in [{name}]"),
        None if !c.libs.is_empty() || !c.cmake.is_empty() => Kind::Cmake,
        None if !c.sources.is_empty() => Kind::Sources,
        None => Kind::Header,
    };
    if !matches!(kind, Kind::System | Kind::Prebuilt) && c.git.is_empty() { bail!("dependency '{name}' has no 'git'"); }
    let mut l = Lib::new(name, &c.git, if c.tag.is_empty() { "master" } else { &c.tag }, kind);
    l.subdir = c.subdir.clone();
    l.opts = c.cmake.clone();
    l.libs = c.libs.clone();
    l.libs_win = c.libs_win.clone();
    l.sys_linux = c.sys.clone();
    l.sys_win = c.sys_win.clone();
    l.inc = c.inc.clone();
    l.defs = c.defines.clone();
    l.deps = c.deps.clone();
    l.srcs = c.sources.clone();
    l.shared = c.shared;
    l.sdk_env = c.sdk_env.clone();
    l.sdk_dir = if c.sdk_dir.is_empty() { name.to_string() } else { c.sdk_dir.clone() };
    l.libdir_linux = c.libdir.clone();
    l.libdir_win = if c.libdir_win.is_empty() { c.libdir.clone() } else { c.libdir_win.clone() };
    l.apt = c.apt.clone();
    l.sys_inc = c.sys_inc.clone();
    l.help = format!("Extract the '{name}' SDK into redist/_sdk/{} (or set {})", l.sdk_dir, l.sdk_env);
    Ok(l)
}

/// No Windows não existe ncurses nativo: usa PDCursesMod (que expõe a mesma API).
/// Também troca `sqlite3` (lib do sistema no Linux) pela amalgamation compilada junto com o projeto.
fn curses_alias(name: &str, win: bool) -> &str {
    if !win { return name; }
    match name {
        "ncurses" | "ncursesw" => "pdcurses",
        "sqlite3" => "sqlite3_amalgamation",
        "mysqlpp" => "mysqlpp_src",
        _ => name,
    }
}

/// Expande dependências transitivas; resultado em ordem "deps primeiro".
fn resolve(m: &Manifest, win: bool) -> Result<Vec<Lib>> {
    fn visit(
        orig: &str,
        win: bool,
        wanted: &BTreeMap<String, DepSpec>,
        reg: &HashMap<String, Lib>,
        out: &mut Vec<Lib>,
        seen: &mut HashSet<String>,
    ) -> Result<()> {
        let name = curses_alias(orig, win);
        if !win && name == "pdcurses" {
            bail!("'pdcurses' is only supported on Windows; on Linux use 'ncurses' (or 'ncursesw')");
        }
        if !seen.insert(name.to_string()) { return Ok(()); }
        let swapped = name != orig;
        let lib = match wanted.get(orig) {
            Some(DepSpec::Custom(c)) if !swapped => custom_to_lib(name, c)?,
            other => {
                let mut l = reg.get(name).cloned()
                .ok_or_else(|| anyhow!("unknown library '{name}' (see `rsfmake list` or use the {{ git = ... }} form)"))?;
                if let (false, Some(DepSpec::Version(v))) = (swapped, other) {
                    if !v.is_empty() && v != "*" { l.tag = v.clone(); }
                }
                l
            }
        };
        let mut all_deps = lib.deps.clone();
        if win { all_deps.extend(lib.deps_win.iter().cloned()); }
        for d in all_deps { visit(&d, win, wanted, reg, out, seen)?; }
        out.push(lib);
        Ok(())
    }
    let reg = registry();
    let (mut out, mut seen) = (vec![], HashSet::new());
    for name in m.dependencies.keys() { visit(name, win, &m.dependencies, &reg, &mut out, &mut seen)?; }
    Ok(out)
}

fn fetch(ctx: &Ctx, lib: &Lib) -> Result<PathBuf> {
    let base = ctx.root.join("redist").join("_src");
    let dir = base.join(lib.repo_dir());
    if dir.exists() { return Ok(dir); }
    std::fs::create_dir_all(&base)?;
    let part = base.join(format!("{}.partial", lib.repo_dir()));
    if part.exists() { std::fs::remove_dir_all(&part)?; }
    eprintln!("[rsfmake] downloading {} @ {}", lib.name, lib.tag);
    if is_commit(&lib.tag) {
        let git = |args: &[&str]| run(Command::new("git").arg("-C").arg(&part).args(args), "git");
        run(Command::new("git").args(["init", "-q"]).arg(&part), "git init")?;
        git(&["fetch", "-q", "--depth", "1", &lib.git, &lib.tag])?;
        git(&["checkout", "-q", "FETCH_HEAD"])?;
        // submódulos com caminho relativo precisam de um remote
        git(&["remote", "add", "origin", &lib.git])?;
        // no Windows bastam os submódulos diretos (os aninhados do NanoGUI são só para Linux/Python)
        let mut sub = vec!["submodule", "update", "--init", "--depth", "1"];
        if ctx.target == Plat::Linux { sub.push("--recursive"); }
        git(&sub)?;
        // exceção: o NanoGUI usa o tsl/robin_map.h, um submódulo dentro de outro
        if lib.name == "nanogui" && ctx.target == Plat::Windows {
            git(&["-C", "ext/nanobind", "submodule", "update", "--init", "--depth", "1"])?;
        }
    } else {
        run(
            Command::new("git")
            .args(["clone", "--depth", "1", "--recurse-submodules", "--shallow-submodules", "--branch"])
            .arg(&lib.tag).arg(&lib.git).arg(&part),
            "git clone",
        )?;
    }
    std::fs::rename(&part, &dir)?;
    Ok(dir)
}

fn build_cmake_dep(ctx: &Ctx, l: &Lib, src: &Path) -> Result<()> {
    let prefix = ctx.prefix();
    let stamp = prefix.join(".stamps").join(format!("{}-{}.ok", l.name, l.tag.replace('/', "_")));
    if stamp.exists() {
        eprintln!("[rsfmake] {} (cached)", l.name);
        return Ok(());
    }
    let bdir = ctx.tmp().join("deps").join(ctx.platdir()).join(&l.name);
    let sdir = if l.subdir.is_empty() { src.to_path_buf() } else { src.join(&l.subdir) };
    eprintln!("[rsfmake] building {} -> {}", l.name, prefix.display());

    let mut c = ctx.cmd("cmake");
    c.arg("-S").arg(&sdir).arg("-B").arg(&bdir).args([
        "-G", "Ninja",
        "-DCMAKE_BUILD_TYPE=Release",
        "-DCMAKE_INSTALL_LIBDIR=lib",
        "-DCMAKE_POSITION_INDEPENDENT_CODE=ON",
        "-DCMAKE_POLICY_VERSION_MINIMUM=3.5",
        "-DCMAKE_POLICY_DEFAULT_CMP0091=NEW",
        "-DCMAKE_MSVC_RUNTIME_LIBRARY=MultiThreadedDLL",
    ]);
    c.arg(format!("-DCMAKE_INSTALL_PREFIX={}", fwd(&prefix)));
    let mut prefix_path = fwd(&prefix);
    if ctx.target == Plat::Windows {
        // lib instalada à mão (ex: libpq para o libpqxx): o find_package do CMake precisa achá-la
        if let Some(root) = win_root(ctx, l) { prefix_path = format!("{};{}", prefix_path, fwd(&root)); }
    }
    c.arg(format!("-DCMAKE_PREFIX_PATH={}", prefix_path));
    c.arg(format!("-DBUILD_SHARED_LIBS={}", if l.shared { "ON" } else { "OFF" }));
    // UTF-8: MSVC nativo no Windows; GCC/Clang/MinGW nos demais casos
    if cfg!(windows) && ctx.target == Plat::Windows {
        c.arg("-DCMAKE_C_FLAGS=/utf-8");
        // passar CMAKE_CXX_FLAGS substitui os padrões do CMake, então o /EHsc precisa voltar
        c.arg("-DCMAKE_CXX_FLAGS=/utf-8 /EHsc /DWIN32 /D_WINDOWS");
    } else {
        c.arg("-DCMAKE_C_FLAGS=-finput-charset=UTF-8 -fexec-charset=UTF-8");
        c.arg("-DCMAKE_CXX_FLAGS=-finput-charset=UTF-8 -fexec-charset=UTF-8");
    }
    if let Some(t) = &ctx.toolchain { c.arg(format!("-DCMAKE_TOOLCHAIN_FILE={}", fwd(t))); }
    c.args(&l.opts);
    run(&mut c, &format!("cmake configure ({})", l.name))?;
    // o env também vale para scripts `cmake -P` chamados durante o build (bin2c do NanoGUI no CMake 4)
    run(ctx.cmd("cmake").env("CMAKE_POLICY_VERSION_MINIMUM", "3.5").arg("--build").arg(&bdir), &format!("build ({})", l.name))?;
    run(ctx.cmd("cmake").arg("--install").arg(&bdir), &format!("install ({})", l.name))?;

    std::fs::create_dir_all(stamp.parent().unwrap())?;
    std::fs::write(stamp, "ok")?;
    Ok(())
}

/// SDK proprietário baixado à mão: copia binários para redist/<plat>/<arch>/{lib,bin}.
/// Windows: pasta padrão do instalador. Linux (só há o .tar.gz): /opt ou a pasta pessoal.
fn find_system_fmod(target: Plat) -> Option<PathBuf> {
    if target == Plat::Windows {
        let pf = std::env::var("ProgramFiles(x86)").unwrap_or_else(|_| r"C:\Program Files (x86)".into());
        let dir = Path::new(&pf).join("FMOD SoundSystem").join("FMOD Studio API Windows");
        return dir.is_dir().then_some(dir);
    }
    let mut bases = vec![PathBuf::from("/opt")];
    if let Ok(home) = std::env::var("HOME") {
        bases.push(PathBuf::from(&home));
        bases.push(PathBuf::from(&home).join("Downloads"));
    }
    bases.iter().find_map(|base| {
        let mut found: Vec<PathBuf> = std::fs::read_dir(base).ok()?.flatten().map(|e| e.path())
            .filter(|p| p.file_name().is_some_and(|n| {
                let n = n.to_string_lossy();
                n == "fmod" || (n.starts_with("fmodstudioapi") && n.ends_with("linux"))
            }) && p.join("api").join("core").is_dir())
            .collect();
        found.sort();
        found.pop() // a versão mais nova
    })
}

fn install_prebuilt(ctx: &Ctx, l: &Lib) -> Result<PathBuf> {
    let root = match std::env::var(&l.sdk_env) {
        Ok(p) if !l.sdk_env.is_empty() => PathBuf::from(p),
        _ => ctx.root.join("redist").join("_sdk").join(&l.sdk_dir),
    };
    // FMOD é instalado pelo usuário: sem FMOD_SDK nem redist/_sdk/fmod, procura no sistema
    let root = match l.sdk_dir == "fmod" && !root.is_dir() {
        true => find_system_fmod(ctx.target).unwrap_or(root),
        false => root,
    };
    if !root.is_dir() {
        bail!("SDK for '{}' not found at {}.\n{}", l.name, root.display(), l.help);
    }
    let win = ctx.target == Plat::Windows;
    let token = match (win, ctx.arch) {
        (true, Arch::X64) => "x64",
        (false, Arch::X64) => "x86_64",
        (_, Arch::Arm64) => "arm64",
    };
    let tpl = if win { &l.libdir_win } else { &l.libdir_linux };
    let dir = root.join(tpl.replace("{arch}", token));
    if !dir.is_dir() {
        bail!("library folder not found: {}\n{}", dir.display(), l.help);
    }
    let (lib_out, bin_out) = (ctx.prefix().join("lib"), ctx.prefix().join("bin"));
    std::fs::create_dir_all(&lib_out)?;
    std::fs::create_dir_all(&bin_out)?;
    for e in std::fs::read_dir(&dir)?.flatten() {
        let p = e.path();
        if !p.is_file() { continue; }
        let n = e.file_name().to_string_lossy().to_string();
        if win {
            if n.ends_with(".dll") { std::fs::copy(&p, bin_out.join(&n))?; }
            else if n.ends_with(".lib") { std::fs::copy(&p, lib_out.join(&n))?; }
        } else if n.contains(".so") {
            std::fs::copy(&p, lib_out.join(&n))?;
        }
    }
    eprintln!("[rsfmake] {} installed from {}", l.name, root.display());
    Ok(root)
}

/// Cria <prefixo>/include/ncurses.h -> <curses.h>, para o mesmo `#include <ncurses.h>` valer no Linux e no Windows.
fn write_ncurses_shim(ctx: &Ctx) -> Result<()> {
    let dir = ctx.prefix().join("include");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("ncurses.h");
    let body = "#pragma once\n// gerado pelo rsfmake: ncurses no Windows = PDCursesMod\n#include <curses.h>\n";
    if std::fs::read_to_string(&path).map(|s| s != body).unwrap_or(true) {
        std::fs::write(&path, body)?;
    }
    Ok(())
}

/// Faz o que o configure/bootstrap da MySQL++ faria: gera os headers e ajusta os includes do Windows.
fn prepare_mysqlpp(ctx: &Ctx, src: &Path) -> Result<()> {
    let lib = src.join("lib");

    let header = lib.join("mysql++.h");
    if !header.is_file() {
        let text = std::fs::read_to_string(lib.join("mysql++.h.in"))?
            .replace("@MYSQLPP_VERSION_MAJOR@", "3")
            .replace("@MYSQLPP_VERSION_MINOR@", "3")
            .replace("@MYSQLPP_VERSION_BUGFIX@", "0");
        std::fs::write(&header, text)?;
    }

    if !lib.join("querydef.h").is_file() {
        // o Git para Windows já traz o perl em <Git>/usr/bin
        let perl = which("perl")
            .or_else(|| {
                let git = which("git")?;
                Some(git.parent()?.parent()?.join("usr").join("bin").join("perl.exe")).filter(|p| p.is_file())
            })
            .ok_or_else(|| anyhow!("perl not found (it ships with Git for Windows)"))?;
        run(Command::new(perl).arg("querydef.pl").current_dir(&lib), "querydef.pl (mysql++)")?;
    }

    // o mysql.h da MariaDB não inclui windows.h/winsock2.h, e a MySQL++ conta com isso
    const MARK: &str = "// rsfmake: includes\n";
    const INCS: &str = "#if defined(_WIN32)\n#include <winsock2.h>\n#include <windows.h>\n#endif\n#include <cstring>\n";
    for e in std::fs::read_dir(&lib)?.flatten() {
        let p = e.path();
        if p.extension().is_some_and(|x| x == "cpp") {
            let body = std::fs::read(&p)?;
            if !body.starts_with(MARK.as_bytes()) {
                std::fs::write(&p, [MARK.as_bytes(), INCS.as_bytes(), body.as_slice()].concat())?;
            }
        }
    }

    // std::unary_function não existe mais no C++17
    let cpool = lib.join("cpool.cpp");
    let text = std::fs::read_to_string(&cpool)?;
    let old = " : std::unary_function<ConnInfoT, bool>";
    if text.contains(old) { std::fs::write(&cpool, text.replace(old, ""))?; }

    // permite tanto <mysql++.h> quanto <mysql++/mysql++.h>
    let out = ctx.prefix().join("include").join("mysql++");
    std::fs::create_dir_all(&out)?;
    for e in std::fs::read_dir(&lib)?.flatten() {
        if e.path().extension().is_some_and(|x| x == "h") {
            std::fs::copy(e.path(), out.join(e.file_name()))?;
        }
    }
    Ok(())
}

/// Confere os pacotes -dev (apt) exigidos pelas libs e oferece instalar os que faltam.
/// Só roda quando o host e o alvo são Linux; em outras distros apenas avisa.
fn ensure_apt(ctx: &Ctx, libs: &[Lib]) -> Result<()> {
    if cfg!(windows) || ctx.target != Plat::Linux { return Ok(()); }
    let wanted = dedup(libs.iter().flat_map(|l| l.apt.iter().cloned()).collect());
    if wanted.is_empty() { return Ok(()); }
    if which("dpkg-query").is_none() || which("apt-get").is_none() {
        eprintln!("[rsfmake] warning: no apt/dpkg; install manually: {}", wanted.join(" "));
        return Ok(());
    }
    let missing: Vec<String> = wanted.into_iter().filter(|p| {
        let out = Command::new("dpkg-query").args(["-W", "-f=${Status}", p.as_str()]).output();
        !matches!(out, Ok(o) if o.status.success() && String::from_utf8_lossy(&o.stdout).contains("install ok installed"))
    }).collect();
    if missing.is_empty() { return Ok(()); }

    let list = missing.join(" ");
    eprintln!("[rsfmake] missing system packages: {list}");
    if !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
        bail!("install with: sudo apt-get install {list}");
    }
    eprint!("[rsfmake] install now with `sudo apt-get install -y {list}`? [y/N] ");
    let mut ans = String::new();
    std::io::stdin().read_line(&mut ans)?;
    if !matches!(ans.trim().to_lowercase().as_str(), "s" | "sim" | "y" | "yes") {
        bail!("missing packages: {list}");
    }
    let mut c = if std::env::var("USER").map(|u| u == "root").unwrap_or(false) { Command::new("apt-get") } else {
        let mut c = Command::new("sudo"); c.arg("apt-get"); c
    };
    c.args(["install", "-y"]).args(&missing);
    run(&mut c, "apt-get install")
}

/// Windows: confere cedo (com mensagem clara) o que no Linux o `apt` resolve sozinho.
/// Libs com `win_env` precisam da pasta indicada; as DLLs dela são copiadas para redist/windows/<arch>/bin.
fn check_windows_requirements(ctx: &Ctx, l: &Lib) -> Result<()> {
    if ctx.target != Plat::Windows { return Ok(()); }
    if l.linux_only {
        bail!("library '{}' is only available on Linux (no Windows build); remove it from [dependencies] when targeting Windows", l.name);
    }
    if l.win_env.is_empty() { return Ok(()); }
    let first = l.win_env.split(',').next().unwrap_or("").trim().to_string();
    if l.name == "vulkan" {
        if std::env::var("VULKAN_SDK").is_err() {
            bail!("'{}' needs {} on Windows.\n{}", l.name, first, l.win_help);
        }
        return Ok(());
    }
    let root = match win_root(ctx, l) {
        Some(r) => Some(r),
        None => download_win_sdk(ctx, l)?,
    };
    let Some(root) = root else {
        bail!("'{}' needs a manual install on Windows: set {} to the library folder.\n{}", l.name, l.win_env.replace(',', " or "), l.win_help);
    };
    let bin = ctx.prefix().join("bin");
    // o VLC deixa as DLLs na raiz e precisa da pasta plugins/ ao lado do .exe
    let vlc = l.name == "libvlc";
    if vlc && root.join("plugins").is_dir() {
        copy_dir(&root.join("plugins"), &bin.join("plugins"))?;
    }
    for d in WIN_DLL_DIRS.iter().copied().chain(vlc.then_some(".")) {
        if let Ok(rd) = std::fs::read_dir(root.join(d)) {
            for e in rd.flatten() {
                if e.path().extension().is_some_and(|x| x.eq_ignore_ascii_case("dll")) {
                    std::fs::create_dir_all(&bin)?;
                    std::fs::copy(e.path(), bin.join(e.file_name()))?;
                }
            }
        }
    }
    Ok(())
}

fn prepare_deps(ctx: &Ctx, libs: &[Lib]) -> Result<Vec<(Lib, Option<PathBuf>)>> {
    let mut out = vec![];
    for l in libs {
        check_windows_requirements(ctx, l)?;
        if l.kind == Kind::System { out.push((l.clone(), None)); continue; }
        if l.kind == Kind::Prebuilt {
            let sdk = install_prebuilt(ctx, l)?;
            out.push((l.clone(), Some(sdk)));
            continue;
        }
        let src = fetch(ctx, l)?;
        if l.kind == Kind::Cmake { build_cmake_dep(ctx, l, &src)?; }
        if l.name == "pdcurses" { write_ncurses_shim(ctx)?; }
        if l.name == "mysqlpp_src" { prepare_mysqlpp(ctx, &src)?; }
        out.push((l.clone(), Some(src)));
    }
    Ok(out)
}

fn include_dirs(ctx: &Ctx, l: &Lib, src: Option<&Path>) -> Vec<String> {
    let base = match l.kind {
        // libs do sistema: `inc` são caminhos absolutos (ex: /usr/include/mysql)
        Kind::System => return l.inc.iter().map(|i| i.replace('\\', "/")).collect(),
        Kind::Cmake => ctx.prefix(),
        _ => match src { Some(s) => s.to_path_buf(), None => return vec![] },
    };
    l.inc.iter().map(|i| fwd(&base.join(i))).collect()
}

/// Subpastas (relativas à raiz de uma lib instalada à mão no Windows) onde procurar .lib e .dll.
const WIN_LIB_DIRS: &[&str] = &["lib", "lib/x64", "lib64", "lib/VC/x64/MD", "sdk/lib", "VS2022/MS64/dll", "VS2019/MS64/dll", "MS64/dll"];
const WIN_DLL_DIRS: &[&str] = &["bin", "bin/x64", "VS2022/MS64/dll", "VS2019/MS64/dll", "MS64/dll"];

/// Windows: pasta raiz de uma lib instalada à mão (variável de ambiente `win_env`, aceita vários nomes separados por vírgula).
fn win_root(ctx: &Ctx, l: &Lib) -> Option<PathBuf> {
    // 1) variável de ambiente
    let from_env = l.win_env.split(',').map(str::trim).filter(|n| !n.is_empty())
        .filter_map(|n| std::env::var(n).ok())
        .map(PathBuf::from)
        .find(|p| p.is_dir());
    if from_env.is_some() { return from_env; }
    // 2) baixado antes pelo rsfmake em redist/_sdk/<lib>
    if let Some(p) = find_sdk_root(&ctx.root.join("redist").join("_sdk").join(&l.name)) { return Some(p); }
    // 3) PostgreSQL já instalado no local padrão
    if l.name == "libpqxx" {
        let mut dirs: Vec<PathBuf> = std::fs::read_dir(r"C:\Program Files\PostgreSQL").ok()?.flatten().map(|e| e.path()).collect();
        dirs.sort();
        return dirs.into_iter().rev().find(|d| d.join("lib").join("libpq.lib").is_file());
    }
    None
}

/// Pasta (ela mesma ou uma subpasta direta) que contém `include/`.
fn find_sdk_root(dir: &Path) -> Option<PathBuf> {
    let ok = |p: &Path| p.join("include").is_dir() || p.join("sdk").join("include").is_dir();
    if ok(dir) { return Some(dir.to_path_buf()); }
    std::fs::read_dir(dir).ok()?.flatten().map(|e| e.path()).find(|p| ok(p))
}

/// Windows: baixa o zip da lib (`win_zip`) para redist/_sdk/<lib> e extrai. Usa curl.exe e tar.exe, que já vêm no Windows 10+.
fn download_win_sdk(ctx: &Ctx, l: &Lib) -> Result<Option<PathBuf>> {
    if l.win_zip.is_empty() { return Ok(None); }
    let dir = ctx.root.join("redist").join("_sdk").join(&l.name);
    std::fs::create_dir_all(&dir)?;
    let zip = dir.join("download.zip");
    let mut got = false;
    for url in &l.win_zip {
        eprintln!("[rsfmake] downloading {} (Windows binaries): {}", l.name, url);
        let ok = Command::new("curl.exe").args(["-fL", "--retry", "3", "-o"]).arg(&zip).arg(url)
            .status().map(|s| s.success()).unwrap_or(false);
        if ok { got = true; break; }
        eprintln!("[rsfmake] download failed, trying next source...");
    }
    if !got { return Ok(None); }
    let sysroot = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    let sys_tar = Path::new(&sysroot).join("System32").join("tar.exe");
    // o VLC só traz o sdk/ no .7z, e o tar do Windows nem sempre abre 7z: usa o 7-Zip se houver
    let seven = [r"C:\Program Files\7-Zip\7z.exe", r"C:\Program Files (x86)\7-Zip\7z.exe"]
        .iter().map(Path::new).find(|p| p.is_file());
    let mut tar = match seven {
        Some(z) => {
            let mut c = Command::new(z);
            c.args(["x", "-y"]).arg(format!("-o{}", dir.display())).arg(&zip);
            c
        }
        None => {
            let mut c = Command::new(if sys_tar.is_file() { sys_tar } else { PathBuf::from("tar") });
            c.arg("-xf").arg(&zip).arg("-C").arg(&dir);
            c
        }
    };
    run(&mut tar, &format!("extract ({})", l.name))?;
    let _ = std::fs::remove_file(&zip);
    Ok(find_sdk_root(&dir))
}

/// (includes, link dirs) extras de libs do sistema, ex: Vulkan SDK.
fn system_paths(ctx: &Ctx, l: &Lib) -> (Vec<String>, Vec<String>) {
    if ctx.target == Plat::Windows && l.name != "vulkan" {
        if let Some(root) = win_root(ctx, l) {
            let mut inc = vec![fwd(&root.join("include"))];
            inc.extend(l.win_inc.iter().map(|i| fwd(&root.join(i))));
            let dirs = WIN_LIB_DIRS.iter().map(|d| root.join(d)).filter(|p| p.is_dir()).map(|p| fwd(&p)).collect();
            return (inc, dirs);
        }
    }
    if l.name == "vulkan" {
        if let Ok(sdk) = std::env::var("VULKAN_SDK") {
            let sdk = PathBuf::from(sdk);
            return if ctx.target == Plat::Windows {
                (vec![fwd(&sdk.join("Include"))], vec![fwd(&sdk.join("Lib"))])
            } else {
                (vec![fwd(&sdk.join("include"))], vec![fwd(&sdk.join("lib"))])
            };
        }
    }
    (vec![], vec![])
}

// ───────────────────────────── Geração do CMakeLists ─────────────────────────────

fn gen_cmake(ctx: &Ctx, m: &Manifest, deps: &[(Lib, Option<PathBuf>)]) -> Result<String> {
    let p = &m.package;
    let name = &p.name;
    let win = ctx.target == Plat::Windows;
    let mut c = String::new();

    writeln!(c, "cmake_minimum_required(VERSION 3.20)")?;
    writeln!(c, "set(CMAKE_MSVC_RUNTIME_LIBRARY \"MultiThreadedDLL\")")?;
    writeln!(c, "project({name} LANGUAGES C CXX)")?;
    writeln!(c, "set(CMAKE_CXX_STANDARD {})", p.std)?;
    writeln!(c, "set(CMAKE_CXX_STANDARD_REQUIRED ON)\nset(CMAKE_CXX_EXTENSIONS OFF)\nset(CMAKE_C_STANDARD 11)")?;
    let out = fwd(&ctx.out());
    for v in ["RUNTIME", "LIBRARY", "ARCHIVE"] {
        writeln!(c, "set(CMAKE_{v}_OUTPUT_DIRECTORY \"{out}\")")?;
    }

    // fontes do projeto
    let root = fwd(&ctx.root);
    let pats: Vec<String> = p.sources.iter().map(|s| format!("{root}/{s}")).collect();
    writeln!(c, "file(GLOB_RECURSE RSF_SOURCES CONFIGURE_DEPENDS {})", quote(&pats))?;

    // fontes de deps do tipo Sources (imgui, ...)
    let (mut dep_src, mut dep_glob) = (vec![], vec![]);
    for (l, src) in deps {
        if l.kind == Kind::Sources {
            if let Some(s) = src {
                for f in &l.srcs {
                    let full = fwd(&s.join(f));
                    if f.contains('*') { dep_glob.push(full); } else { dep_src.push(full); }
                }
            }
        }
    }
    writeln!(c, "set(RSF_DEP_SOURCES {})", quote(&dep_src))?;
    if !dep_glob.is_empty() {
        writeln!(c, "file(GLOB RSF_DEP_GLOB {})", quote(&dep_glob))?;
        writeln!(c, "list(APPEND RSF_DEP_SOURCES ${{RSF_DEP_GLOB}})")?;
    }

    match p.kind.as_str() {
        "exe" => writeln!(c, "add_executable({name} ${{RSF_SOURCES}} ${{RSF_DEP_SOURCES}})")?,
        "static" => writeln!(c, "add_library({name} STATIC ${{RSF_SOURCES}} ${{RSF_DEP_SOURCES}})")?,
        "shared" => writeln!(c, "add_library({name} SHARED ${{RSF_SOURCES}} ${{RSF_DEP_SOURCES}})")?,
        k => bail!("invalid type '{k}' (use exe, static or shared)"),
    }

    // includes / defines / link
    let own_inc: Vec<String> = p.include.iter().map(|i| format!("{root}/{i}")).collect();
    let mut sys_inc = vec![fwd(&ctx.prefix().join("include"))];
    let mut link_dirs = vec![fwd(&ctx.prefix().join("lib"))];
    let mut defs = p.defines.clone();
    if win {
        // evita que <windows.h> inclua o winsock.h antigo (conflita com winsock2.h usado por libpq, asio, httplib, ...)
        // e que os macros min/max do Windows quebrem std::min/std::max
        defs.push("WIN32_LEAN_AND_MEAN".into());
        defs.push("NOMINMAX".into());
    }
    for (l, src) in deps {
        sys_inc.extend(include_dirs(ctx, l, src.as_deref()));
        if !win { sys_inc.extend(l.sys_inc.iter().cloned()); }
        defs.extend(l.defs.clone());
        let (i, d) = system_paths(ctx, l);
        sys_inc.extend(i);
        link_dirs.extend(d);
    }
    // ordem de link: dependentes antes das dependências (importa para .a no Linux)
    let mut link = vec![];
    let mut sys = vec![];
    for (l, _) in deps.iter().rev() {
        link.extend(l.link_names(win).iter().cloned());
        sys.extend(l.sys_for(win).iter().cloned());
    }
    let mut all_link = dedup(link);
    all_link.extend(dedup(sys));
    all_link.extend(p.libs.clone());

    writeln!(c, "target_include_directories({name} PRIVATE {})", quote(&own_inc))?;
    writeln!(c, "target_include_directories({name} SYSTEM PRIVATE {})", quote(&dedup(sys_inc)))?;
    if !defs.is_empty() {
        writeln!(c, "target_compile_definitions({name} PRIVATE {})", dedup(defs).join(" "))?;
    }
    // UTF-8 em fontes e strings literais (MSVC e GCC/Clang/MinGW)
    writeln!(c, "if(MSVC)")?;
    writeln!(c, "  target_compile_options({name} PRIVATE /utf-8)")?;
    // sem isto o MSVC diz que é C++98, e a MySQL++ tenta usar std::auto_ptr
    if deps.iter().any(|(l, _)| l.name == "mysqlpp_src") {
        writeln!(c, "  target_compile_options({name} PRIVATE /Zc:__cplusplus)")?;
    }
    writeln!(c, "else()")?;
    writeln!(c, "  target_compile_options({name} PRIVATE -finput-charset=UTF-8 -fexec-charset=UTF-8)")?;
    writeln!(c, "endif()")?;
    if !p.cxxflags.is_empty() {
        writeln!(c, "target_compile_options({name} PRIVATE {})", quote(&p.cxxflags))?;
    }
    writeln!(c, "target_link_directories({name} PRIVATE {})", quote(&dedup(link_dirs)))?;
    if !all_link.is_empty() {
        writeln!(c, "target_link_libraries({name} PRIVATE {})", all_link.join(" "))?;
    }

    if !win {
        writeln!(c, "set_target_properties({name} PROPERTIES BUILD_RPATH \"\\$ORIGIN\")")?;
    }
    if win && !cfg!(windows) {
        // MinGW cross: runtime estático para não depender de DLLs do gcc
        writeln!(c, "target_link_options({name} PRIVATE -static)")?;
    }
    Ok(c)
}

// ───────────────────────────── Comandos ─────────────────────────────

fn find_root() -> Result<PathBuf> {
    let mut d = std::env::current_dir()?;
    loop {
        if d.join("rsfmake.toml").is_file() { return Ok(d); }
        if !d.pop() { bail!("rsfmake.toml not found (use `rsfmake new` or `rsfmake init`)"); }
    }
}

fn load_manifest(root: &Path) -> Result<Manifest> {
    let txt = std::fs::read_to_string(root.join("rsfmake.toml"))?;
    toml::from_str(&txt).context("invalid rsfmake.toml")
}

fn copy_runtime(ctx: &Ctx, out: &Path) -> Result<()> {
    let prefix = ctx.prefix();
    if ctx.target == Plat::Windows {
        // Algumas libs (ex: MariaDB Connector/C) instalam a DLL em lib/ em vez de bin/
        for sub in ["bin", "lib"] {
            if let Ok(rd) = std::fs::read_dir(prefix.join(sub)) {
                for e in rd.flatten() {
                    let p = e.path();
                    if p.is_file() && p.extension().is_some_and(|x| x.eq_ignore_ascii_case("dll")) {
                        std::fs::copy(&p, out.join(e.file_name()))?;
                    }
                }
            }
        }
        if prefix.join("bin").join("plugins").is_dir() {
            copy_dir(&prefix.join("bin").join("plugins"), &out.join("plugins"))?;
        }
        // O conector da MariaDB exporta a mesma API do MySQL; se algo pedir libmysql.dll, entrega a libmariadb.dll com esse nome
        let maria = out.join("libmariadb.dll");
        if maria.is_file() {
            std::fs::copy(&maria, out.join("libmysql.dll"))?;
        }
    } else if let Ok(rd) = std::fs::read_dir(prefix.join("lib")) {
        for e in rd.flatten() {
            if e.file_name().to_string_lossy().contains(".so") && e.path().is_file() {
                std::fs::copy(e.path(), out.join(e.file_name()))?;
            }
        }
    }
    Ok(())
}

fn cmd_build(root: &Path, b: &BuildArgs, deps_only: bool) -> Result<Option<PathBuf>> {
    let m = load_manifest(root)?;
    let mut ctx = Ctx::new(root.to_path_buf(), b)?;
    ctx.setup_toolchain()?;

    let libs = resolve(&m, ctx.target == Plat::Windows)?;
    ensure_apt(&ctx, &libs)?;
    let deps = prepare_deps(&ctx, &libs)?;
    if deps_only { return Ok(None); }

    let name = format!("{}+{}", ctx.platdir(), ctx.cfg());
    let gen = ctx.tmp().join(&name).join("gen");
    let bld = ctx.tmp().join(&name).join("build");
    std::fs::create_dir_all(&gen)?;
    std::fs::create_dir_all(ctx.out())?;
    std::fs::write(gen.join("CMakeLists.txt"), gen_cmake(&ctx, &m, &deps)?)?;

    let mut c = ctx.cmd("cmake");
    c.arg("-S").arg(&gen).arg("-B").arg(&bld).args(["-G", "Ninja", "-DCMAKE_EXPORT_COMPILE_COMMANDS=ON"]);
    c.arg(format!("-DCMAKE_BUILD_TYPE={}", if ctx.release { "Release" } else { "Debug" }));
    if let Some(t) = &ctx.toolchain { c.arg(format!("-DCMAKE_TOOLCHAIN_FILE={}", fwd(t))); }
    run(&mut c, "cmake configure")?;
    run(ctx.cmd("cmake").arg("--build").arg(&bld), "cmake build")?;

    // compile_commands.json na raiz (clangd / KDevelop / VSCode)
    let _ = std::fs::copy(bld.join("compile_commands.json"), root.join("compile_commands.json"));

    let out = ctx.out();
    copy_runtime(&ctx, &out)?;
    if let Some(a) = &m.package.assets {
        let src = root.join(a);
        if src.is_dir() { copy_dir(&src, &out.join(a))?; }
    }

    let exe = out.join(if ctx.target == Plat::Windows { format!("{}.exe", m.package.name) } else { m.package.name.clone() });
    eprintln!("[rsfmake] done: {}", out.display());
    Ok(Some(exe))
}

fn scaffold(dir: &Path, name: &str) -> Result<()> {
    std::fs::create_dir_all(dir.join("src"))?;
    let toml = format!(
        r#"[package]
        name = "{name}"
        version = "0.1.0"
        type = "exe"        # exe | static | shared
        std = 20
        # sources = ["src/*.cpp"]
        # include = ["include", "src"]
        # defines = []
        # assets  = "assets"

        [dependencies]
        nlohmann_json = "*"
        # glfw = "*"
        # opengl = "*"
        # vulkan = "*"
        # glm = "*"
        # tinygltf = "*"
        # bullet3 = "*"
        # imgui_glfw_gl3 = "*"
        # ncurses = "*"     # TUI: ncurses on Linux, PDCursesMod on Windows (#include <ncurses.h> on both)

        # Custom lib (any git repo with CMake):
        # fmod = "*"        # Proprietary SDK: extract into redist/_sdk/fmod
        # minhalib = {{ git = "https://github.com/x/y.git", tag = "v1.0", cmake = ["-DY_TESTS=OFF"], libs = ["y"], inc = ["include/y"] }}
        "#
    );
    let main = r##"#include <nlohmann/json.hpp>
    #include <iostream>

    int main() {
    nlohmann::json j = {{"tool", "rsfmake"}, {"ok", true}};
    std::cout << j.dump(2) << "\n";
    return 0;
}
"##;
let write_new = |p: PathBuf, s: &str| -> Result<()> { if !p.exists() { std::fs::write(p, s)?; } Ok(()) };
write_new(dir.join("rsfmake.toml"), &toml)?;
write_new(dir.join("src/main.cpp"), main)?;
write_new(dir.join(".gitignore"), "bin/\nredist/\ncompile_commands.json\n")?;
Ok(())
}

fn main() -> Result<()> {
    match Cli::parse().cmd {
        Cmd::New { name } => {
            let dir = PathBuf::from(&name);
            if dir.exists() { bail!("'{name}' already exists"); }
            scaffold(&dir, &name)?;
            eprintln!("[rsfmake] project '{name}' created. cd {name} && rsfmake run");
        }
        Cmd::Init => {
            let cwd = std::env::current_dir()?;
            let name = cwd.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "app".into());
            scaffold(&cwd, &name)?;
        }
        Cmd::Build(b) => { cmd_build(&find_root()?, &b, false)?; }
        Cmd::Deps(b) => { cmd_build(&find_root()?, &b, true)?; }
        Cmd::Run { b, args } => {
            let host_win = cfg!(windows);
            if let Some(t) = b.target.as_deref() {
                if (t == "windows") != host_win { bail!("cannot run a binary for another platform"); }
            }
            let exe = cmd_build(&find_root()?, &b, false)?.unwrap();
            let st = Command::new(&exe).args(args).current_dir(exe.parent().unwrap()).status()?;
            std::process::exit(st.code().unwrap_or(1));
        }
        Cmd::Clean { all } => {
            let root = find_root()?;
            let _ = std::fs::remove_dir_all(root.join("bin"));
            if all { let _ = std::fs::remove_dir_all(root.join("redist")); }
            eprintln!("[rsfmake] cleaned");
        }
        Cmd::List => {
            let reg = registry();
            let mut v: Vec<_> = reg.values().collect();
            v.sort_by(|a, b| a.name.cmp(&b.name));
            for l in v {
                let k = match l.kind { Kind::Cmake => "cmake", Kind::Header => "header", Kind::Sources => "sources", Kind::System => "system", Kind::Prebuilt => "sdk" };
                println!("{:<18} {:<8} {}", l.name, k, l.tag);
            }
        }
    }
    Ok(())
}