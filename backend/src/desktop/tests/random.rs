// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The requests of any program on this console, with random data.

use proptest::prelude::*;
use proptest::sample::Index;

use super::*;
use crate::core::testing::random::{any_json, cases, damage, with_other};

const BODY: &str = r#"{"method":"get_caps","args":[]}"#;

proptest! {
    #![proptest_config(cases(24))]

    /// The order of the headers, the case of their names and unknown ones do not matter; anything else does.
    #[test]
    fn only_a_whole_request_with_the_token_passes(
        turn in 0..6usize, upper in any::<bool>(), (key, value) in ("X-[a-z]{1,8}", "[!-~]{0,12}"), length in any::<u32>(),
        damages in prop::collection::vec(damage(), 24)
    ) {
        run(async {
            let app = served().await;
            let request = app.request(BODY, &[(key.as_str(), value.as_str())]);
            let (head, _) = request.split_once("\r\n\r\n").unwrap();
            let mut lines = Vec::from_iter(head.split("\r\n").map(str::to_owned));
            let count = lines.len() - 1;
            lines[1..].rotate_left(turn % count);
            for line in &mut lines[1..] {
                let (key, value) = line.split_once(':').unwrap();
                let key = if upper { key.to_uppercase() } else { key.to_lowercase() };
                *line = format!("{key}: {value} ");
            }
            let good = lines.join("\r\n");
            assert_eq!(app.bridge.headers(good.as_bytes()).ok(), Some(BODY.len()));
            for damage in damages {
                let head = damage.of(good.as_bytes());
                let Ok(length) = app.bridge.headers(&head) else {
                    continue;
                };
                assert!((1..=super::super::MAX_BODY).contains(&length));
                let head = String::from_utf8(head).unwrap();
                assert!(head.starts_with("POST /rpc HTTP/1.1\r\n"), "{head}");
                assert!(head.contains(&format!("Bearer {}", app.bridge.token)), "{head}");
                assert_eq!(head.matches(&app.bridge.host).count(), 2, "the host and the origin: {head}");
            }
            let length = length.to_string();
            let status = app.bridge.headers(good.replace(&format!(" {} ", BODY.len()), &length).as_bytes());
            let fits = length.parse::<usize>().is_ok_and(|n| (1..=super::super::MAX_BODY).contains(&n));
            assert_eq!(status.is_ok(), fits, "{length}");
            app.desktop.close().await;
        });
    }

    /// Any body gets an answer, and only a call with a method and its arguments reaches a module.
    #[test]
    fn a_damaged_body_calls_nothing_else(damage in damage(), any in any_json(), other in any_json(), which in any::<Index>()) {
        run(async {
            let app = served().await;
            let tdp = app.plugin.module(Name::Tdp);
            tdp.on("get_caps", |_, _| async { Ok(json!({"min": 5})) });
            let good = json!({"method": "get_caps", "args": []});
            let (_, spoiled) = with_other(good.clone(), &which, Some(other));
            for body in [damage.text(BODY), any.to_string(), spoiled.to_string()] {
                if body.is_empty() {
                    continue;
                }
                let (status, _) = app.send(&app.request(&body, &[])).await;
                let parsed = serde_json::from_str::<Value>(&body).unwrap_or_default();
                let call = parsed.as_object().is_some_and(|call| {
                    call.len() == 2 && call.contains_key("method") && call.contains_key("args")
                });
                let expected: &[u16] = if parsed == good {
                    &[200]
                } else if call {
                    &[409]
                } else {
                    &[400]
                };
                assert!(expected.contains(&status), "{status} for {body}");
            }
            assert_eq!(app.call("get_caps", json!([])).await.0, 200);
            app.desktop.close().await;
        });
    }
}

/// The package's manifest decides which program the user runs.
#[cfg(unix)]
mod package {
    use super::super::install::Home;
    use super::*;

    proptest! {
        #![proptest_config(cases(32))]

        #[test]
        fn a_damaged_manifest_or_program_installs_nothing(damage in damage(), which in any::<Index>(), other in prop::option::of(any_json())) {
            let path = "plugins/LegionGo2Companion/dist/desktop/native-manifest.json";
            let program = "plugins/LegionGo2Companion/dist/desktop/legiongo2companion";
            let home = Home::new();
            let good = home.root.read(path);
            let (_, spoiled) = with_other(serde_json::from_str(&good).unwrap(), &which, other);
            home.root.write(path, &spoiled.to_string());
            prop_assert!(home.install().is_err() && home.files().is_empty());
            home.root.write(path, &good);
            let bytes = std::fs::read(home.root.0.join(program)).unwrap();
            let damaged = damage.of(&bytes);
            std::fs::write(home.root.0.join(program), &damaged).unwrap();
            prop_assert_eq!(home.install().is_ok(), damaged == bytes);
            prop_assert_eq!(home.files().is_empty(), damaged != bytes);
        }
    }
}
