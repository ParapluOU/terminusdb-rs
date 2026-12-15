use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=TERMINUSDB_VERSION");
    println!("cargo:rerun-if-env-changed=TERMINUSDB_FORCE_REBUILD");
    println!("cargo:rerun-if-env-changed=TERMINUSDB_SOURCE");

    let out_dir = env::var("OUT_DIR").unwrap();
    let binary_path = Path::new(&out_dir).join("terminusdb");
    let force_rebuild = env::var("TERMINUSDB_FORCE_REBUILD").unwrap_or_default() == "1";

    // On Linux the embed also needs the packed swipl home; only treat the cache
    // as complete when both artifacts are present.
    #[cfg(target_os = "linux")]
    let cache_complete = binary_path.exists()
        && Path::new(&out_dir).join("swipl-home.tar.gz").exists();
    #[cfg(not(target_os = "linux"))]
    let cache_complete = binary_path.exists();

    // What this build would make its server out of.
    //
    // Pinned to a ParapluOU/terminusdb fork *tag* cut from that fork's `main`:
    // upstream v12.1.0-rc3 plus our own line of work. We build our fork, not a
    // point beside it — `main` is where our fixes land, and this repo's
    // `[patch.crates-io]` store pin already follows the same ParapluOU store
    // revision that line does.
    //
    // A tag and not a branch, because this build takes minutes of native
    // compilation and the server it produces must be the same one twice.
    // `v12.1.0-rc3-paraplu.2` is the narrower predecessor (upstream rc3 plus
    // the background-load fix alone) and is kept intact, so reverting this
    // default to it is a one-line change.
    //
    // Override with TERMINUSDB_VERSION to track a branch or try a bump.
    let version = env::var("TERMINUSDB_VERSION")
        .unwrap_or_else(|_| "v12.1.0-rc3-paraplu.3".to_string());

    // The cached artifact is only reusable when it came from the same source.
    // Without this the pin above is decorative on any tree that has already
    // built once: `cargo:rerun-if-env-changed` catches a change to the
    // *environment*, not a change to the default in this file, and the skip
    // below returned on the mere presence of a binary. Bumping the pin then
    // rebuilt nothing and embedded the old server without a word — the same
    // silent substitution the tag is there to prevent. An unstamped artifact
    // counts as unknown and is rebuilt, because keeping a server nobody can
    // identify is the fault, not the cost of rebuilding it.
    //
    // A local checkout is stamped with its **revision** and not only its path.
    // A path says nothing about what is at it, so `TERMINUSDB_SOURCE` pointing
    // at a tree that has since moved read as the same source and the cached
    // server was kept — the same silent substitution one directory along.
    let source_stamp = match env::var("TERMINUSDB_SOURCE") {
        Ok(path) => match head_revision(Path::new(&path)) {
            Some(revision) => format!("source:{}@{}", path, revision),
            None => format!("source:{}@unknown", path),
        },
        Err(_) => format!("tag:{}", version),
    };
    let stamp_path = Path::new(&out_dir).join("terminusdb-source.stamp");
    let stamp_matches = fs::read_to_string(&stamp_path)
        .map(|recorded| recorded.trim() == source_stamp)
        .unwrap_or(false);

    // Check if binary already exists and skip build if not forced
    if cache_complete && stamp_matches && !force_rebuild {
        println!(
            "cargo:warning=TerminusDB binary already exists at {}",
            binary_path.display()
        );
        println!("cargo:warning=Skipping build. Set TERMINUSDB_FORCE_REBUILD=1 to force rebuild.");
        return;
    }

    if cache_complete && !stamp_matches && !force_rebuild {
        println!(
            "cargo:warning=Rebuilding TerminusDB: the cached server was not built from {} \
             (stamp {})",
            source_stamp,
            stamp_path.display()
        );
    }

    // Check for cross-compilation - if target differs from host, try to use pre-built binaries
    let target = env::var("TARGET").unwrap_or_default();
    let host = env::var("HOST").unwrap_or_default();
    let manifest_dir = env::var("CARGO_MANIFEST_DIR").unwrap();

    if target != host && !target.is_empty() && !host.is_empty() {
        println!("cargo:warning=Cross-compilation detected: {} -> {}", host, target);

        // Try to use pre-built binary
        let prebuilt_dir = PathBuf::from(&manifest_dir).join("prebuilt").join(&target);
        let prebuilt_binary = prebuilt_dir.join("terminusdb");

        if prebuilt_binary.exists() {
            println!(
                "cargo:warning=Using pre-built TerminusDB binary from {}",
                prebuilt_binary.display()
            );

            // Copy the binary to OUT_DIR
            if let Err(e) = fs::copy(&prebuilt_binary, &binary_path) {
                panic!(
                    "Failed to copy pre-built binary from {} to {}: {}",
                    prebuilt_binary.display(),
                    binary_path.display(),
                    e
                );
            }

            // Set executable permissions
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mut perms = fs::metadata(&binary_path).unwrap().permissions();
                perms.set_mode(0o755);
                fs::set_permissions(&binary_path, perms).unwrap();
            }

            // Copy librust.dylib for macOS targets
            if target.contains("apple-darwin") {
                let prebuilt_dylib = prebuilt_dir.join("librust.dylib");
                if prebuilt_dylib.exists() {
                    let dylib_dest = Path::new(&out_dir).join("librust.dylib");
                    println!("cargo:warning=Copying pre-built librust.dylib...");
                    if let Err(e) = fs::copy(&prebuilt_dylib, &dylib_dest) {
                        panic!("Failed to copy pre-built dylib: {}", e);
                    }
                } else {
                    println!("cargo:warning=Note: librust.dylib not found in pre-built directory");
                }
            }

            println!(
                "cargo:warning=Successfully installed pre-built TerminusDB binary at {}",
                binary_path.display()
            );
            return;
        } else {
            panic!(
                "Cross-compilation requires pre-built binaries.\n\
                 Expected pre-built binary at: {}\n\
                 \n\
                 To create pre-built binaries:\n\
                 1. Build TerminusDB on the target platform ({})\n\
                 2. Copy the 'terminusdb' binary to {}/\n\
                 3. For macOS, also copy 'src/rust/librust.dylib'\n",
                prebuilt_binary.display(),
                target,
                prebuilt_dir.display()
            );
        }
    }

    println!("cargo:warning=Building TerminusDB from source...");

    // Detect platform
    let platform = detect_platform();
    println!("cargo:warning=Detected platform: {:?}", platform);

    // Where the provisioned toolchain and the TerminusDB checkout are kept:
    // the **repository root**, not this crate's own directory.
    //
    // It has to be inside the repository, because the server built out of the
    // checkout is a SWI-Prolog saved state that resolves `librust` against its
    // build tree's absolute path at every startup (see `clone_the_pin`). It
    // cannot be inside *this crate*, which is a member of the workspace:
    // cargo's `workspace.exclude` is not honoured for a package nested under a
    // member's own directory, so the server's `plugins/*` crates — which, unlike
    // its `src/rust`, declare no `[workspace]` of their own — were claimed by
    // our workspace and refused with "current package believes it's in a
    // workspace when it's not". Measured in isolation: excluding a directory
    // beside a member works, excluding one inside a member does not, whatever
    // the path is spelled as. That is what killed the first build ever to take
    // the clone path.
    //
    // `../..` from `crates/bin` unconditionally, because this crate is
    // `publish = false` and so is only ever built from this repository.
    let deps_dir = PathBuf::from(&manifest_dir)
        .parent()
        .and_then(std::path::Path::parent)
        .expect("crates/bin should sit two levels below the repository root")
        .join(".deps");
    fs::create_dir_all(&deps_dir).expect("Failed to create .deps directory");

    // Ensure dependencies are available
    let dep_context = match ensure_dependencies(platform, &deps_dir) {
        Ok(ctx) => ctx,
        Err(e) => panic!("Failed to ensure dependencies: {}", e),
    };

    // Resolve TerminusDB source directory.
    // Priority: TERMINUSDB_SOURCE env > sibling terminusdb submodule > git clone.
    let build_dir = if let Ok(source_path) = env::var("TERMINUSDB_SOURCE") {
        let source_dir = PathBuf::from(&source_path);
        if !source_dir.exists() {
            panic!("TERMINUSDB_SOURCE path does not exist: {}", source_path);
        }
        if !source_dir.join("Makefile").exists() {
            panic!(
                "TERMINUSDB_SOURCE does not appear to be a TerminusDB checkout (no Makefile): {}",
                source_path
            );
        }
        println!("cargo:warning=Building from TERMINUSDB_SOURCE: {}", source_path);
        source_dir
    } else {
        // Check for sibling terminusdb submodule (e.g., modules/terminusdb alongside modules/terminusdb-rs)
        let workspace_root = PathBuf::from(&manifest_dir).join("../..");
        let submodule_candidates = [
            workspace_root.join("../terminusdb"),          // sibling to terminusdb-rs workspace
        ];
        let submodule = submodule_candidates.iter().find_map(|p| {
            p.canonicalize().ok().filter(|c| c.join("Makefile").exists())
        });

        // **The sibling stands in for the pinned tag only when it *is* that
        // tag.** It used to win outright, and silently: a checkout of
        // `modules/terminusdb` at any revision was built in place of the pin
        // while the stamp went on recording `tag:<version>`, so the artifact
        // was misattributed by the very mechanism written to prevent that.
        // Measured rather than reasoned: a server built here reported
        // `12.0.3-dev` at `707231a3` under a stamp reading
        // `tag:v12.1.0-rc3-paraplu.3`, which is six months and one whole
        // distribution away from what every doc said we were testing against —
        // no `distribution`, no `extensions`, no `metal` HTTP engine, and so
        // none of the surfaces the tag exists to carry. Reactor's diff-log
        // feed polled a route that build has never had and was refused as an
        // invalid descriptor seven times a test.
        //
        // So the pin is authoritative and the sibling is only ever an
        // optimisation: where it agrees, building it saves a clone; where it
        // does not, it is **passed over with its revision named** and the tag
        // is cloned. Passed over rather than refused, because refusing would
        // break every tree whose submodule simply has not been moved, and the
        // thing that must not happen is embedding a server nobody asked for —
        // not building at all.
        let at_the_pin = submodule.as_deref().and_then(|dir| {
            let head = head_revision(dir)?;
            let pinned = revision_of(dir, &version)?;
            Some((head.clone(), pinned.clone(), head == pinned))
        });

        match (submodule, at_the_pin) {
            (Some(dir), Some((_, _, true))) => {
                println!(
                    "cargo:warning=Building from local submodule, which is at {}: {}",
                    version,
                    dir.display()
                );
                dir
            }
            (Some(dir), Some((head, pinned, false))) => {
                println!(
                    "cargo:warning=Ignoring the local submodule at {}: it is at {} and the pin \
                     {} is {}. Cloning the pin instead. Check that submodule out at the \
                     tag to build it in place, or set TERMINUSDB_SOURCE to build it \
                     deliberately.",
                    dir.display(),
                    &head[..head.len().min(12)],
                    version,
                    &pinned[..pinned.len().min(12)]
                );
                clone_the_pin(&version, &deps_dir)
            }
            (Some(dir), None) => {
                println!(
                    "cargo:warning=Ignoring the local submodule at {}: it could not be asked \
                     whether it is at {} (no git, or the tag is not fetched there). Cloning \
                     the pin instead.",
                    dir.display(),
                    version
                );
                clone_the_pin(&version, &deps_dir)
            }
            (None, _) => clone_the_pin(&version, &deps_dir),
        }
    };

    // Build TerminusDB with dependency context
    if let Err(e) = build_terminusdb(&build_dir, &dep_context) {
        panic!("Failed to build TerminusDB: {}", e);
    }

    // Copy the binary to OUT_DIR
    let built_binary = build_dir.join("terminusdb");
    if let Err(e) = fs::copy(&built_binary, &binary_path) {
        panic!(
            "Failed to copy binary from {} to {}: {}",
            built_binary.display(),
            binary_path.display(),
            e
        );
    }

    // Set executable permissions on Unix
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&binary_path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&binary_path, perms).unwrap();
    }

    // On macOS, the dev build needs librust.dylib at runtime
    #[cfg(target_os = "macos")]
    {
        let dylib_src = build_dir.join("src/rust/librust.dylib");
        if dylib_src.exists() {
            let dylib_dest = Path::new(&out_dir).join("librust.dylib");
            println!("cargo:warning=Copying librust.dylib for macOS dev build...");
            if let Err(e) = fs::copy(&dylib_src, &dylib_dest) {
                panic!("Failed to copy dylib: {}", e);
            }
        } else {
            panic!("librust.dylib not found at {}", dylib_src.display());
        }
    }

    // On Linux, bundle the relocatable SWI-Prolog home next to the binary so the
    // embedded server runs on a machine with no swipl installed. lib.rs embeds
    // this blob and extracts it at runtime (see extract_swipl_home).
    #[cfg(target_os = "linux")]
    {
        let swipl_root = dep_context
            .swipl_root
            .as_ref()
            .expect("Linux build must provision a relocatable swipl root");
        let home_blob = Path::new(&out_dir).join("swipl-home.tar.gz");
        println!(
            "cargo:warning=Packing SWI-Prolog runtime home from {} ...",
            swipl_root.display()
        );
        if let Err(e) = pack_swipl_home(swipl_root, &home_blob) {
            panic!("Failed to pack SWI-Prolog home: {}", e);
        }
        println!(
            "cargo:warning=Bundled SWI-Prolog home at {}",
            home_blob.display()
        );
    }

    // Nothing is cleaned up. The tree stays wherever it was resolved from,
    // because the saved state we just built loads `librust` out of it by absolute
    // path at every start (see where `build_dir` is chosen). There used to be a
    // `should_cleanup` flag here that deleted a cloned tree; it is gone rather
    // than set to false, so that restoring the deletion has to be a deliberate
    // act rather than flipping a boolean.

    // The coupling above, asserted rather than trusted: if the dylib is not
    // beside the sources the server will look for it at, say so now — with the
    // path and the reason — instead of shipping a binary that dies at startup
    // with a message that names neither.
    let dylib = build_dir.join("src").join("rust").join(if cfg!(target_os = "macos") {
        "librust.dylib"
    } else {
        "librust.so"
    });
    if !dylib.exists() {
        panic!(
            "TerminusDB was built, but {} is missing. The server is a SWI-Prolog saved \
             state and loads that file by this absolute path at every start, so the binary \
             would fail with `librust: cannot open shared object file`. The build tree must \
             survive the build and must not move.",
            dylib.display()
        );
    }

    // Only now, with a server in OUT_DIR, is it true that this artifact came
    // from `source_stamp`. Written last so an interrupted build leaves the
    // artifact unstamped and therefore rebuilt, never misattributed.
    if let Err(e) = fs::write(&stamp_path, &source_stamp) {
        panic!(
            "Failed to record the TerminusDB source stamp at {}: {}",
            stamp_path.display(),
            e
        );
    }

    println!(
        "cargo:warning=Successfully built TerminusDB binary at {}",
        binary_path.display()
    );
}

#[derive(Debug, Clone, Copy)]
enum Platform {
    MacOS,
    Linux,
}

fn detect_platform() -> Platform {
    match env::consts::OS {
        "macos" => Platform::MacOS,
        "linux" => Platform::Linux,
        other => panic!(
            "Unsupported platform: {}. Only macOS and Linux are supported.",
            other
        ),
    }
}

fn check_tool(name: &str) -> bool {
    which::which(name).is_ok()
}

/// Newest modification time among the Rust sources (`*.rs`, `Cargo.toml`) under
/// `dir`, skipping build/dep/VCS dirs. Used to decide whether the committed FFI
/// dylib is stale relative to the source tree (a dylib older than the NIF sources
/// may miss newly added foreign predicates, which breaks the Prolog qsave).
fn newest_rust_src_mtime(dir: &Path) -> Option<std::time::SystemTime> {
    fn walk(dir: &Path, best: &mut Option<std::time::SystemTime>) {
        let rd = match fs::read_dir(dir) {
            Ok(r) => r,
            Err(_) => return,
        };
        for entry in rd.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
            if is_dir {
                if matches!(name.as_ref(), "target" | ".deps" | ".git" | "node_modules") {
                    continue;
                }
                walk(&path, best);
            } else {
                let is_src = path
                    .extension()
                    .and_then(|s| s.to_str())
                    .map(|e| e == "rs")
                    .unwrap_or(false)
                    || name == "Cargo.toml";
                if is_src {
                    if let Ok(mtime) = entry.metadata().and_then(|m| m.modified()) {
                        if best.map(|b| mtime > b).unwrap_or(true) {
                            *best = Some(mtime);
                        }
                    }
                }
            }
        }
    }
    let mut best = None;
    walk(dir, &mut best);
    best
}

/// SWI-Prolog's per-architecture library subdir name (PLARCH), e.g.
/// `x86_64-linux`. Used to locate `lib/swipl/lib/<PLARCH>`.
fn plarch() -> String {
    let arch = match env::var("CARGO_CFG_TARGET_ARCH").ok().as_deref() {
        Some(a) => a.to_string(),
        None => env::consts::ARCH.to_string(),
    };
    format!("{}-linux", arch)
}

struct DependencyContext {
    protoc_path: Option<PathBuf>,
    swipl_path: Option<PathBuf>,
    path_additions: Vec<PathBuf>,
    /// Root of a relocatable SWI-Prolog install (contains `bin/`, `lib/swipl/`).
    /// On Linux this is always populated: we provision our own swipl so that
    /// (a) the terminusdb saved-state is built against a known swipl version and
    /// (b) the exact same runtime home can be bundled into the embedded binary.
    swipl_root: Option<PathBuf>,
    /// Root of a provisioned GMP (contains `include/`, `lib/`) used to make the
    /// TerminusDB Rust build resilient on hosts without libgmp-dev.
    gmp_root: Option<PathBuf>,
    /// Root of a provisioned libclang conda env (contains `lib/libclang.so` and a
    /// co-located `libLLVM.so`) used by `bindgen` (swipl-fli) so the build does not
    /// depend on a system libclang. Build-time only — never bundled.
    libclang_root: Option<PathBuf>,
    /// Where all of the above was provisioned — the repository's `.deps`. Carried
    /// rather than recomputed, so `build-env.sh` cannot be written somewhere
    /// other than beside the toolchain it describes.
    deps_dir: PathBuf,
}

fn ensure_dependencies(platform: Platform, deps_dir: &Path) -> Result<DependencyContext, String> {
    println!("cargo:warning=Verifying and bundling dependencies...");

    // Essential tools that cannot be bundled - must be present
    let essential_tools = vec!["git", "make"];
    let mut missing_essential = Vec::new();

    for tool in &essential_tools {
        if !check_tool(tool) {
            missing_essential.push(*tool);
        }
    }

    if !missing_essential.is_empty() {
        return Err(format!(
            "Missing essential system tools: {}. Please install them manually:\n\
             - macOS: brew install git make\n\
             - Linux: sudo apt-get install git make",
            missing_essential.join(", ")
        ));
    }

    let mut ctx = DependencyContext {
        protoc_path: None,
        swipl_path: None,
        path_additions: Vec::new(),
        swipl_root: None,
        gmp_root: None,
        libclang_root: None,
        deps_dir: deps_dir.to_path_buf(),
    };

    // Handle protoc - try to bundle it
    if check_tool("protoc") {
        println!("cargo:warning=Found system protoc");
        ctx.protoc_path = which::which("protoc").ok();
    } else {
        println!("cargo:warning=protoc not found, attempting to download and bundle...");
        match download_protoc(platform, deps_dir) {
            Ok(path) => {
                println!(
                    "cargo:warning=Successfully bundled protoc at {}",
                    path.display()
                );
                ctx.protoc_path = Some(path.clone());
                if let Some(parent) = path.parent() {
                    ctx.path_additions.push(parent.to_path_buf());
                }
            }
            Err(e) => {
                return Err(format!(
                    "Failed to bundle protoc: {}.\n\
                     Please install manually:\n\
                     - macOS: brew install protobuf\n\
                     - Linux: sudo apt-get install protobuf-compiler",
                    e
                ));
            }
        }
    }

    // Handle SWI-Prolog.
    //
    // On Linux we ALWAYS provision our own relocatable SWI-Prolog rather than
    // trusting whatever is on PATH. This is deliberate: the terminusdb binary is
    // a SWI-Prolog *saved state* whose format is locked to the exact swipl
    // version that produced it. To ship a self-contained embed we must bundle a
    // Prolog home that matches the build swipl byte-for-byte, so the safest path
    // is to build *and* bundle from the same provisioned install. A system swipl
    // (e.g. distro/nix) is also frequently non-relocatable (RPATHs into
    // /nix/store or /usr), which would break the bundled runtime anyway.
    match platform {
        Platform::Linux => {
            let target = env::var("TARGET").unwrap_or_default();
            match provide_relocatable_swipl(&target, deps_dir) {
                Ok(root) => {
                    let swipl_bin = root.join("bin").join("swipl");
                    println!(
                        "cargo:warning=Using relocatable SWI-Prolog at {}",
                        swipl_bin.display()
                    );
                    ctx.swipl_path = Some(swipl_bin.clone());
                    ctx.swipl_root = Some(root.clone());
                    // Put our swipl first on PATH so `make` uses it, not a
                    // system one that might have a different saved-state version.
                    ctx.path_additions.insert(0, root.join("bin"));
                }
                Err(e) => {
                    return Err(format!(
                        "Failed to provision a relocatable SWI-Prolog: {}",
                        e
                    ));
                }
            }
        }
        Platform::MacOS => {
            // macOS keeps using a system swipl (the dev build + librust.dylib
            // mechanism handles relocation there). Self-contained macOS bundling
            // is tracked separately and out of scope for now.
            if check_tool("swipl") {
                println!("cargo:warning=Found system SWI-Prolog");
                ctx.swipl_path = which::which("swipl").ok();
            } else {
                return Err(
                    "SWI-Prolog not found. Please install: brew install swi-prolog".to_string(),
                );
            }
        }
    }

    // Handle GMP library - verify it exists
    match platform {
        Platform::MacOS => {
            if !check_gmp_macos() {
                return Err("GMP library not found. Please install:\n\
                     - macOS: brew install gmp"
                    .to_string());
            }
            println!("cargo:warning=Found GMP library");
        }
        Platform::Linux => {
            let target = env::var("TARGET").unwrap_or_default();

            // m4 is required by `gmp-mpfr-sys` (it builds GMP from source during
            // the TerminusDB Rust build). Provision it if the host lacks it.
            if check_tool("m4") {
                println!("cargo:warning=Found system m4");
            } else if let Some(root) = provide_conda_tool(&M4_TOOL, &target, deps_dir) {
                ctx.path_additions.insert(0, root.join("bin"));
            } else {
                println!(
                    "cargo:warning=m4 not found and no prebuilt available; the TerminusDB Rust \
                     build may fail (install m4)."
                );
            }

            // GMP: prefer system dev headers; otherwise provision a prebuilt so
            // C builds that link libgmp can find it. (Our swipl already bundles
            // the GMP *runtime* it needs; this covers build-time headers/libs.)
            if check_gmp_linux() {
                println!("cargo:warning=Found system GMP library");
            } else if let Some(root) = provide_conda_tool(&GMP_TOOL, &target, deps_dir) {
                ctx.gmp_root = Some(root);
            } else {
                println!(
                    "cargo:warning=System GMP not found and no prebuilt available; relying on the \
                     bundled SWI-Prolog runtime (install libgmp-dev if a source build needs it)."
                );
            }

            // libclang: bindgen (swipl-fli, in the TerminusDB Rust build) needs a
            // libclang.so with a co-located libLLVM. Prefer an explicit
            // LIBCLANG_PATH; otherwise provision a conda-forge libclang env so the
            // build is self-contained (many split system installs put libclang and
            // libLLVM in different dirs, which breaks bindgen's dlopen).
            if env::var_os("LIBCLANG_PATH").is_some() {
                println!("cargo:warning=Using libclang from LIBCLANG_PATH");
            } else if let Some(root) = provide_libclang(&target, deps_dir) {
                println!("cargo:warning=Provisioned libclang at {}", root.display());
                ctx.libclang_root = Some(root);
            } else {
                println!(
                    "cargo:warning=Could not provision libclang; bindgen (swipl-fli) may fail \
                     (install libclang / set LIBCLANG_PATH)."
                );
            }
        }
    }

    println!("cargo:warning=All dependencies verified and ready");
    Ok(ctx)
}

/// Provision a build-time-only `libclang` via micromamba/conda-forge (returns the
/// env root whose `lib/` holds `libclang.so` + a co-located `libLLVM.so`). Cached
/// under `.deps/libclang-env/<target>`. Returns `None` (not fatal) on any failure;
/// the caller warns and lets the build try a system libclang.
fn provide_libclang(target: &str, deps_dir: &Path) -> Option<PathBuf> {
    let env_root = deps_dir.join("libclang-env").join(target);
    // A usable env needs BOTH libclang.so AND clang's builtin resource headers
    // (lib/clang/<v>/include/stddef.h) — the bare `libclang` package omits the
    // latter, which bindgen requires (`'stddef.h' file not found`).
    let has_libclang = |root: &Path| -> bool {
        let lib = root.join("lib");
        let so = fs::read_dir(&lib)
            .map(|rd| {
                rd.flatten().any(|e| {
                    e.file_name()
                        .to_str()
                        .map(|n| n.starts_with("libclang.so"))
                        .unwrap_or(false)
                })
            })
            .unwrap_or(false);
        let headers = fs::read_dir(lib.join("clang"))
            .map(|rd| rd.flatten().any(|e| e.path().join("include").join("stddef.h").exists()))
            .unwrap_or(false);
        so && headers
    };
    // Cache hit.
    if has_libclang(&env_root) {
        println!("cargo:warning=Reusing cached libclang env at {}", env_root.display());
        return Some(env_root);
    }
    // Only conda-forge linux-64/aarch64 are wired here (same as swipl).
    if !(target.contains("linux") && (target.starts_with("x86_64") || target.starts_with("aarch64")))
    {
        return None;
    }
    let mm = ensure_micromamba(deps_dir).ok()?;
    let root_prefix = deps_dir.join("mamba-root");
    let _ = fs::create_dir_all(&root_prefix);
    let _ = fs::remove_dir_all(&env_root);
    println!("cargo:warning=Solving libclang environment with micromamba (downloads libclang + libLLVM)...");
    let status = Command::new(&mm)
        .args([
            "create",
            "-y",
            "-p",
            &env_root.display().to_string(),
            "-c",
            "conda-forge",
            // `clang` pulls libclang.so + libLLVM + the clang resource headers
            // (lib/clang/<v>/include/stddef.h) bindgen needs; `libclang` alone
            // ships only the shared libs.
            "clang",
            "libclang",
        ])
        .env("MAMBA_ROOT_PREFIX", &root_prefix)
        .env("CONDA_PKGS_DIRS", root_prefix.join("pkgs"))
        .env_remove("CONDARC")
        .status()
        .ok()?;
    if status.success() && has_libclang(&env_root) {
        Some(env_root)
    } else {
        println!("cargo:warning=micromamba libclang env creation failed (status {status})");
        None
    }
}

fn check_gmp_macos() -> bool {
    // Check if gmp is installed via homebrew
    Command::new("brew")
        .args(["list", "gmp"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
        || Path::new("/opt/homebrew/opt/gmp").exists()
        || Path::new("/usr/local/opt/gmp").exists()
}

fn check_gmp_linux() -> bool {
    // Check if libgmp-dev is installed
    Path::new("/usr/include/gmp.h").exists()
        || Path::new("/usr/local/include/gmp.h").exists()
        || Path::new("/usr/include/x86_64-linux-gnu/gmp.h").exists()
}

fn download_protoc(platform: Platform, deps_dir: &Path) -> Result<PathBuf, String> {
    let protoc_dir = deps_dir.join("protoc");
    let bin_dir = protoc_dir.join("bin");
    let protoc_path = bin_dir.join("protoc");

    // Check if already downloaded
    if protoc_path.exists() {
        println!("cargo:warning=protoc already bundled");
        return Ok(protoc_path);
    }

    fs::create_dir_all(&protoc_dir).map_err(|e| format!("Failed to create protoc dir: {}", e))?;

    let (url, archive_name) = match platform {
        Platform::MacOS => {
            let arch = env::consts::ARCH;
            let arch_suffix = match arch {
                "aarch64" => "aarch_64",
                "x86_64" => "x86_64",
                _ => return Err(format!("Unsupported macOS architecture: {}", arch)),
            };
            (
                format!("https://github.com/protocolbuffers/protobuf/releases/download/v25.1/protoc-25.1-osx-{}.zip", arch_suffix),
                "protoc.zip"
            )
        }
        Platform::Linux => {
            let arch = env::consts::ARCH;
            let arch_suffix = match arch {
                "aarch64" => "aarch_64",
                "x86_64" => "x86_64",
                _ => return Err(format!("Unsupported Linux architecture: {}", arch)),
            };
            (
                format!("https://github.com/protocolbuffers/protobuf/releases/download/v25.1/protoc-25.1-linux-{}.zip", arch_suffix),
                "protoc.zip"
            )
        }
    };

    let archive_path = protoc_dir.join(archive_name);

    println!("cargo:warning=Downloading protoc from {}", url);

    // Download using curl
    let download_status = Command::new("curl")
        .args(["-L", "-o", archive_path.to_str().unwrap(), &url])
        .status()
        .map_err(|e| format!("Failed to run curl: {}", e))?;

    if !download_status.success() {
        return Err("Failed to download protoc".to_string());
    }

    // Extract the zip in-process (no external `unzip` binary required).
    extract_zip(&archive_path, &protoc_dir)?;

    // Set executable permission
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&protoc_path)
            .map_err(|e| format!("Failed to get protoc permissions: {}", e))?
            .permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&protoc_path, perms)
            .map_err(|e| format!("Failed to set protoc permissions: {}", e))?;
    }

    // Clean up archive
    let _ = fs::remove_file(&archive_path);

    Ok(protoc_path)
}

/// Extract a zip archive into `dest`, preserving unix permissions. Pure-Rust
/// (via the `zip` crate) so no external `unzip` is needed on the build machine.
fn extract_zip(archive: &Path, dest: &Path) -> Result<(), String> {
    let file = fs::File::open(archive).map_err(|e| format!("open {}: {}", archive.display(), e))?;
    let mut zip = zip::ZipArchive::new(file).map_err(|e| format!("read zip: {}", e))?;
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i).map_err(|e| e.to_string())?;
        let out_path = match entry.enclosed_name() {
            Some(p) => dest.join(p),
            None => continue,
        };
        if entry.is_dir() {
            fs::create_dir_all(&out_path).map_err(|e| e.to_string())?;
            continue;
        }
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let mut out = fs::File::create(&out_path)
            .map_err(|e| format!("create {}: {}", out_path.display(), e))?;
        std::io::copy(&mut entry, &mut out).map_err(|e| e.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Some(mode) = entry.unix_mode() {
                let _ = fs::set_permissions(&out_path, fs::Permissions::from_mode(mode));
            }
        }
    }
    Ok(())
}

/// SWI-Prolog version we standardise on for Linux. The saved-state format is
/// version-locked, so the build swipl and the bundled runtime must match exactly
/// — which is why we build *and* bundle from the same provisioned env.
const SWIPL_VERSION: &str = "10.0.0";

/// Extra conda packages to co-install with swi-prolog so the tree is genuinely
/// self-contained. `libxcrypt` is critical: the conda swi-prolog's `crypt.so`
/// needs `libcrypt.so.2`, but the package omits that dependency (and Debian ships
/// `libcrypt.so.1`, not `.2`), so without this the `qsave` bootstrap — and hence
/// the whole build — fails when it autoloads `library(crypt)`.
const SWIPL_ENV_PACKAGES: &[&str] = &["libxcrypt"];

/// Provide a *relocatable*, self-contained SWI-Prolog install for Linux and
/// return its root directory (a conda-style prefix with `bin/`, `lib/swipl/`,
/// and every shared library its foreign extensions need in `lib/`).
///
/// We use micromamba to solve and materialise the *full* dependency closure into
/// one relocatable prefix. This is the only reliable way to get a swipl whose
/// foreign extensions (archive, crypt, ssl, ...) all load on a bare box — the
/// swi-prolog conda package alone pulls dozens of sibling libraries
/// (libarchive → zstd/lz4/xml2/krb5/..., libxcrypt, ...) that are impractical to
/// hand-resolve. Order:
///   1. Cached prefix under `.deps/swipl-env/<target>` (build cache).
///   2. `micromamba create` the closure (needs network — cargo does too).
///   3. Compile SWI-Prolog from source (arches micromamba/conda-forge lack, e.g.
///      currently non-x86_64 Linux); post-processed by `bundle_aux_libs`.
fn provide_relocatable_swipl(target: &str, deps_dir: &Path) -> Result<PathBuf, String> {
    let env_root = deps_dir.join("swipl-env").join(target);
    let swipl_bin = env_root.join("bin").join("swipl");

    // (1) Cache hit.
    if swipl_bin.exists() {
        println!("cargo:warning=Reusing cached SWI-Prolog env at {}", env_root.display());
        return Ok(env_root);
    }

    // (2) micromamba full-closure env (conda-forge publishes swi-prolog only for
    // linux-64 today; other arches fall through to the source build).
    if target.starts_with("x86_64") && target.contains("linux") {
        match create_swipl_env(target, deps_dir, &env_root) {
            Ok(()) => {
                trim_swipl_env(&env_root);
                finalize_swipl_install(&env_root, false)?;
                return Ok(env_root);
            }
            Err(e) => {
                println!("cargo:warning=micromamba env creation failed ({e}); falling back to source build");
            }
        }
    } else {
        println!("cargo:warning=No conda swi-prolog for target {target}; building from source");
    }

    // (3) Build from source (self-contained via bundle_aux_libs).
    let src_root = deps_dir.join("swi-prolog").join(target);
    build_swipl_from_source(&src_root, deps_dir)?;
    finalize_swipl_install(&src_root, true)?;
    Ok(src_root)
}

/// Ensure a `micromamba` binary exists under `.deps/micromamba` and return it.
/// Downloads the static, dependency-free release binary if missing.
fn ensure_micromamba(deps_dir: &Path) -> Result<PathBuf, String> {
    let mm_dir = deps_dir.join("micromamba");
    let mm = mm_dir.join("micromamba");
    if mm.exists() {
        return Ok(mm);
    }
    fs::create_dir_all(&mm_dir).map_err(|e| e.to_string())?;
    // Raw static binary (no archive) from the official releases.
    let arch = match env::var("CARGO_CFG_TARGET_ARCH").ok().as_deref() {
        Some("aarch64") => "linux-aarch64",
        _ => "linux-64",
    };
    let url = format!(
        "https://github.com/mamba-org/micromamba-releases/releases/latest/download/micromamba-{arch}"
    );
    download_file(&url, &mm)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&mm).map_err(|e| e.to_string())?.permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&mm, perms).map_err(|e| e.to_string())?;
    }
    Ok(mm)
}

/// Create a swi-prolog conda env (full dependency closure) at `env_root`.
fn create_swipl_env(_target: &str, deps_dir: &Path, env_root: &Path) -> Result<(), String> {
    let mm = ensure_micromamba(deps_dir)?;
    let root_prefix = deps_dir.join("mamba-root");
    let _ = fs::create_dir_all(&root_prefix);
    // A partial prefix from a failed run would look like a cache hit; clear it.
    let _ = fs::remove_dir_all(env_root);

    let mut args: Vec<String> = vec![
        "create".into(),
        "-y".into(),
        "-p".into(),
        env_root.display().to_string(),
        "-c".into(),
        "conda-forge".into(),
        format!("swi-prolog={SWIPL_VERSION}"),
    ];
    args.extend(SWIPL_ENV_PACKAGES.iter().map(|s| s.to_string()));

    println!("cargo:warning=Solving SWI-Prolog environment with micromamba (this downloads its dependency closure)...");
    let status = Command::new(&mm)
        .args(&args)
        .env("MAMBA_ROOT_PREFIX", &root_prefix)
        // Non-interactive / no user config interference.
        .env("CONDA_PKGS_DIRS", root_prefix.join("pkgs"))
        .env_remove("CONDARC")
        .status()
        .map_err(|e| format!("run micromamba: {e}"))?;
    if !status.success() {
        return Err(format!("micromamba create failed with status {status}"));
    }
    if !env_root.join("bin").join("swipl").exists() {
        return Err("micromamba env has no bin/swipl".into());
    }
    Ok(())
}

/// Remove build-time-only bloat from the conda env before we pack it (headers,
/// static libs, docs, man/info pages, pkg-config, conda metadata). Keeps every
/// runtime shared object and the Prolog home intact.
fn trim_swipl_env(env_root: &Path) {
    for rel in [
        "include",
        "share/doc",
        "share/man",
        "share/info",
        "lib/pkgconfig",
        "conda-meta",
    ] {
        let _ = fs::remove_dir_all(env_root.join(rel));
    }
    // Static archives are never needed at runtime.
    if let Ok(entries) = fs::read_dir(env_root.join("lib")) {
        for e in entries.flatten() {
            let p = e.path();
            if p.extension().and_then(|s| s.to_str()) == Some("a") {
                let _ = fs::remove_file(p);
            }
        }
    }
}

/// Post-process a swipl tree: sanity-check + make executables runnable. When
/// `bundle_libs` is set (source builds), also copy in the shared libs it needs.
fn finalize_swipl_install(install_root: &Path, bundle_libs: bool) -> Result<(), String> {
    let swipl_bin = install_root.join("bin").join("swipl");
    if !swipl_bin.exists() {
        return Err(format!(
            "swipl binary missing after install at {}",
            swipl_bin.display()
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for exe in ["bin/swipl", "bin/swipl-ld"] {
            let p = install_root.join(exe);
            if p.exists() {
                if let Ok(md) = fs::metadata(&p) {
                    let mut perms = md.permissions();
                    perms.set_mode(0o755);
                    let _ = fs::set_permissions(&p, perms);
                }
            }
        }
    }
    if bundle_libs {
        bundle_aux_libs(install_root);
    }
    Ok(())
}

/// A conda-forge build tool we can provision on demand for resiliency (so the
/// TerminusDB Rust build works even where the host lacks these). Currently only
/// linux-64 prebuilts are wired up; other arches rely on the host having them.
struct CondaTool {
    /// Package name (also the `.deps/<name>` and `vendor/<name>` subdir).
    name: &'static str,
    /// conda-forge `linux-64/<file>` filename.
    file: &'static str,
    /// md5 of that file (integrity check for downloads).
    md5: &'static str,
    /// A relative path that must exist after extraction (cache/sanity probe).
    probe: &'static str,
}

const M4_TOOL: CondaTool = CondaTool {
    name: "m4",
    file: "m4-1.4.21-hb03c661_0.conda",
    md5: "2c0696bb8251b054469ef84cc8953294",
    probe: "bin/m4",
};

const GMP_TOOL: CondaTool = CondaTool {
    name: "gmp",
    file: "gmp-6.3.0-h59595ed_0.conda",
    md5: "0e33ef437202db431aa5a928248cf2e8",
    probe: "include/gmp.h",
};

/// Provision a conda build tool into `.deps/<name>/<target>` and return its
/// root. Order mirrors swipl: cache → vendored `.conda` → download from
/// conda-forge. Returns `None` (not an error) for arches without a prebuilt so
/// callers can fall back to the host's own copy.
fn provide_conda_tool(tool: &CondaTool, target: &str, deps_dir: &Path) -> Option<PathBuf> {
    let root = deps_dir.join(tool.name).join(target);

    // (1) Cache.
    if root.join(tool.probe).exists() {
        return Some(root);
    }

    // Only linux-64 prebuilts are published/wired up here.
    if !(target.starts_with("x86_64") && target.contains("linux")) {
        return None;
    }

    // (2) Vendored (optional — these are small enough to vendor if desired).
    let manifest_dir = env::var("CARGO_MANIFEST_DIR").ok()?;
    let vendored = PathBuf::from(&manifest_dir)
        .join("vendor")
        .join(tool.name)
        .join(target)
        .join(tool.file);
    let archive = if vendored.exists() {
        vendored
    } else {
        // (3) Download from conda-forge.
        let url = format!(
            "https://conda.anaconda.org/conda-forge/linux-64/{}",
            tool.file
        );
        let dl = deps_dir.join(tool.name).join(tool.file);
        if let Err(e) = download_file(&url, &dl) {
            println!("cargo:warning=Could not download {} ({}); relying on host copy", tool.name, e);
            return None;
        }
        if verify_md5(&dl, tool.md5).is_err() {
            println!("cargo:warning={} checksum mismatch; relying on host copy", tool.name);
            return None;
        }
        dl
    };

    if let Err(e) = extract_conda_package(&archive, &root) {
        println!("cargo:warning=Failed to extract {} ({}); relying on host copy", tool.name, e);
        return None;
    }
    if !root.join(tool.probe).exists() {
        return None;
    }
    #[cfg(unix)]
    if tool.probe.starts_with("bin/") {
        use std::os::unix::fs::PermissionsExt;
        let bin = root.join(tool.probe);
        if let Ok(md) = fs::metadata(&bin) {
            let mut perms = md.permissions();
            perms.set_mode(0o755);
            let _ = fs::set_permissions(&bin, perms);
        }
    }
    println!("cargo:warning=Provisioned {} at {}", tool.name, root.display());
    Some(root)
}

/// Extract a conda `.conda` package (a zip containing `pkg-*.tar.zst`) into
/// `dest`. The package payload has a standard `bin/ lib/ share/` prefix layout.
fn extract_conda_package(conda: &Path, dest: &Path) -> Result<(), String> {
    let file = fs::File::open(conda).map_err(|e| e.to_string())?;
    let mut zip = zip::ZipArchive::new(file).map_err(|e| format!("open zip: {}", e))?;

    // Locate the payload entry `pkg-*.tar.zst`.
    let pkg_name = (0..zip.len())
        .filter_map(|i| zip.by_index(i).ok().map(|f| f.name().to_string()))
        .find(|n| n.starts_with("pkg-") && n.ends_with(".tar.zst"))
        .ok_or_else(|| "no pkg-*.tar.zst entry in .conda package".to_string())?;

    let entry = zip.by_name(&pkg_name).map_err(|e| e.to_string())?;
    // Decode zstd → tar, then unpack (pure-Rust ruzstd decoder).
    let decoder =
        ruzstd::StreamingDecoder::new(entry).map_err(|e| format!("zstd decoder: {}", e))?;
    let mut archive = tar::Archive::new(decoder);
    archive.set_preserve_permissions(true);
    fs::create_dir_all(dest).map_err(|e| e.to_string())?;
    archive
        .unpack(dest)
        .map_err(|e| format!("untar payload: {}", e))?;
    Ok(())
}

/// Copy the non-glibc shared libraries swipl links against into the bundle's
/// `lib/` so the tree runs even where those system libs are absent. glibc itself
/// (libc/libm/libpthread/libdl/ld-linux) is intentionally left to the host.
fn bundle_aux_libs(install_root: &Path) {
    let swipl_bin = install_root.join("bin").join("swipl");
    let dest_lib = install_root.join("lib");
    if fs::create_dir_all(&dest_lib).is_err() {
        return;
    }

    // Libraries we want to travel with the bundle (matched as substrings).
    const WANTED: &[&str] = &[
        "libgmp", "libtinfo", "libncurses", "libncursesw", "libz.", "libzstd",
        "libedit", "libreadline", "libssl", "libcrypto", "libffi", "libpcre",
        "libpcre2", "libgomp", "libunwind", "libtcmalloc",
    ];

    let output = match Command::new("ldd").arg(&swipl_bin).output() {
        Ok(o) if o.status.success() => o,
        _ => return,
    };
    let text = String::from_utf8_lossy(&output.stdout);
    for line in text.lines() {
        // Format: "libgmp.so.10 => /usr/lib/.../libgmp.so.10 (0x...)"
        let path = match line.split("=>").nth(1) {
            Some(rest) => rest.trim().split_whitespace().next().unwrap_or("").to_string(),
            None => continue,
        };
        if path.is_empty() || !Path::new(&path).exists() {
            continue;
        }
        let fname = Path::new(&path)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        if !WANTED.iter().any(|w| fname.starts_with(w)) {
            continue;
        }
        let target = dest_lib.join(fname);
        if target.exists() {
            continue;
        }
        // Resolve symlinks so we copy the real object.
        let real = fs::canonicalize(&path).unwrap_or_else(|_| PathBuf::from(&path));
        if fs::copy(&real, &target).is_ok() {
            println!("cargo:warning=Bundled runtime lib {}", fname);
        }
    }
}

/// Best-effort source build of SWI-Prolog as the final fallback (arches with no
/// prebuilt). Requires a C toolchain + cmake; errors clearly if they are absent.
fn build_swipl_from_source(install_root: &Path, deps_dir: &Path) -> Result<(), String> {
    for tool in ["cmake", "cc"] {
        if !check_tool(tool) && !(tool == "cc" && (check_tool("gcc") || check_tool("clang"))) {
            return Err(format!(
                "Building SWI-Prolog from source needs `{}` but it was not found. \
                 Install a C toolchain + cmake (this path is only used on arches \
                 where conda-forge has no swi-prolog build, e.g. non-x86_64 Linux).",
                tool
            ));
        }
    }

    let src_dir = deps_dir.join("swipl-src");
    if !src_dir.join("CMakeLists.txt").exists() {
        let url = format!(
            "https://www.swi-prolog.org/download/stable/src/swipl-{}.tar.gz",
            SWIPL_VERSION
        );
        let tarball = deps_dir.join(format!("swipl-{}.tar.gz", SWIPL_VERSION));
        download_file(&url, &tarball)
            .map_err(|e| format!("failed to download swipl source: {}", e))?;
        let _ = fs::remove_dir_all(&src_dir);
        fs::create_dir_all(&src_dir).map_err(|e| e.to_string())?;
        let status = Command::new("tar")
            .args(["xzf", tarball.to_str().unwrap(), "--strip-components=1", "-C"])
            .arg(&src_dir)
            .status()
            .map_err(|e| format!("tar: {}", e))?;
        if !status.success() {
            return Err("failed to unpack swipl source tarball".to_string());
        }
    }

    let build_dir = src_dir.join("build");
    fs::create_dir_all(&build_dir).map_err(|e| e.to_string())?;
    let cmake_configure = Command::new("cmake")
        .current_dir(&build_dir)
        .args([
            "-DCMAKE_BUILD_TYPE=Release",
            "-DSWIPL_PACKAGES_JAVA=OFF",
            "-DSWIPL_PACKAGES_X=OFF",
        ])
        .arg(format!("-DCMAKE_INSTALL_PREFIX={}", install_root.display()))
        .arg("..")
        .status()
        .map_err(|e| format!("cmake configure: {}", e))?;
    if !cmake_configure.success() {
        return Err("cmake configure failed".to_string());
    }
    let build = Command::new("cmake")
        .current_dir(&build_dir)
        .args(["--build", ".", "--target", "install", "-j"])
        .status()
        .map_err(|e| format!("cmake build: {}", e))?;
    if !build.success() {
        return Err("cmake build/install failed".to_string());
    }
    Ok(())
}

/// Download `url` to `dest` using curl (already a hard dependency of this build).
fn download_file(url: &str, dest: &Path) -> Result<(), String> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let status = Command::new("curl")
        .args(["-fL", "--retry", "3", "-o", dest.to_str().unwrap(), url])
        .status()
        .map_err(|e| format!("curl: {}", e))?;
    if !status.success() {
        return Err(format!("curl failed for {}", url));
    }
    Ok(())
}

/// Verify a file's md5 matches `expected` (best-effort: skips if no md5 tool).
fn verify_md5(path: &Path, expected: &str) -> Result<(), String> {
    let out = Command::new("md5sum").arg(path).output();
    let digest = match out {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout)
            .split_whitespace()
            .next()
            .unwrap_or("")
            .to_string(),
        _ => {
            // Fall back to `md5` (BSD/macOS) or skip verification.
            match Command::new("md5").args(["-q"]).arg(path).output() {
                Ok(o) if o.status.success() => {
                    String::from_utf8_lossy(&o.stdout).trim().to_string()
                }
                _ => {
                    println!("cargo:warning=No md5 tool available; skipping checksum verification");
                    return Ok(());
                }
            }
        }
    };
    if digest != expected {
        return Err(format!(
            "checksum mismatch for {}: expected {}, got {}",
            path.display(),
            expected,
            digest
        ));
    }
    Ok(())
}

/// Pack a relocatable swipl root into `out_file` as a `.tar.gz` blob that
/// `lib.rs` embeds and extracts at runtime (pure-Rust gzip via flate2).
fn pack_swipl_home(swipl_root: &Path, out_file: &Path) -> Result<(), String> {
    let file =
        fs::File::create(out_file).map_err(|e| format!("create {}: {}", out_file.display(), e))?;
    let encoder = flate2::write::GzEncoder::new(file, flate2::Compression::new(6));
    let mut builder = tar::Builder::new(encoder);
    builder.follow_symlinks(false);
    builder
        .append_dir_all(".", swipl_root)
        .map_err(|e| format!("tar append {}: {}", swipl_root.display(), e))?;
    let encoder = builder
        .into_inner()
        .map_err(|e| format!("tar finish: {}", e))?;
    encoder.finish().map_err(|e| format!("gzip finish: {}", e))?;
    Ok(())
}

/// What `git rev-parse HEAD` says a checkout is at, if it can be asked.
///
/// `None` rather than a panic for every reason it can fail — no git on the
/// PATH, not a repository, a repository with no commits — because this is used
/// to decide whether a *convenience* applies, and the fallback is correct.
fn head_revision(dir: &Path) -> Option<String> {
    revision_of(dir, "HEAD")
}

/// Resolve `rev` to a commit hash within `dir`, if that repository knows it.
///
/// `^{commit}` so an annotated tag resolves to the commit it points at rather
/// than to the tag object, which is what makes a tag comparable with `HEAD`.
fn revision_of(dir: &Path, rev: &str) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .arg("rev-parse")
        .arg(format!("{}^{{commit}}", rev))
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let revision = String::from_utf8(output.stdout).ok()?.trim().to_string();
    (!revision.is_empty()).then_some(revision)
}

/// Clone the pinned tag into `.deps/terminusdb-src` and answer with where it is.
///
/// Every fix of ours has to be in that tag. The clone is updated with
/// `git fetch --depth=1 origin <version>` and `git checkout FETCH_HEAD`, so
/// whatever is checked out in the existing `.deps` tree is discarded without a
/// word. A fix that lives only on a branch in that directory is silently
/// dropped the next time this runs, and the build then embeds a server without
/// it. Fixes go on the fork's `main` and into a new tag here.
///
/// The clone is kept, and kept HERE rather than in the temp directory, because
/// the server we build out of it keeps a reference to it. The binary is a
/// SWI-Prolog saved state, and it resolves
/// `load_foreign_library(foreign(librust))` against its build tree's
/// **absolute path** at every startup. A tree that is gone — deleted after the
/// build, or evicted because the temp directory was a tmpfs — leaves a binary
/// that compiles, embeds and ships perfectly and then dies on every start with
///
///     librust: cannot open shared object file: No such file or directory
///
/// which says nothing about where it came from. It used to be cloned to
/// `env::temp_dir()/terminusdb-build` and deleted on the way out, so the
/// self-provisioning path — the one a consumer gets with no environment
/// variables set — reliably produced a server that could not start, and
/// `TERMINUSDB_SOURCE` "fixed" it only by making the tree persist. Which
/// checkout is built is this crate's business and nobody else's, so it keeps
/// one.
fn clone_the_pin(version: &str, deps_dir: &Path) -> PathBuf {
    println!("cargo:warning=Building TerminusDB version: {}", version);
    let source_dir = deps_dir.join("terminusdb-src");
    println!(
        "cargo:warning=Cloning TerminusDB to: {}",
        source_dir.display()
    );
    if let Err(e) = clone_terminusdb(version, &source_dir) {
        panic!("Failed to clone TerminusDB: {}", e);
    }
    source_dir
}

fn clone_terminusdb(version: &str, dest: &Path) -> Result<(), String> {
    // If destination already exists, try to update it instead of cloning fresh
    if dest.exists() {
        let git_dir = dest.join(".git");
        if git_dir.exists() {
            println!("cargo:warning=TerminusDB directory already exists, updating...");

            // Fetch the latest
            let fetch_status = Command::new("git")
                .args(["fetch", "--depth=1", "origin", version])
                .current_dir(dest)
                .status()
                .map_err(|e| format!("Failed to run git fetch: {}", e))?;

            if fetch_status.success() {
                // Checkout the version
                let checkout_status = Command::new("git")
                    .args(["checkout", "FETCH_HEAD"])
                    .current_dir(dest)
                    .status()
                    .map_err(|e| format!("Failed to run git checkout: {}", e))?;

                if checkout_status.success() {
                    println!("cargo:warning=Successfully updated TerminusDB");
                    return Ok(());
                }
            }

            // If fetch/checkout failed, try to remove and re-clone
            println!("cargo:warning=Git update failed, attempting fresh clone...");
        }

        // Remove existing directory
        if let Err(e) = fs::remove_dir_all(dest) {
            return Err(format!(
                "Failed to remove existing directory at {}: {}. \
                 Please manually delete it and retry.",
                dest.display(),
                e
            ));
        }
    }

    println!("cargo:warning=Cloning TerminusDB repository...");

    let status = Command::new("git")
        .args([
            "clone",
            "--depth=1",
            "--branch",
            version,
            "https://github.com/ParapluOU/terminusdb.git",
            dest.to_str().unwrap(),
        ])
        .status()
        .map_err(|e| format!("Failed to run git: {}", e))?;

    if !status.success() {
        return Err(format!("git clone failed with status: {}", status));
    }

    println!("cargo:warning=Successfully cloned TerminusDB");
    Ok(())
}

/// Locate a system CA certificate bundle for OpenSSL/swipl HTTPS. Checks the
/// usual env vars first, then well-known distro paths. Returns `None` if none
/// found (the build then relies on whatever swipl defaults to).
fn find_ca_bundle() -> Option<PathBuf> {
    for var in ["SSL_CERT_FILE", "NIX_SSL_CERT_FILE", "CURL_CA_BUNDLE"] {
        if let Ok(p) = env::var(var) {
            let path = PathBuf::from(p);
            if path.exists() {
                return Some(path);
            }
        }
    }
    const CANDIDATES: &[&str] = &[
        "/etc/ssl/certs/ca-certificates.crt", // Debian/Ubuntu, Alpine
        "/etc/pki/tls/certs/ca-bundle.crt",   // Fedora/RHEL
        "/etc/ssl/cert.pem",                  // macOS/BSD
        "/etc/ssl/ca-bundle.pem",             // openSUSE
    ];
    CANDIDATES
        .iter()
        .map(PathBuf::from)
        .find(|p| p.exists())
}

/// Write a small SWI-Prolog module that forces every `http_open/3` to trust the
/// given CA bundle, working around broken `system(root_certificates)` in
/// relocatable/conda swipl builds. Returns the path to preload with `swipl -l`.
fn write_swipl_certfix(swipl_root: &Path, ca_bundle: &Path) -> Result<PathBuf, String> {
    let path = swipl_root.join("certfix.pl");
    // Prolog atoms use single quotes; CA paths are plain filesystem paths.
    let contents = format!(
        ":- module(certfix, []).\n\
         :- multifile http:open_options/2.\n\
         http:open_options(_, [cacerts([file('{}')])]).\n",
        ca_bundle.display()
    );
    fs::write(&path, contents).map_err(|e| format!("write {}: {}", path.display(), e))?;
    Ok(path)
}

/// POSIX single-quote a string for safe emission into a sourceable `.sh` file.
fn shell_squote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for c in s.chars() {
        if c == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(c);
        }
    }
    out.push('\'');
    out
}

fn build_terminusdb(repo_path: &Path, ctx: &DependencyContext) -> Result<(), String> {
    println!("cargo:warning=Installing SWI-Prolog pack dependencies...");

    // Build PATH with bundled dependencies
    let mut path_dirs: Vec<PathBuf> = ctx.path_additions.clone();

    // Add existing PATH
    if let Ok(existing_path) = env::var("PATH") {
        for dir in env::split_paths(&existing_path) {
            path_dirs.push(dir);
        }
    }

    let new_path =
        env::join_paths(&path_dirs).map_err(|e| format!("Failed to build PATH: {}", e))?;

    // When we provisioned our own relocatable swipl (Linux), point the build at
    // its home + bundled shared libs so `make` uses exactly the swipl we will
    // also bundle into the embed.
    // Assemble shared-library search dirs from the provisioned swipl and gmp.
    let mut ld_dirs: Vec<PathBuf> = Vec::new();
    let swipl_home = ctx.swipl_root.as_ref().map(|root| {
        let home = root.join("lib").join("swipl");
        ld_dirs.push(root.join("lib"));
        let arch_lib = home.join("lib").join(plarch());
        if arch_lib.exists() {
            ld_dirs.push(arch_lib);
        }
        home
    });
    if let Some(ref gmp) = ctx.gmp_root {
        ld_dirs.push(gmp.join("lib"));
    }
    // libclang's lib dir also holds its co-located libLLVM; bindgen dlopens it.
    let libclang_lib = ctx.libclang_root.as_ref().map(|r| r.join("lib"));
    if let Some(ref lc) = libclang_lib {
        ld_dirs.push(lc.clone());
    }
    // clang's builtin resource headers (stddef.h, ...) — pass to bindgen explicitly
    // so it finds them regardless of how it derives the resource dir from libclang.
    let clang_resource_inc = ctx.libclang_root.as_ref().and_then(|r| {
        fs::read_dir(r.join("lib").join("clang")).ok().and_then(|rd| {
            rd.flatten()
                .map(|e| e.path().join("include"))
                .find(|p| p.join("stddef.h").exists())
        })
    });
    if let Ok(existing) = env::var("LD_LIBRARY_PATH") {
        ld_dirs.extend(env::split_paths(&existing));
    }
    let swipl_ld_path = if ld_dirs.is_empty() {
        None
    } else {
        Some(
            env::join_paths(&ld_dirs)
                .map_err(|e| format!("Failed to build LD_LIBRARY_PATH: {}", e))?,
        )
    };

    // Build-time header/lib/pkg-config paths for a provisioned GMP so any C
    // build (e.g. gmp-mpfr-sys' fallbacks, or extensions linking libgmp) finds it.
    let gmp_paths = ctx.gmp_root.as_ref().map(|gmp| {
        let prepend = |var: &str, dir: PathBuf| -> Result<std::ffi::OsString, String> {
            let mut dirs = vec![dir];
            if let Ok(existing) = env::var(var) {
                dirs.extend(env::split_paths(&existing));
            }
            env::join_paths(&dirs).map_err(|e| format!("build {}: {}", var, e))
        };
        (
            prepend("C_INCLUDE_PATH", gmp.join("include")),
            prepend("CPLUS_INCLUDE_PATH", gmp.join("include")),
            prepend("LIBRARY_PATH", gmp.join("lib")),
            prepend("PKG_CONFIG_PATH", gmp.join("lib").join("pkgconfig")),
        )
    });

    // `make install-deps` runs swipl's `pack_install`, which fetches over HTTPS.
    // A relocatable/conda swipl frequently ships a broken `system(root_certificates)`
    // on Debian-style hosts (it reads a BSD-style `/etc/ssl/cert.pem` that doesn't
    // exist and ignores SSL_CERT_FILE / the `system_cacert_filename` flag). To make
    // HTTPS verify reliably we preload a tiny module that injects an explicit CA
    // bundle into every `http_open/3` call via the `http:open_options/2` hook, and
    // point swipl at it by overriding the `SWIPL` make variable for that target.
    let ca_bundle = find_ca_bundle();
    let swipl_override = match (&ctx.swipl_root, &ca_bundle) {
        (Some(root), Some(ca)) => match write_swipl_certfix(root, ca) {
            Ok(certfix) => Some(format!(
                "SWIPL={} -l {}",
                root.join("bin").join("swipl").display(),
                certfix.display()
            )),
            Err(e) => {
                println!("cargo:warning=Could not write swipl certfix ({}); HTTPS pack install may fail", e);
                None
            }
        },
        _ => None,
    };

    // Helper to apply the shared build environment to a `make` command.
    let apply_env = |cmd: &mut Command| {
        cmd.env("PATH", &new_path)
            .env_remove("RUSTFLAGS")
            .env_remove("CARGO_ENCODED_RUSTFLAGS")
            .env_remove("RUSTC_WORKSPACE_WRAPPER")
            .env_remove("RUSTC_WRAPPER");
        if let Some(ref home) = swipl_home {
            cmd.env("SWI_HOME_DIR", home);
        }
        if let Some(ref ld) = swipl_ld_path {
            cmd.env("LD_LIBRARY_PATH", ld);
        }
        if let Some(ref ca) = ca_bundle {
            cmd.env("SSL_CERT_FILE", ca);
            if let Some(dir) = ca.parent() {
                cmd.env("SSL_CERT_DIR", dir);
            }
        }
        if let Some((ref c_inc, ref cpp_inc, ref lib, ref pc)) = gmp_paths {
            if let Ok(v) = c_inc {
                cmd.env("C_INCLUDE_PATH", v);
            }
            if let Ok(v) = cpp_inc {
                cmd.env("CPLUS_INCLUDE_PATH", v);
            }
            if let Ok(v) = lib {
                cmd.env("LIBRARY_PATH", v);
            }
            if let Ok(v) = pc {
                cmd.env("PKG_CONFIG_PATH", v);
            }
        }
        // Force C/C++17: GMP 6.x's bundled configure (built from source by
        // gmp-mpfr-sys/rug in the TerminusDB Rust build) fails under GCC 15's C23
        // default ("too many arguments to function 'g'"). Append so any host flags
        // are preserved.
        let append_std = |var: &str, std: &str| -> std::ffi::OsString {
            match env::var(var) {
                Ok(v) if !v.trim().is_empty() => format!("{v} {std}").into(),
                _ => std.into(),
            }
        };
        cmd.env("CFLAGS", append_std("CFLAGS", "-std=gnu17"));
        cmd.env("CXXFLAGS", append_std("CXXFLAGS", "-std=gnu++17"));
        if let Some(ref lc) = libclang_lib {
            cmd.env("LIBCLANG_PATH", lc);
        }
        if let Some(ref inc) = clang_resource_inc {
            // Use `-I<dir>` (not `-isystem`) for clang's builtin resource headers.
            // With the provisioned conda clang (which defaults to its own
            // conda sysroot), `-isystem` lands *after* that sysroot in the search
            // order, so `<stdint.h>`/`<inttypes.h>` resolve against headers that
            // lack `intmax_t`/`int64_t` and bindgen aborts ("unknown type name
            // 'intmax_t'"). A plain `-I` puts clang's own resource headers first,
            // matching the documented QUERY_PROOF_RELEASE_TESTS recipe.
            let mut val = std::ffi::OsString::from("-I");
            val.push(inc);
            if let Ok(existing) = env::var("BINDGEN_EXTRA_CLANG_ARGS") {
                if !existing.trim().is_empty() {
                    val.push(" ");
                    val.push(existing);
                }
            }
            cmd.env("BINDGEN_EXTRA_CLANG_ARGS", val);
        }
    };

    // Install tus pack
    // Clear cargo/clippy flags to prevent clippy from propagating to external TerminusDB build
    // RUSTC_WORKSPACE_WRAPPER is how cargo clippy injects clippy-driver
    let mut install_deps_cmd = Command::new("make");
    install_deps_cmd.arg("install-deps").current_dir(repo_path);
    if let Some(ref o) = swipl_override {
        install_deps_cmd.arg(o);
    }
    apply_env(&mut install_deps_cmd);
    let status = install_deps_cmd
        .status()
        .map_err(|e| format!("Failed to run make install-deps: {}", e))?;

    if !status.success() {
        return Err(format!("make install-deps failed with status: {}", status));
    }

    // Rebuild the Rust FFI dylib (src/rust/librust.<ext>) ONLY when it is missing
    // or older than the current Rust sources. The default `make` target runs only
    // the Prolog qsave (distribution/Makefile.prolog), which *loads* the committed
    // dylib but never rebuilds it — so a dylib predating the current NIF (e.g. new
    // `query_proof_*` foreign predicates) makes the qsave fail with "Exported
    // procedure terminus_store:... is not defined". When stale we regenerate it via
    // `make rust` (same provisioned libclang/swipl/gmp env); when fresh we skip the
    // heavy rebuild so terminusdb-bin stays self-sufficient without a manual step.
    //
    // NB: on hosts where the provisioned conda libclang can't resolve the C system
    // headers for bindgen (swipl-fli), pre-build the dylib once with a working
    // libclang (e.g. `LIBCLANG_PATH=/usr/lib/llvm-<v>/lib`) so this step is skipped.
    let dylib_name = if cfg!(target_os = "macos") {
        "librust.dylib"
    } else {
        "librust.so"
    };
    let src_rust = repo_path.join("src").join("rust");
    let librust = src_rust.join(dylib_name);
    let dylib_stale = match fs::metadata(&librust).and_then(|m| m.modified()) {
        Err(_) => true, // missing => rebuild
        Ok(dylib_mtime) => newest_rust_src_mtime(&src_rust)
            .map(|newest| newest > dylib_mtime)
            .unwrap_or(true),
    };
    if dylib_stale {
        println!(
            "cargo:warning=librust dylib missing/stale — rebuilding from source (make rust)..."
        );
        let mut rust_cmd = Command::new("make");
        rust_cmd
            .arg("rust")
            .arg("PROFILE=release")
            .current_dir(repo_path);
        apply_env(&mut rust_cmd);
        let status = rust_cmd
            .status()
            .map_err(|e| format!("Failed to run make rust (dylib rebuild): {}", e))?;
        if !status.success() {
            return Err(format!(
                "make rust (librust dylib rebuild) failed with status: {}",
                status
            ));
        }
    } else {
        println!("cargo:warning=librust dylib is up to date — skipping FFI dylib rebuild");
    }

    println!("cargo:warning=Building TerminusDB binary...");

    // On macOS, use 'make PROFILE=release dev' target to create a development binary
    // that doesn't strip libraries (preserves code signatures, requires librust.dylib at runtime)
    // On Linux, use default target with 'make PROFILE=release' for standalone binary
    // Both explicitly set PROFILE=release to avoid inheriting PROFILE=debug from cargo check/build
    //
    // `-o generate-dev-jwks` passes over that prerequisite of `dev`, which runs
    // `node tests/generate-dev-jwks.js` to mint an RSA key pair for the
    // **upstream JavaScript integration tests**. It needs `tests/node_modules`,
    // which a source clone has not got and `make install-deps` does not
    // install, so the clone path died there — and that path had never run at
    // all while the sibling submodule outranked the pin (the submodule has
    // those modules installed, so nobody met this).
    //
    // Skipping it loses nothing: no Prolog source, no makefile and no part of
    // the server reads `dashboard/assets/test-jwks.json`, and the other file it
    // writes is a private key at `/tmp/test-jwt-keypair.json`, which is not
    // something to mint as a side effect of building a dependency. Checked
    // rather than assumed — `grep -r test-jwks` over `src/` and `distribution/`
    // finds only the Makefile comment describing it.
    #[cfg(target_os = "macos")]
    let make_args = &["PROFILE=release", "-o", "generate-dev-jwks", "dev"];
    #[cfg(not(target_os = "macos"))]
    let make_args = &["PROFILE=release"];

    // Clear cargo/clippy flags to prevent clippy from propagating to external TerminusDB build
    // RUSTC_WORKSPACE_WRAPPER is how cargo clippy injects clippy-driver
    let mut build_cmd = Command::new("make");
    build_cmd.args(make_args).current_dir(repo_path);
    apply_env(&mut build_cmd);
    let status = build_cmd
        .status()
        .map_err(|e| format!("Failed to run make: {}", e))?;

    if !status.success() {
        return Err(format!("make failed with status: {}", status));
    }

    // Persist the resolved native build environment to `.deps/build-env.sh` so future
    // MANUAL rebuilds (e.g. `cargo build -p terminusdb-dylib`) and humans can `source` it
    // instead of re-deriving the provisioned `.deps` paths. Best-effort; never fatal.
    {
        // Beside the toolchain it describes, which is `deps_dir` and not this
        // crate's own directory: written there, it reported "No such file or
        // directory" on every build after the move and the file documented in
        // the README simply was not there.
        let env_file = ctx.deps_dir.join("build-env.sh");
        let mut sh = String::from(
            "#!/bin/sh\n\
             # Auto-generated by terminusdb-bin build.rs — the native build env it resolved.\n\
             # `source` this before a manual `cargo build -p terminusdb-dylib` or a downstream\n\
             # build that compiles terminusdb-bin. If bindgen still fails with\n\
             # `unknown type name 'intmax_t'`, the libclang below is version-inconsistent —\n\
             # see crates/bin/README.md \"Troubleshooting\".\n",
        );
        let osq = |v: &std::ffi::OsStr| shell_squote(&v.to_string_lossy());
        sh.push_str(&format!("export PATH={}\n", osq(&new_path)));
        if let Some(ref h) = swipl_home {
            sh.push_str(&format!("export SWI_HOME_DIR={}\n", shell_squote(&h.to_string_lossy())));
        }
        if let Some(ref ld) = swipl_ld_path {
            sh.push_str(&format!("export LD_LIBRARY_PATH={}\n", osq(ld)));
        }
        if let Some((ref c, ref cpp, ref lib, ref pc)) = gmp_paths {
            if let Ok(v) = c { sh.push_str(&format!("export C_INCLUDE_PATH={}\n", osq(v))); }
            if let Ok(v) = cpp { sh.push_str(&format!("export CPLUS_INCLUDE_PATH={}\n", osq(v))); }
            if let Ok(v) = lib { sh.push_str(&format!("export LIBRARY_PATH={}\n", osq(v))); }
            if let Ok(v) = pc { sh.push_str(&format!("export PKG_CONFIG_PATH={}\n", osq(v))); }
        }
        // Record whichever libclang was actually in effect: the one we self-provisioned,
        // or (when the caller set LIBCLANG_PATH / BINDGEN_EXTRA_CLANG_ARGS externally) theirs,
        // so the emitted env is complete regardless of source.
        if let Some(ref lc) = libclang_lib {
            sh.push_str(&format!("export LIBCLANG_PATH={}\n", shell_squote(&lc.to_string_lossy())));
        } else if let Ok(v) = env::var("LIBCLANG_PATH") {
            sh.push_str(&format!("export LIBCLANG_PATH={}\n", shell_squote(&v)));
        }
        if let Some(ref inc) = clang_resource_inc {
            sh.push_str(&format!(
                "export BINDGEN_EXTRA_CLANG_ARGS={}\n",
                shell_squote(&format!("-I{}", inc.display()))
            ));
        } else if let Ok(v) = env::var("BINDGEN_EXTRA_CLANG_ARGS") {
            sh.push_str(&format!("export BINDGEN_EXTRA_CLANG_ARGS={}\n", shell_squote(&v)));
        }
        sh.push_str("export CFLAGS=\"${CFLAGS:+$CFLAGS }-std=gnu17\"\n");
        sh.push_str("export CXXFLAGS=\"${CXXFLAGS:+$CXXFLAGS }-std=gnu++17\"\n");
        match fs::write(&env_file, sh) {
            Ok(()) => println!(
                "cargo:warning=Wrote resolved build env to {} (source it for manual dylib rebuilds)",
                env_file.display()
            ),
            Err(e) => println!("cargo:warning=Could not write .deps/build-env.sh: {}", e),
        }
    }

    println!("cargo:warning=TerminusDB build completed successfully");
    Ok(())
}
