// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! RyzenAdj's command line with a real program: a script given to the shell.

use super::*;
use crate::core::testing::in_use;

fn run_script(script: &Path, args: &[&str], limit: Duration) -> Ran {
    let args = [&[script.to_str().unwrap()], args].concat();
    RealIo
        .ryzenadj(Path::new("/bin/sh"), &args, limit, &|| false)
        .unwrap()
}

#[test]
fn ryzenadj_gets_its_arguments_and_its_answer_comes_back_whole() {
    let scratch = Scratch::new();
    scratch.write(
        "tool",
        "printf '%s\\n' \"$LC_ALL\" \"$@\"; echo refused >&2; exit 3",
    );
    let args = ["--stapm-limit=35000", "--slow-limit=50000", "a b"];
    let ran = run_script(&scratch.0.join("tool"), &args, Duration::from_secs(20));
    assert_eq!(ran.code, 3);
    assert_eq!(
        ran.stdout,
        "C\n--stapm-limit=35000\n--slow-limit=50000\na b\n"
    );
    assert_eq!(ran.stderr, "refused\n");
    scratch.write("tool", "exit 0");
    let ran = run_script(&scratch.0.join("tool"), &[], Duration::from_secs(20));
    assert_eq!((ran.code, ran.stdout, ran.stderr), Default::default());
    // ended by a signal: no answer, and no verdict about the processor
    scratch.write("tool", "kill -KILL $$");
    let ran = run_script(&scratch.0.join("tool"), &[], Duration::from_secs(20));
    assert_eq!((ran.code, ran.stderr.as_str()), (-1, ""));
    let missing = RealIo.ryzenadj(
        &scratch.0.join("none"),
        &[],
        Duration::from_secs(20),
        &|| false,
    );
    assert_eq!(missing.unwrap_err().name(), "FileNotFoundError");
}

#[test]
fn a_ryzenadj_that_hangs_is_ended_at_its_limit() {
    let scratch = Scratch::new();
    scratch.write("tool", "echo started; exec tail -f \"$0\"");
    let script = scratch.0.join("tool");
    let ran = run_script(&script, &[], Duration::from_millis(200));
    assert_eq!((ran.code, ran.stderr.as_str()), (-1, "timeout"));
    assert_eq!(ran.stdout, "");
    assert!(!in_use(&script), "it still runs");
}

#[test]
fn a_ryzenadj_that_hangs_is_ended_by_a_stop() {
    let scratch = Scratch::new();
    scratch.write("tool", "exec tail -f \"$0\"");
    let script = scratch.0.join("tool");
    let began = std::time::Instant::now();
    let stopped = || began.elapsed() > Duration::from_millis(100);
    let args = [script.to_str().unwrap()];
    let limit = Duration::from_secs(20);
    let ran = RealIo.ryzenadj(Path::new("/bin/sh"), &args, limit, &stopped);
    assert_eq!(ran.unwrap().code, -1);
    assert!(began.elapsed() < Duration::from_secs(10));
    assert!(!in_use(&script), "it still runs");
}
