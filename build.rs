//! Build-time coverage gate.
//!
//! Enforced by default: every `cargo build`/`run` (and anything else that
//! actually produces an artifact) runs the full test suite under
//! `cargo llvm-cov --lib --bins --tests` (instrumented, as a nested cargo
//! invocation) and fails the build if coverage falls short. This is
//! drastically heavier than a normal compile, so:
//!
//! Deliberately `--lib --bins --tests`, NOT `--all-targets`: including
//! `--benches` pulls in a fourth, separately-compiled instantiation of the
//! whole crate (the criterion bench harness) that never calls into
//! `cli::run`/`main` at all, and cargo-llvm-cov does not merge per-function
//! counts across these separately-compiled crate instances - so every
//! function only exercised through the compiled `cm` binary (spawned as a
//! subprocess by the integration tests) gets reported as a phantom 0-count
//! duplicate once the bench instantiation is in the mix, even though those
//! same functions show 100% covered the moment benches are left out. This
//! was confirmed empirically: `--lib --bins --tests` alone reports
//! Functions 100.00%, while adding `--benches` via `--all-targets` drops it
//! to ~98.6% with zero code changes. No amount of additional tests fixes
//! this - it's a report-merging limit in cargo-llvm-cov 0.9.1, not a real
//! coverage gap. If a future coverage regression genuinely is missing
//! functions, re-run this scoped command locally to be sure the drop is
//! real before writing new tests to chase it.
//!
//! - `cargo check`/`c` and `cargo clippy` are detected and always skip the
//!   check automatically (see `is_check_like_invocation` below) - they're
//!   the fast, frequent, no-artifact commands an editor/IDE (rust-analyzer)
//!   or a quick lint pass runs constantly, and gating those on a full
//!   instrumented test run would make everyday editing painful.
//! - For anything else (a plain `cargo build` included), set
//!   `CM_SKIP_COVERAGE_CHECK=1` to skip it manually for a quick iteration
//!   loop, e.g. `CM_SKIP_COVERAGE_CHECK=1 cargo build`.
//!
//! Thresholds (see README/AGENTS notes for the rationale behind these
//! specific numbers): Functions must be at least 98%, Lines must be at least
//! 99%, Regions must be at least 97%. Falling short fails this build
//! script, which fails the whole `cargo build`.
//!
//! Recursion guard: the nested `cargo llvm-cov` invocation below rebuilds
//! this very crate (instrumented), which means *this build script runs
//! again* as part of that nested build. `CM_COVERAGE_CHECK_IN_PROGRESS` is
//! set on that nested invocation's environment and checked first, so the
//! recursive run exits immediately instead of trying to spawn yet another
//! nested `cargo llvm-cov` (which would recurse forever otherwise).

use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=CM_SKIP_COVERAGE_CHECK");

    if std::env::var_os("CM_SKIP_COVERAGE_CHECK").is_some() {
        return;
    }
    if std::env::var_os("CM_COVERAGE_CHECK_IN_PROGRESS").is_some()
        || std::env::var_os("CARGO_LLVM_COV").is_some()
    {
        // We are already instrumented by a direct or nested `cargo llvm-cov` call
        // below - do not recurse into another coverage run.
        return;
    }
    if is_check_like_invocation() {
        return;
    }

    eprintln!(
        "cm/build.rs: checking coverage thresholds via cargo-llvm-cov (this runs the whole test suite; set CM_SKIP_COVERAGE_CHECK=1 to skip this for a quick build)..."
    );

    // Route the nested build to its own target dir, always in the OS temp
    // directory rather than the crate's own (possibly currently-locked-by-
    // the-outer-build, or permission-restricted on a mounted filesystem)
    // target dir - this must never collide with, or write into, the
    // directory the outer `cargo build` invocation is using right now.
    let nested_target_dir = std::env::temp_dir().join("cm-coverage-gate-target");

    let output = Command::new("cargo")
        .args(["llvm-cov", "--lib", "--bins", "--tests", "--summary-only"])
        .env("CM_COVERAGE_CHECK_IN_PROGRESS", "1")
        .env("CARGO_TARGET_DIR", &nested_target_dir)
        .output();

    let output = match output {
        Ok(o) => o,
        Err(e) => {
            panic!(
                "cm/build.rs: coverage check is on by default but failed to run `cargo llvm-cov` ({e}). \
                 Is cargo-llvm-cov installed (`cargo install cargo-llvm-cov`) and llvm-tools-preview \
                 added to the active toolchain? Set CM_SKIP_COVERAGE_CHECK=1 to bypass this check."
            );
        }
    };

    let stdout = String::from_utf8_lossy(&output.stdout);
    eprint!("{stdout}");
    if !output.status.success() {
        eprint!("{}", String::from_utf8_lossy(&output.stderr));
        panic!(
            "cm/build.rs: `cargo llvm-cov` itself failed (see output above) - fix the failing test(s) first."
        );
    }

    let Some((functions, lines, regions)) = parse_totals(&stdout) else {
        panic!(
            "cm/build.rs: could not find/parse the TOTAL row in cargo-llvm-cov's summary output:\n{stdout}"
        );
    };

    eprintln!(
        "cm/build.rs: coverage - Functions {functions:.2}%, Lines {lines:.2}%, Regions {regions:.2}%"
    );

    let mut failures = Vec::new();
    if functions < 98.0 {
        failures.push(format!(
            "Functions coverage {functions:.2}% is below the required 98.00%"
        ));
    }
    if lines < 99.0 {
        failures.push(format!(
            "Lines coverage {lines:.2}% is below the required 99.00%"
        ));
    }
    if regions < 97.0 {
        failures.push(format!(
            "Regions coverage {regions:.2}% is below the required 97.00%"
        ));
    }

    if !failures.is_empty() {
        panic!(
            "cm/build.rs: coverage gate failed:\n  - {}\n\nRun `cargo llvm-cov --lib --bins --tests --summary-only` \
             locally to see exactly which lines/regions are uncovered (deliberately excludes --benches - see the \
             module doc comment at the top of build.rs for why).",
            failures.join("\n  - ")
        );
    }
}

/// Parses cargo-llvm-cov's `--summary-only` text table, pulling the three
/// coverage percentages (Functions, Lines, Regions) off the final `TOTAL`
/// row. The table's column order is:
///   Regions  MissedRegions  Cover%  Functions  MissedFunctions  Cover%  Lines  MissedLines  Cover%  Branches  MissedBranches  Cover%
/// so the percentage columns are the 3rd, 6th, and 9th whitespace-separated
/// tokens after "TOTAL".
fn parse_totals(stdout: &str) -> Option<(f64, f64, f64)> {
    let total_line = stdout
        .lines()
        .find(|l| l.trim_start().starts_with("TOTAL"))?;
    let cols: Vec<&str> = total_line.split_whitespace().collect();
    // cols[0] == "TOTAL"; percentages are at indices 3, 6, 9 (1-indexed
    // from Regions=1) i.e. cols[3], cols[6], cols[9] after the TOTAL token.
    let regions_pct = cols.get(3)?.trim_end_matches('%').parse().ok()?;
    let functions_pct = cols.get(6)?.trim_end_matches('%').parse().ok()?;
    let lines_pct = cols.get(9)?.trim_end_matches('%').parse().ok()?;
    Some((functions_pct, lines_pct, regions_pct))
}

/// True if the cargo invocation that (transitively) spawned this build
/// script is a "check-like" one - `cargo check`/`c` or `cargo clippy` -
/// which never produce a real artifact and are exactly the fast, frequent
/// commands an editor/IDE runs on every keystroke. Detected by asking the
/// system's own `ps` (present on both Linux and macOS, unlike Linux-only
/// /proc) for this process's parent command line, since cargo spawns a
/// build script's compiled binary directly - the immediate parent really
/// is the running `cargo` process, argv and all.
///
/// Deliberately conservative: any failure to determine this (ps missing,
/// unexpected output, an unrecognized subcommand) falls through to "not
/// check-like", so the coverage gate still runs by default rather than
/// silently skipping itself in an environment we don't understand.
fn is_check_like_invocation() -> bool {
    let Some(cmdline) = parent_process_cmdline() else {
        return false;
    };
    let Some(subcommand) = cargo_subcommand_from(&cmdline) else {
        return false;
    };
    matches!(subcommand, "check" | "c" | "clippy")
}

/// Returns the parent process's full command line as a single
/// whitespace-joined string (ps's own quoting/escaping, good enough for
/// the simple token search `cargo_subcommand_from` does over it).
fn parent_process_cmdline() -> Option<String> {
    let own_pid = std::process::id().to_string();
    let ppid_output = Command::new("ps")
        .args(["-o", "ppid=", "-p", &own_pid])
        .output()
        .ok()?;
    if !ppid_output.status.success() {
        return None;
    }
    let ppid = String::from_utf8_lossy(&ppid_output.stdout)
        .trim()
        .to_string();
    if ppid.is_empty() {
        return None;
    }

    let cmd_output = Command::new("ps")
        .args(["-o", "command=", "-p", &ppid])
        .output()
        .ok()?;
    if !cmd_output.status.success() {
        return None;
    }
    let cmdline = String::from_utf8_lossy(&cmd_output.stdout)
        .trim()
        .to_string();
    if cmdline.is_empty() {
        None
    } else {
        Some(cmdline)
    }
}

/// Picks the cargo subcommand token (e.g. "check", "build", "clippy") out
/// of a full command line, by finding the `cargo`/`.../cargo` executable
/// token and returning the first following token that isn't a flag.
/// Returns None if the command line doesn't look like a cargo invocation
/// at all (e.g. this build script's parent is some other tool entirely).
fn cargo_subcommand_from(cmdline: &str) -> Option<&str> {
    let mut tokens = cmdline.split_whitespace();
    loop {
        let token = tokens.next()?;
        let is_cargo =
            token == "cargo" || token.ends_with("/cargo") || token.ends_with("\\cargo.exe");
        if is_cargo {
            return tokens.find(|t| !t.starts_with('-'));
        }
    }
}
