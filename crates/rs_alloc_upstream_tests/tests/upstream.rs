//! Run the upstream mimalloc test programs (built by `build.rs`) in child
//! processes and hold their per-case results to `expected_failures.txt`.
//!
//! The list is a ratchet: a case that fails and is not listed fails this
//! test, and so does a listed case that passes, so the list only shrinks.
#![cfg(target_os = "linux")]

use std::collections::BTreeMap;
use std::io::Read as _;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const EXPECTED: &str = include_str!("../expected_failures.txt");

struct Output {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

/// Run `bin` with `args` under a watchdog: past `limit` the child is killed
/// and the test fails instead of hanging the job.
fn run(bin: &str, args: &[&str], limit: Duration) -> Output {
    let mut child = Command::new(bin)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|e| panic!("spawn {bin}: {e}"));
    let mut out = child.stdout.take().unwrap();
    let mut err = child.stderr.take().unwrap();
    let t_out = std::thread::spawn(move || {
        let mut s = String::new();
        out.read_to_string(&mut s).unwrap();
        s
    });
    let t_err = std::thread::spawn(move || {
        let mut s = String::new();
        err.read_to_string(&mut s).unwrap();
        s
    });
    let start = Instant::now();
    let status = loop {
        if let Some(st) = child.try_wait().unwrap() {
            break st;
        }
        if start.elapsed() > limit {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("{bin} {args:?} did not finish within {limit:?}");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    Output {
        code: status.code(),
        stdout: t_out.join().unwrap(),
        stderr: t_err.join().unwrap(),
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    Ok,
    Failed,
    /// The program died inside this case.
    Crashed,
}

/// Parse testhelper.h's `test: NAME...  ok.` / `FAILED: NAME: file:line`
/// stream into per-case verdicts, in order.
fn parse_cases(stderr: &str) -> Vec<(String, Verdict)> {
    let mut cases = Vec::new();
    let mut rest = stderr;
    while let Some(i) = rest.find("test: ") {
        rest = &rest[i + "test: ".len()..];
        let Some(end) = rest.find("...  ") else {
            break;
        };
        let name = rest[..end].to_owned();
        rest = &rest[end + "...  ".len()..];
        let next = rest.find("test: ").unwrap_or(rest.len());
        let body = &rest[..next];
        let verdict = if body.contains(&format!("FAILED: {name}:")) {
            Verdict::Failed
        } else if body.contains("ok.") {
            Verdict::Ok
        } else {
            Verdict::Crashed
        };
        cases.push((name, verdict));
    }
    cases
}

/// Whether a `[tag]` of `expected_failures.txt` holds in this build: the
/// feature of that name is on (`[!name]`: off).
fn tag_holds(tag: &str) -> bool {
    if let Some(off) = tag.strip_prefix('!') {
        return !tag_holds(off);
    }
    match tag {
        "debug_checks" => cfg!(feature = "debug_checks"),
        "guarded" => cfg!(feature = "guarded"),
        _ => panic!("unknown tag [{tag}]"),
    }
}

/// `program -> case -> reason` from `expected_failures.txt`, for the lines
/// whose tags all hold.
fn expected() -> BTreeMap<(String, String), String> {
    let mut m = BTreeMap::new();
    for line in EXPECTED.lines() {
        let mut line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut holds = true;
        while let Some(rest) = line.strip_prefix('[') {
            let (tag, rest) = rest.split_once(']').expect("`[tag]`");
            holds &= tag_holds(tag);
            line = rest.trim_start();
        }
        if !holds {
            continue;
        }
        let (key, reason) = line.split_once('#').expect("`program case  # reason`");
        let mut it = key.split_whitespace();
        let (Some(prog), Some(case), None) = (it.next(), it.next(), it.next()) else {
            panic!("malformed line: {line}");
        };
        assert!(!reason.trim().is_empty(), "no reason given: {line}");
        m.insert((prog.to_owned(), case.to_owned()), reason.trim().to_owned());
    }
    m
}

/// Run one testhelper.h program and check it against the ratchet.
fn check_program(prog: &str, bin: &str, n_cases: usize) {
    let out = run(bin, &[], Duration::from_secs(300));
    let cases = parse_cases(&out.stderr);
    let expected = expected();
    let mut problems = Vec::new();
    let mut failed = 0;
    for (name, verdict) in &cases {
        let listed = expected.contains_key(&(prog.to_owned(), name.clone()));
        match verdict {
            Verdict::Ok if listed => {
                problems.push(format!(
                    "{name}: passes now; remove it from expected_failures.txt"
                ));
            }
            Verdict::Ok => {}
            Verdict::Failed if listed => failed += 1,
            Verdict::Failed => problems.push(format!("{name}: FAILED (not an expected failure)")),
            Verdict::Crashed => problems.push(format!("{name}: crashed ({:?})", out.code)),
        }
    }
    for (p, case) in expected.keys() {
        if p == prog && !cases.iter().any(|(n, _)| n == case) {
            problems.push(format!("{case}: listed but did not run"));
        }
    }
    if cases.len() != n_cases {
        problems.push(format!("ran {} cases, expected {n_cases}", cases.len()));
    }
    // print_test_summary's return value is the failure count.
    if problems.is_empty() && out.code != Some(failed) {
        problems.push(format!("exit status {:?}, expected {failed}", out.code));
    }
    assert!(
        problems.is_empty(),
        "{prog}:\n  {}\n--- stdout\n{}\n--- stderr\n{}",
        problems.join("\n  "),
        out.stdout,
        out.stderr
    );
}

#[test]
fn test_api() {
    check_program("test-api", env!("CARGO_BIN_EXE_test_api"), 83);
}

#[test]
fn test_api_fill() {
    // The 17 debug-fill cases are compiled in with `debug_checks`, fewer
    // under MI_GUARDED.
    let cases = if cfg!(all(feature = "debug_checks", feature = "guarded")) {
        33
    } else if cfg!(feature = "debug_checks") {
        37
    } else {
        20
    };
    check_program("test-api-fill", env!("CARGO_BIN_EXE_test_api_fill"), cases);
}

/// Run test-stress with `THREADS SCALE ITER`; it aborts on corruption.
fn stress(bin: &str, threads: usize, scale: usize, iter: usize) {
    let args = [threads.to_string(), scale.to_string(), iter.to_string()];
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = run(bin, &args, Duration::from_secs(600));
    assert_eq!(
        out.code,
        Some(0),
        "test-stress {args:?}\n--- stdout\n{}\n--- stderr\n{}",
        out.stdout,
        out.stderr
    );
}

fn ncpu() -> usize {
    std::thread::available_parallelism().map_or(1, usize::from)
}

/// Upstream's default 32/50/50 when optimised; the UBSAN-sized profile
/// (min(8, ncpu)/10/10) in a debug build, where the allocator is slower,
/// and with `guarded`, as test-stress sizes itself under MI_GUARDED.
///
/// `RS_STRESS_ARGS="THREADS SCALE ITER"` overrides both (nightly profiles).
#[test]
fn test_stress() {
    let bin = env!("CARGO_BIN_EXE_test_stress");
    if let Ok(args) = std::env::var("RS_STRESS_ARGS") {
        let n: Vec<usize> = args
            .split_whitespace()
            .map(|a| a.parse().unwrap())
            .collect();
        let [t, s, i] = n[..] else {
            panic!("RS_STRESS_ARGS wants THREADS SCALE ITER")
        };
        stress(bin, t, s, i);
    } else if cfg!(debug_assertions) || cfg!(feature = "guarded") {
        // test-stress's own MI_GUARDED profile is 8/10/10.
        stress(bin, ncpu().min(8), 10, 10);
    } else {
        stress(bin, 32, 50, 50);
    }
}

/// SCALE > 100 turns on upstream's large objects (up to ~10 MiB).
#[test]
fn test_stress_large_objects() {
    stress(env!("CARGO_BIN_EXE_test_stress"), 8, 200, 5);
}

/// The C file without NDEBUG: the heap visits, the statistics as JSON and
/// the arena dump at the end.
#[test]
fn test_stress_heap_walk() {
    stress(env!("CARGO_BIN_EXE_test_stress_debug"), 8, 25, 5);
}

/// The stress over four first-class heaps (`MI_USE_HEAPS`), large objects
/// included.
#[test]
fn test_stress_heaps() {
    stress(env!("CARGO_BIN_EXE_test_stress_heaps"), 8, 25, 10);
}

/// The stress in two subprocesses beside the main one.
#[test]
fn test_stress_subprocs() {
    stress(env!("CARGO_BIN_EXE_test_stress_subprocs"), 8, 25, 10);
}

/// Forks while threads allocate: no child deadlocks or crashes, and each
/// frees blocks of threads it does not have.
#[test]
fn test_fork() {
    let out = run(
        env!("CARGO_BIN_EXE_test_fork"),
        &[],
        Duration::from_secs(600),
    );
    assert_eq!(
        out.code,
        Some(0),
        "test-fork\n--- stdout\n{}\n--- stderr\n{}",
        out.stdout,
        out.stderr
    );
}
