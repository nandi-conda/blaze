//! ra-jit as the `RUSTC` a build script runs (docs/no-rustc.md, step I): questions (`-vV`,
//! `--print ...`) are answered from what ra-jit knows of the toolchain ([`crate::answers`]),
//! and a probe, a crate on standard input or in a file that the script has "rustc" check
//! (`autocfg`, `anyhow`, `thiserror`, `rustix`), is given ra-jit's verdict on it, the one
//! `cargo blaze check` gives ([`crate::check::once`]): it compiles, and the files asked for
//! are written empty, or it does not, and the errors are said and the run fails, as rustc's
//! would.
//!
//! When a script invokes `RUSTC` for an actual compilation rather than a probe (for example
//! `--crate-type staticlib`, `--crate-type bin`, `--emit=obj`, or any invocation without
//! `--emit` that produces compiled artifacts), ra-jit delegates to the toolchain's rustc in
//! [`TOOLCHAIN`] inside the build script's environment and sandbox.
//!
//! A script is given this as `RUSTC` by [`crate::cargo::script_sandbox`], which links ra-jit
//! as `rustc` in the run's directory, with the toolchain's rustc in [`TOOLCHAIN`] and no
//! wrappers: ra-jit runs as this whenever it is started under the name `rustc`.

use std::{
    ffi::{OsStr, OsString},
    io::{Read as _, Write as _},
    path::{Path, PathBuf},
};

use anyhow::{Context as _, bail};

/// The variable that names, to this, the toolchain's rustc: what cargo gave the script as
/// `RUSTC`.
pub(crate) const TOOLCHAIN: &str = "BLAZE_SCRIPT_RUSTC";

/// The name ra-jit is started under to be this.
pub(crate) const NAME: &str = "rustc";

/// Whether this process was started as `rustc`, which is to be this.
pub(crate) fn is_me() -> bool {
    let Some(first) = std::env::args_os().next() else { return false };
    Path::new(&first).file_stem().is_some_and(|it| it == NAME)
}

/// Answers what the script asked rustc with the arguments of this process, and ends as rustc
/// would have.
pub(crate) fn command() -> ! {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let code = match run(&args) {
        Ok(code) => code,
        Err(why) => {
            let shown: Vec<_> = args.iter().map(|it| it.to_string_lossy()).collect();
            let shown = shown.join(" ");
            eprintln!("error: blaze can't answer `rustc {shown}` for a build script: {why:#}");
            1
        }
    };
    std::process::exit(code)
}

fn run(args: &[OsString]) -> anyhow::Result<i32> {
    let rustc = std::env::var_os(TOOLCHAIN)
        .with_context(|| format!("`{TOOLCHAIN}` does not name the toolchain's rustc"))?;
    // A question ra-jit has no answer of is not asked of rustc, and the cargo the load asks
    // of the standard library asks of the toolchain's rustc, through ra-jit's wrapper, not of
    // this.
    // SAFETY: nothing else runs yet in this process.
    unsafe {
        std::env::set_var("BLAZE_ANSWERS", "own");
        std::env::set_var("RUSTC", &rustc);
    }
    if crate::answers::is_question(args) {
        let mut stdin = Vec::new();
        if args.iter().any(|it| it == "-") {
            std::io::stdin().read_to_end(&mut stdin).context("reading standard input")?;
        }
        let answer = crate::answers::own_answer_of(&rustc, args, &stdin)
            .context("blaze has no answer of its own to this question")?;
        std::io::stdout().write_all(&answer)?;
        return Ok(0);
    }
    let text_args: Option<Vec<&str>> = args.iter().map(|it| it.to_str()).collect();
    if let Some(text_args) = text_args.as_deref()
        && is_probe(text_args)
    {
        let mut stdin = Vec::new();
        if text_args.contains(&"-") {
            std::io::stdin().read_to_end(&mut stdin).context("reading standard input")?;
        }
        let probe = Probe::of(text_args)?;
        return probe.answer(&rustc, &stdin);
    }
    run_rustc(&rustc, args)
}

/// Runs the toolchain's `rustc` with `args` when a build script invokes `$RUSTC` to compile an
/// artifact rather than check a probe.
fn run_rustc(rustc: &OsStr, args: &[OsString]) -> anyhow::Result<i32> {
    let status = std::process::Command::new(rustc)
        .args(args)
        .env_remove("BLAZE_ANSWERS")
        .env_remove(TOOLCHAIN)
        .status()
        .with_context(|| format!("running `{}`", Path::new(rustc).display()))?;
    Ok(status.code().unwrap_or(1))
}

/// What a script asked rustc to check: one crate, by itself.
#[derive(Debug, Default, PartialEq)]
struct Probe<'a> {
    /// The file, or `None` for standard input.
    input: Option<&'a str>,
    crate_name: Option<&'a str>,
    edition: Option<&'a str>,
    /// What rustc is told that decides the crate's cfgs, asked again as `--print cfg`.
    cfg_flags: Vec<&'a str>,
    /// Each kind asked for, and the path it is asked at.
    emit: Vec<(&'a str, Option<&'a str>)>,
    out_dir: Option<&'a str>,
    output: Option<&'a str>,
    extra_filename: &'a str,
}

/// The kinds of output a probe is given: what rustc writes of a crate it checks.
const EMITTED: [&str; 3] = ["metadata", "dep-info", "llvm-ir"];

/// The flags with a value that change nothing a probe is answered with.
const IGNORED_VALUED: [&str; 8] =
    ["-L", "--cap-lints", "-A", "-W", "--allow", "--warn", "--error-format", "--color"];

/// Splits a `rustc` flag from an attached value (`--flag=value`, `-Copt`, etc.).
fn split_flag(word: &str) -> (&str, Option<&str>) {
    match word.split_once('=') {
        Some((flag, value)) if flag.starts_with("--") => (flag, Some(value)),
        _ => match word.as_bytes() {
            [b'-', b'C' | b'Z' | b'L' | b'l' | b'A' | b'W' | b'D' | b'F', _, ..] => {
                (&word[..2], Some(&word[2..]))
            }
            _ => (word, None),
        },
    }
}

/// Flags that take a following argument when not written with `=` or attached.
fn is_valued_flag(flag: &str) -> bool {
    matches!(
        flag,
        "-o" | "-C"
            | "-Z"
            | "-L"
            | "-l"
            | "-A"
            | "-W"
            | "-D"
            | "-F"
            | "--crate-name"
            | "--crate-type"
            | "--edition"
            | "--out-dir"
            | "--emit"
            | "--cfg"
            | "--check-cfg"
            | "--target"
            | "--codegen"
            | "--extern"
            | "--sysroot"
            | "--remap-path-prefix"
            | "--env-set"
            | "--explain"
            | "--json"
            | "--diagnostic-width"
    ) || IGNORED_VALUED.contains(&flag)
}

/// Whether `args` is a check-only probe (`--emit` limited to `metadata`/`dep-info`/`llvm-ir`
/// and `--crate-type` limited to `lib`/`rlib`), rather than a compilation that produces an
/// artifact (`staticlib`, `cdylib`, `bin`, `--emit=obj`, `--emit=link`, no `--emit`, `@args`).
fn is_probe(args: &[&str]) -> bool {
    if args.iter().any(|it| it.starts_with('@')) {
        return false;
    }
    let mut saw_emit = false;
    let mut words = args.iter().copied();
    while let Some(word) = words.next() {
        let (flag, joined) = split_flag(word);
        let mut value = || joined.or_else(|| words.next());
        match flag {
            "--emit" => {
                let Some(kinds) = value() else { return false };
                for kind in kinds.split(',') {
                    let kind = kind.split_once('=').map_or(kind, |(k, _)| k);
                    if !EMITTED.contains(&kind) {
                        return false;
                    }
                    saw_emit = true;
                }
            }
            "--crate-type" => {
                let Some(kinds) = value() else { return false };
                for kind in kinds.split(',') {
                    if !matches!(kind, "lib" | "rlib") {
                        return false;
                    }
                }
            }
            _ if joined.is_none() && is_valued_flag(flag) => {
                _ = words.next();
            }
            _ => {}
        }
    }
    saw_emit
}

impl<'a> Probe<'a> {
    fn of(args: &[&'a str]) -> anyhow::Result<Probe<'a>> {
        let mut probe = Probe::default();
        let mut words = args.iter().copied();
        while let Some(word) = words.next() {
            let (flag, joined) = split_flag(word);
            let mut value = || {
                joined.or_else(|| words.next()).with_context(|| format!("`{flag}` has no value"))
            };
            match flag {
                "-" => probe.input_is(None)?,
                "--crate-name" => probe.crate_name = Some(value()?),
                "--edition" => probe.edition = Some(value()?),
                "--out-dir" => probe.out_dir = Some(value()?),
                "-o" => probe.output = Some(value()?),
                "--emit" => {
                    for kind in value()?.split(',') {
                        let (kind, path) = match kind.split_once('=') {
                            Some((kind, path)) => (kind, Some(path)),
                            None => (kind, None),
                        };
                        if !EMITTED.contains(&kind) {
                            bail!("blaze checks a probe, and `--emit={kind}` asks for more");
                        }
                        probe.emit.push((kind, path));
                    }
                }
                "--crate-type" => {
                    for kind in value()?.split(',') {
                        if !matches!(kind, "lib" | "rlib") {
                            bail!("blaze checks a library, not a `--crate-type {kind}`");
                        }
                    }
                }
                "--cfg" | "--target" => {
                    probe.cfg_flags.extend([flag, value()?]);
                }
                "-O" | "-g" => probe.cfg_flags.push(flag),
                "-C" | "--codegen" => {
                    let option = value()?;
                    if let Some(extra) = option.strip_prefix("extra-filename=") {
                        probe.extra_filename = extra;
                    } else {
                        probe.cfg_flags.extend(["-C", option]);
                    }
                }
                "-Z" => probe.cfg_flags.extend(["-Z", value()?]),
                _ if IGNORED_VALUED.contains(&flag) => _ = value()?,
                "-D" | "-F" | "--deny" | "--forbid" | "--force-warn" => {
                    bail!("blaze can't tell which lints rustc would find, which `{flag}` denies")
                }
                _ if !flag.starts_with('-') => probe.input_is(Some(word))?,
                _ => bail!("blaze does not know rustc's `{flag}`"),
            }
        }
        if probe.emit.is_empty() {
            bail!("rustc would link the crate, and blaze checks it");
        }
        if probe.output.is_some() && probe.emit.len() > 1 {
            bail!("`-o` with more than one `--emit`");
        }
        Ok(probe)
    }

    fn input_is(&mut self, input: Option<&'a str>) -> anyhow::Result<()> {
        if self.input.is_some() {
            bail!("more than one input");
        }
        self.input = Some(input.unwrap_or("-"));
        Ok(())
    }

    /// The crate's name: as given, or as rustc takes it of the file, `rust_out` for standard
    /// input.
    fn name(&self) -> anyhow::Result<String> {
        if let Some(name) = self.crate_name {
            return Ok(name.to_owned());
        }
        match self.input {
            Some("-") => Ok("rust_out".to_owned()),
            Some(file) => {
                let stem = Path::new(file).file_stem().and_then(OsStr::to_str);
                Ok(stem.context("an input with no name")?.replace('-', "_"))
            }
            None => bail!("no input"),
        }
    }

    /// Checks the crate with the toolchain of `rustc`, its source on `stdin` when that is
    /// the input: what rustc would end with, the files asked for written when it compiles.
    fn answer(&self, rustc: &OsStr, stdin: &[u8]) -> anyhow::Result<i32> {
        let name = self.name()?;
        // The cfgs the crate is checked with are those rustc would print for the same flags,
        // which ra-jit answers or does not.
        let mut asked: Vec<OsString> = self.cfg_flags.iter().map(OsString::from).collect();
        asked.extend(["--print", "cfg"].map(OsString::from));
        crate::answers::own_answer_of(rustc, &asked, &[])
            .context("blaze can't tell the cfgs rustc would check the crate with")?;
        let cfg_args: Vec<String> = self.cfg_flags.iter().map(|it| (*it).to_owned()).collect();
        let cfg = crate::cargo::own_script::cfg_of(&cfg_args);
        let target = self.cfg_flags.windows(2).find(|it| it[0] == "--target").map(|it| it[1]);
        let rustc =
            crate::answers::toolchain_rustc_of(rustc).context("its toolchain is not known")?;
        let sysroot =
            rustc.parent().and_then(Path::parent).context("its toolchain is not known")?;
        let dir = Scratch::new()?;
        let root = match self.input.context("no input")? {
            "-" => {
                let root = dir.path().join(format!("{name}.rs"));
                std::fs::write(&root, stdin)?;
                root
            }
            file => std::path::absolute(file)?,
        };
        let text = std::fs::read_to_string(&root)
            .with_context(|| format!("reading {}", root.display()))?;
        let edition = self.edition.unwrap_or("2015");
        if let Some(unknown) = features(&text, edition).into_iter().find(|it| !known_feature(it)) {
            bail!("blaze does not know whether the toolchain has the feature `{unknown}`");
        }
        let project = dir.path().join("rust-project.json");
        let described = serde_json::json!({
            "sysroot": sysroot,
            "sysroot_src": sysroot.join("lib/rustlib/src/rust/library"),
            "crates": [{
                "display_name": name,
                "root_module": root,
                "edition": edition,
                "deps": [],
                "cfg": cfg,
                "target": target,
                "env": {},
                "is_workspace_member": true,
                "is_proc_macro": false,
            }],
        });
        std::fs::write(&project, described.to_string())?;
        if let Some(refused) = crate::check::once(&project, &name)? {
            eprintln!("{refused}");
            return Ok(1);
        }
        for (kind, path) in &self.emit {
            let path = match (*path, self.output) {
                (Some(path), _) | (None, Some(path)) => PathBuf::from(path),
                (None, None) => {
                    let out_dir = Path::new(self.out_dir.unwrap_or("."));
                    let extra = self.extra_filename;
                    out_dir.join(match *kind {
                        "metadata" => format!("lib{name}{extra}.rmeta"),
                        "dep-info" => format!("{name}{extra}.d"),
                        _ => format!("{name}{extra}.ll"),
                    })
                }
            };
            let text = match *kind {
                "dep-info" => {
                    let root = root.display();
                    format!("{}: {root}\n\n{root}:\n", path.display())
                }
                _ => String::new(),
            };
            // `-o -` is standard output to rustc (rustix's probes), not a file named `-`.
            if path == Path::new("-") {
                std::io::stdout().write_all(text.as_bytes())?;
                continue;
            }
            std::fs::write(&path, text).with_context(|| format!("writing {}", path.display()))?;
        }
        Ok(0)
    }
}

/// A directory of this process's own for the probe's description, removed when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> anyhow::Result<Scratch> {
        let dir = std::env::temp_dir().join(format!("blaze-probe-{}", std::process::id()));
        std::fs::create_dir_all(&dir).with_context(|| format!("making {}", dir.display()))?;
        Ok(Scratch(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The features the crate root `text` names in a `#![feature(...)]`, under a `cfg_attr` or
/// not: one that is off still has to be one ra-jit knows.
fn features(text: &str, edition: &str) -> Vec<String> {
    use syntax::{AstNode as _, ast::HasAttrs as _};
    let edition = edition.parse().unwrap_or(syntax::Edition::CURRENT);
    let file = syntax::SourceFile::parse(text, edition).tree();
    let mut named = Vec::new();
    for attr in file.attrs() {
        let attr = attr.syntax().text().to_string();
        if !attr.starts_with("#!") {
            continue;
        }
        let mut rest = attr.as_str();
        while let Some(at) = rest.find("feature") {
            rest = rest[at + "feature".len()..].trim_start();
            let Some(inside) = rest.strip_prefix('(') else { continue };
            let end = inside.find(')').unwrap_or(inside.len());
            let words = inside[..end].split(',').map(str::trim).filter(|it| !it.is_empty());
            named.extend(words.map(str::to_owned));
            rest = &inside[end..];
        }
    }
    named
}

/// Whether the toolchain has the unstable feature `name`, as far as ra-jit knows: the features
/// of the unstable book rust-analyzer was made with.
fn known_feature(name: &str) -> bool {
    ide_db::generated::lints::FEATURES.iter().any(|it| it.label == name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probes_read() {
        let anyhow = [
            "--cfg=anyhow_build_probe",
            "--edition=2018",
            "--crate-name=anyhow",
            "--crate-type=lib",
            "--cap-lints=allow",
            "--emit=dep-info,metadata",
            "--out-dir",
            "/o/probe",
            "src/nightly.rs",
            "--target",
            "x86_64-unknown-linux-gnu",
            "-Clinker-features=-lld",
        ];
        let probe = Probe::of(&anyhow).unwrap();
        assert_eq!(probe.input, Some("src/nightly.rs"));
        assert_eq!(probe.emit, [("dep-info", None), ("metadata", None)]);
        assert_eq!(
            probe.cfg_flags,
            [
                "--cfg",
                "anyhow_build_probe",
                "--target",
                "x86_64-unknown-linux-gnu",
                "-C",
                "linker-features=-lld"
            ]
        );
        let autocfg = "--crate-name autocfg_0 --crate-type=lib --out-dir /o --emit=llvm-ir -";
        let autocfg: Vec<&str> = autocfg.split(' ').collect();
        let probe = Probe::of(&autocfg).unwrap();
        assert_eq!((probe.input, probe.name().unwrap().as_str()), (Some("-"), "autocfg_0"));
        let rustix = ["--crate-type=rlib", "--emit=metadata", "-o", "/o/f", "-"];
        assert_eq!(Probe::of(&rustix).unwrap().name().unwrap(), "rust_out");
        assert!(Probe::of(&["--crate-type=bin", "--emit=metadata", "-"]).is_err());
        assert!(Probe::of(&["--emit=link", "-"]).is_err());
        assert!(Probe::of(&["-Dwarnings", "--emit=metadata", "-"]).is_err());
        assert!(Probe::of(&["--extern", "a=b", "--emit=metadata", "-"]).is_err());
        assert!(Probe::of(&["a.rs", "b.rs", "--emit=metadata"]).is_err());
    }

    #[test]
    fn features_named() {
        let text = "//! x\n#![cfg_attr(probe, feature(error_generic_member_access))]\n\
                    #![feature(a, b)]\n#![allow(stable_features)]\nfn feature() {}\n";
        assert_eq!(features(text, "2018"), ["error_generic_member_access", "a", "b"]);
        assert!(known_feature("error_generic_member_access"));
        assert!(!known_feature("no_such_feature_at_all"));
    }

    #[test]
    fn probes_are_distinguished_from_artifact_compilations() {
        assert!(is_probe(&["--crate-type=lib", "--emit=dep-info,metadata", "src/nightly.rs"]));
        assert!(is_probe(&["--crate-type", "rlib", "--emit", "llvm-ir", "-"]));
        assert!(is_probe(&["-Dwarnings", "--emit=metadata", "-"]));
        assert!(!is_probe(&[
            "--edition",
            "2021",
            "--crate-type",
            "staticlib",
            "--crate-name",
            "runtime",
            "-C",
            "opt-level=2",
            "-C",
            "panic=abort",
            "-o",
            "/out/libruntime.a",
            "src/runtime.rs",
        ]));
        assert!(!is_probe(&["--crate-type=lib", "--emit=obj", "-o", "/out/foo.o", "src/foo.rs"]));
        assert!(!is_probe(&["--crate-type=lib", "--emit=dep-info,obj", "src/foo.rs"]));
        assert!(!is_probe(&["--crate-type=cdylib", "--emit=metadata", "src/foo.rs"]));
        assert!(!is_probe(&["--crate-type=bin", "--emit=metadata", "-"]));
        assert!(!is_probe(&["--emit=link", "-o", "/out/app", "src/main.rs"]));
        assert!(!is_probe(&["-o", "/out/app", "src/main.rs"]));
        assert!(!is_probe(&["@args.txt"]));
        // A value following `-o` or `--crate-name` is not read as a flag.
        assert!(!is_probe(&["-o", "--emit=metadata", "src/main.rs"]));
    }

    #[test]
    fn non_probe_compilations_produce_staticlib_and_obj() {
        let Some(rustc) = crate::answers::toolchain_rustc_of(OsStr::new("rustc")) else {
            return;
        };
        let dir = std::env::temp_dir().join(format!("ra-jit-as-rustc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("rt.rs");
        std::fs::write(
            &src,
            "#![no_std]\n\
             #[panic_handler]\n\
             fn panic(_: &core::panic::PanicInfo<'_>) -> ! { loop {} }\n\
             #[unsafe(no_mangle)]\n\
             pub extern \"C\" fn rt_add(a: i32, b: i32) -> i32 { a + b }\n",
        )
        .unwrap();

        let archive = dir.join("libruntime.a");
        let args: Vec<OsString> = [
            "--edition",
            "2021",
            "--crate-type",
            "staticlib",
            "--crate-name",
            "runtime",
            "-C",
            "opt-level=2",
            "-C",
            "panic=abort",
            "-C",
            "codegen-units=1",
            "-C",
            "relocation-model=pic",
            "-o",
        ]
        .into_iter()
        .map(OsString::from)
        .chain([archive.as_os_str().to_owned(), src.as_os_str().to_owned()])
        .collect();
        assert_eq!(run_rustc(rustc.as_os_str(), &args).unwrap(), 0);
        let archive_bytes = std::fs::read(&archive).unwrap();
        assert!(archive_bytes.starts_with(b"!<arch>\n"), "not an archive: {}", archive.display());

        let obj = dir.join("rt.o");
        let obj_args: Vec<OsString> = [
            "--edition",
            "2021",
            "--crate-type",
            "lib",
            "--crate-name",
            "rt",
            "--emit=obj",
            "-C",
            "opt-level=2",
            "-o",
        ]
        .into_iter()
        .map(OsString::from)
        .chain([obj.as_os_str().to_owned(), src.as_os_str().to_owned()])
        .collect();
        assert_eq!(run_rustc(rustc.as_os_str(), &obj_args).unwrap(), 0);
        let obj_bytes = std::fs::read(&obj).unwrap();
        assert!(!obj_bytes.is_empty(), "empty object file: {}", obj.display());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
