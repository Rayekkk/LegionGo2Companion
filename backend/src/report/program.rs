// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! Running a program that only reads, with a limit on its time and on what it may print (in a thread).

use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};

use dk::Error;

/// What a program left.
#[derive(Debug, Default)]
pub(crate) struct Finished {
    /// `None`: it was ended, or by a signal.
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    /// Ended at the time limit.
    pub late: bool,
    /// Ended because it printed more than it may.
    pub flooded: bool,
}

fn forward(mut pipe: impl Read + Send + 'static, error: bool, to: Sender<(bool, Vec<u8>)>) {
    std::thread::spawn(move || {
        let mut chunk = [0; 65536];
        while let Ok(n @ 1..) = pipe.read(&mut chunk) {
            if to.send((error, chunk[..n].to_vec())).is_err() {
                break;
            }
        }
    });
}

/// Run `argv` with the system's libraries in the locale `lang`; `most` is what stdout and stderr may hold.
pub(crate) fn run(
    argv: &[&str],
    lang: &str,
    limit: Duration,
    most: [usize; 2],
) -> Result<Finished, Error> {
    let deadline = Instant::now() + limit;
    let mut child = Command::new(argv[0])
        .args(&argv[1..])
        .env_clear()
        .envs(dk::process::system_env(&[("LC_ALL", lang)]))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let (to, chunks) = channel();
    forward(child.stdout.take().expect("piped"), false, to.clone());
    forward(child.stderr.take().expect("piped"), true, to);
    let mut done = Finished::default();
    loop {
        match chunks.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok((error, chunk)) => {
                let (out, most) = match error {
                    false => (&mut done.stdout, most[0]),
                    true => (&mut done.stderr, most[1]),
                };
                done.flooded = chunk.len() > most - out.len();
                out.extend_from_slice(&chunk[..chunk.len().min(most - out.len())]);
                if done.flooded {
                    break;
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                done.late = true;
                break;
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    let ended = |child: &mut std::process::Child, until: Instant| {
        loop {
            match child.try_wait() {
                Ok(None) if Instant::now() < until => std::thread::sleep(Duration::from_millis(5)),
                status => return status.ok().flatten(),
            }
        }
    };
    if !(done.late || done.flooded) {
        match ended(&mut child, deadline) {
            Some(status) => done.code = status.code(),
            None => done.late = true,
        }
    }
    if done.late || done.flooded {
        let _ = child.kill();
        ended(&mut child, Instant::now() + Duration::from_millis(500));
    }
    Ok(done)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn sh(script: &str, limit: Duration, most: [usize; 2]) -> Finished {
        run(&["/bin/sh", "-c", script], "C", limit, most).unwrap()
    }

    #[test]
    fn a_program_that_hangs_or_prints_without_end_is_ended() {
        let long = Duration::from_secs(20);
        let done = sh("echo $LC_ALL; echo no >&2; exit 3", long, [64, 64]);
        assert_eq!(
            (done.code, &done.stdout[..], &done.stderr[..]),
            (Some(3), &b"C\n"[..], &b"no\n"[..])
        );
        let began = Instant::now();
        let done = sh(
            "echo first; exec sleep 60",
            Duration::from_millis(200),
            [64, 64],
        );
        assert!(done.late && done.code.is_none() && done.stdout == b"first\n");
        for (script, full) in [("yes", true), ("yes >&2", false)] {
            let done = sh(&format!("exec {script}"), long, [1000, 1000]);
            assert!(done.flooded && !done.late);
            assert_eq!(done.stdout.len() == 1000, full);
        }
        // the limit holds for all of it, not for each piece that is read
        let done = sh("exec head -c 100000 /dev/zero", long, [70_000, 64]);
        assert!(done.flooded && done.stdout.len() == 70_000);
        let done = sh("exec head -c 70000 /dev/zero", long, [70_000, 64]);
        assert!(!done.flooded && done.stdout.len() == 70_000);
        assert!(began.elapsed() < Duration::from_secs(10));
        let missing = run(&["/nowhere/tool"], "C", long, [1, 1]).unwrap_err();
        assert_eq!(missing.name(), "FileNotFoundError");
    }

    #[test]
    fn an_ended_program_does_not_run_on() {
        let script = "echo $$ xxxxxxxxxxxxxxxxxxxx; exec sleep 120";
        let done = sh(script, Duration::from_secs(60), [20, 64]);
        assert!(done.flooded);
        let text = String::from_utf8(done.stdout).unwrap();
        let stat = format!("/proc/{}/stat", text.split(' ').next().unwrap());
        let began = Instant::now();
        // gone, or dead and not waited for
        while std::fs::read_to_string(&stat).is_ok_and(|stat| !stat.contains(") Z ")) {
            assert!(began.elapsed() < Duration::from_secs(60), "still running");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_program_that_closed_its_output_is_waited_for_until_the_limit() {
        let long = Duration::from_secs(20);
        let done = sh("exec >&- 2>&-; sleep 0.3; exit 3", long, [64, 64]);
        assert!(!done.late && done.code == Some(3), "{done:?}");
        let short = Duration::from_millis(200);
        let done = sh("exec >&- 2>&-; exec sleep 60", short, [64, 64]);
        assert!(done.late && done.code.is_none());
    }
}
