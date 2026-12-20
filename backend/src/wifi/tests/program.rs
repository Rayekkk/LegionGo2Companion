// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The programs of the system with real ones: scripts given to the shell.

use std::time::Duration;

use super::super::hw::{CmdResult, Runner, System};
use crate::core::testing::{Scratch, in_use};

const LONG: Duration = Duration::from_secs(20);

fn run_tool(root: &Scratch, args: &[&str], limit: Duration, stop: &dyn Fn() -> bool) -> CmdResult {
    let script = root.0.join("tool");
    let cmd = [&["/bin/sh", script.to_str().unwrap()], args].concat();
    System.run(&cmd, limit, stop)
}

#[test]
fn a_program_answers_in_utf_8_with_its_result() {
    let root = Scratch::new();
    root.write(
        "tool",
        "printf '%s\\n' \"$LC_ALL\" \"$@\"; echo ' no ' >&2; exit \"$1\"",
    );
    for (code, success) in [("0", true), ("4", false)] {
        let ran = run_tool(&root, &[code, "Zażółć sieć"], LONG, &|| false);
        assert_eq!(ran.success, success, "exit {code}");
        assert_eq!(ran.stdout, format!("C.UTF-8\n{code}\nZażółć sieć\n"));
        assert_eq!(ran.stderr, "no");
    }
    let missing = System.run(&["/nowhere/tool"], LONG, &|| false);
    assert!(!missing.success);
    assert_eq!(missing.stderr, "Command not found: /nowhere/tool");
}

#[test]
fn a_program_is_ended_at_its_limit_and_by_a_stop() {
    let root = Scratch::new();
    root.write("tool", ": > \"$0.ready\"; exec tail -f \"$0\"");
    let script = root.0.join("tool");
    let ready = root.0.join("tool.ready");
    let late = run_tool(&root, &[], Duration::from_millis(200), &|| false);
    assert!(!late.success);
    assert_eq!(late.stderr, "Command timed out");
    assert!(!in_use(&script), "it still runs after the limit");

    let _ = std::fs::remove_file(&ready);
    let stopped = run_tool(&root, &[], LONG, &|| ready.exists());
    assert!(!stopped.success);
    assert_eq!(stopped.stderr, "Command cancelled");
    assert!(!in_use(&script), "it still runs after the stop");
}

/// The panel shows the reason: only a program that is not there is called missing.
#[test]
fn a_program_that_may_not_run_is_not_called_missing() {
    let root = Scratch::new();
    root.write("tool", "not a program");
    let tool = root.0.join("tool");
    let ran = System.run(&[tool.to_str().unwrap()], LONG, &|| false);
    assert!(!ran.success);
    assert!(ran.stderr.contains("Permission denied"), "{}", ran.stderr);
}

/// The kernel keeps a program that ended until somebody asks how: the plugin runs for weeks.
#[test]
fn nothing_is_left_of_a_program_that_was_ended() {
    let root = Scratch::new();
    root.write(
        "tool",
        "echo $$ > \"$0.new\"; mv \"$0.new\" \"$0.pid\"; exec tail -f \"$0\"",
    );
    let pid = root.0.join("tool.pid");
    // one that dies at once, before anybody looks, would hide it
    for _ in 0..5 {
        let stopped = run_tool(&root, &[], LONG, &|| pid.exists());
        assert_eq!(stopped.stderr, "Command cancelled");
        let number = root.read("tool.pid");
        let left = std::path::Path::new("/proc").join(number.trim());
        assert!(!left.exists(), "{left:?}");
        std::fs::remove_file(&pid).unwrap();
    }
}
