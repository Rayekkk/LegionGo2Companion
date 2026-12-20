// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! Pure InputPlumber YAML profile parsing, editing and semantic comparison.

use std::collections::{HashMap, HashSet};

use dk::Error;
use serde_json::{Map, Value, json};

pub(crate) const MAX_PROFILE_BYTES: usize = 128 * 1024;
pub(crate) const PROFILE_NAME: &str = "Legion Go 2 Companion Buttons";

pub(crate) const BUTTONS: [(&str, &str); 2] = [("desktop", "Keyboard"), ("page", "QuickAccess2")];

pub(crate) const ACTION_LABELS: [(&str, &str); 30] = [
    ("default", "Default"),
    ("keyboard", "On-screen keyboard"),
    ("screenshot", "Screenshot"),
    ("steam", "Steam menu"),
    ("quick_access", "Quick access menu"),
    ("zoom", "Zoom (Steam + LB)"),
    ("show_desktop", "Show desktop"),
    ("alt_tab", "Switch window (Alt+Tab)"),
    ("escape", "Escape"),
    ("enter", "Enter"),
    ("page_up", "Page Up"),
    ("page_down", "Page Down"),
    ("insert", "Insert"),
    ("home", "Home"),
    ("end", "End"),
    ("left_click", "Left mouse click"),
    ("right_click", "Right mouse click"),
    ("f1", "F1"),
    ("f2", "F2"),
    ("f3", "F3"),
    ("f4", "F4"),
    ("f5", "F5"),
    ("f6", "F6"),
    ("f7", "F7"),
    ("f8", "F8"),
    ("f9", "F9"),
    ("f10", "F10"),
    ("f11", "F11"),
    ("f12", "F12"),
    ("disabled", "Disabled"),
];

pub(crate) fn remap_err(msg: impl Into<String>) -> Error {
    Error::new("RemapError", msg).into_refusal()
}

pub(crate) fn button_source(button: &str) -> Option<&'static str> {
    BUTTONS.iter().find(|(b, _)| *b == button).map(|(_, s)| *s)
}

pub(crate) fn source_button(source: &str) -> Option<&'static str> {
    BUTTONS.iter().find(|(_, s)| *s == source).map(|(b, _)| *b)
}

pub(crate) fn is_valid_action(action: &str) -> bool {
    ACTION_LABELS.iter().any(|(id, _)| *id == action)
}

pub(crate) fn actions_json() -> Value {
    Value::Array(
        ACTION_LABELS
            .iter()
            .map(|(id, label)| json!({"id": id, "label": label}))
            .collect(),
    )
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RemapState {
    pub enabled: bool,
    pub desktop_action: String,
    pub page_action: String,
    pub baseline_profile: Option<String>,
    pub previous_actions: Option<HashMap<String, Option<String>>>,
}

impl Default for RemapState {
    fn default() -> Self {
        Self {
            enabled: false,
            desktop_action: "default".into(),
            page_action: "default".into(),
            baseline_profile: None,
            previous_actions: None,
        }
    }
}

impl RemapState {
    pub(crate) fn action(&self, button: &str) -> &str {
        if button == "desktop" {
            &self.desktop_action
        } else {
            &self.page_action
        }
    }

    pub(crate) fn sanitize(raw: &Value) -> Result<Self, Error> {
        let obj = raw.as_object();
        let mut state = Self::default();
        if let Some(map) = obj {
            state.enabled = map.get("enabled") == Some(&Value::Bool(true));
            for (button, _) in BUTTONS {
                let key = format!("{button}_action");
                if let Some(val) = map.get(&key).and_then(Value::as_str)
                    && is_valid_action(val)
                {
                    if button == "desktop" {
                        state.desktop_action = val.to_owned();
                    } else {
                        state.page_action = val.to_owned();
                    }
                }
            }
            if let Some(base) = map.get("baseline_profile").and_then(Value::as_str)
                && valid_profile(base)
            {
                state.baseline_profile = Some(base.to_owned());
            }
            // An enabled state without its exact restoration profile is unsafe.
            if state.enabled && state.baseline_profile.is_none() {
                state.enabled = false;
            }
            if let Some(prev) = map.get("previous_actions")
                && !prev.is_null()
            {
                let Some(prev_obj) = prev.as_object() else {
                    return Err(remap_err(
                        "The saved button transition is invalid; restoration data must be recovered first.",
                    ));
                };
                let keys_ok = prev_obj.len() == BUTTONS.len()
                    && BUTTONS.iter().all(|(b, _)| prev_obj.contains_key(*b));
                if !keys_ok {
                    return Err(remap_err(
                        "The saved button transition is invalid; restoration data must be recovered first.",
                    ));
                }
                let mut out = HashMap::with_capacity(BUTTONS.len());
                for (button, _) in BUTTONS {
                    match prev_obj.get(button) {
                        Some(Value::Null) => {
                            out.insert(button.to_owned(), None);
                        }
                        Some(Value::String(s)) if is_valid_action(s) => {
                            out.insert(button.to_owned(), Some(s.clone()));
                        }
                        _ => {
                            return Err(remap_err(
                                "The saved button transition is invalid; restoration data must be recovered first.",
                            ));
                        }
                    }
                }
                state.previous_actions = Some(out);
            }
        }
        Ok(state)
    }

    pub(crate) fn to_json(&self) -> Value {
        let prev = match &self.previous_actions {
            None => Value::Null,
            Some(map) => {
                let mut m = Map::new();
                for (button, _) in BUTTONS {
                    let val = map
                        .get(button)
                        .and_then(|v| v.as_deref())
                        .map(|s| Value::String(s.to_owned()))
                        .unwrap_or(Value::Null);
                    m.insert(button.to_owned(), val);
                }
                Value::Object(m)
            }
        };
        json!({
            "enabled": self.enabled,
            "desktop_action": self.desktop_action,
            "page_action": self.page_action,
            "baseline_profile": self.baseline_profile,
            "previous_actions": prev,
        })
    }
}

fn split_lines_keepends(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let bytes = s.as_bytes();
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\n' {
            out.push(&s[start..=i]);
            start = i + 1;
        }
        i += 1;
    }
    if start < bytes.len() {
        out.push(&s[start..]);
    }
    out
}

fn strip_eol(line: &str) -> &str {
    line.trim_end_matches(['\r', '\n'])
}

fn is_mapping_header(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("mapping:") else {
        return false;
    };
    let t = rest.trim();
    if t.is_empty() {
        return true;
    }
    t.strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .is_some_and(|inner| inner.trim().is_empty())
}

pub(crate) fn valid_profile(value: &str) -> bool {
    if value.is_empty() || value.contains('\0') || value.len() > MAX_PROFILE_BYTES {
        return false;
    }
    let mut has_version = false;
    let mut has_kind = false;
    let mut has_mapping = false;
    for raw in value.lines() {
        let line = raw.trim_end_matches('\r');
        if let Some(rest) = line.strip_prefix("version:")
            && rest.trim() == "1"
        {
            has_version = true;
        } else if let Some(rest) = line.strip_prefix("kind:")
            && rest.trim() == "DeviceProfile"
        {
            has_kind = true;
        } else if is_mapping_header(line) {
            has_mapping = true;
        }
    }
    has_version && has_kind && has_mapping
}

pub(crate) fn profile_name(profile: &str) -> String {
    for raw in profile.lines() {
        let line = raw.trim_end_matches('\r');
        if let Some(rest) = line.strip_prefix("name:") {
            return rest.trim().trim_matches([' ', '\'', '"']).to_owned();
        }
    }
    String::new()
}

pub(crate) fn mapping_blocks(profile: &str) -> Result<(String, Vec<String>), Error> {
    if !valid_profile(profile) {
        return Err(remap_err("Cannot safely edit this InputPlumber profile."));
    }
    let mut lines = split_lines_keepends(profile);
    let mapping_indexes: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, line)| is_mapping_header(strip_eol(line)))
        .map(|(i, _)| i)
        .collect();
    if mapping_indexes.len() != 1 {
        return Err(remap_err("Unexpected InputPlumber profile layout."));
    }
    let start = mapping_indexes[0];
    let mut body: Vec<&str> = lines[start + 1..].to_vec();
    if strip_eol(lines[start]) != "mapping:" {
        if body.iter().any(|l| !l.trim().is_empty()) {
            return Err(remap_err("Unexpected InputPlumber profile layout."));
        }
        lines[start] = "mapping:\n";
        body.clear();
    }
    let header: String = lines[..=start].concat();
    let starts: Vec<usize> = body
        .iter()
        .enumerate()
        .filter(|(_, line)| line.starts_with("- name:"))
        .map(|(i, _)| i)
        .collect();
    if !body.is_empty() && starts.is_empty() {
        return Err(remap_err(
            "InputPlumber profile mappings could not be identified.",
        ));
    }
    let mut blocks = Vec::with_capacity(starts.len());
    for (idx, &block_start) in starts.iter().enumerate() {
        let block_end = if idx + 1 < starts.len() {
            starts[idx + 1]
        } else {
            body.len()
        };
        blocks.push(body[block_start..block_end].concat());
    }
    Ok((header, blocks))
}

pub(crate) fn source_for_block(block: &str) -> Option<&'static str> {
    let lines: Vec<&str> = block.lines().map(|l| l.trim_end_matches('\r')).collect();
    for w in lines.windows(3) {
        if w[0] == "  source_event:"
            && w[1] == "    gamepad:"
            && let Some(rest) = w[2].strip_prefix("      button:")
        {
            match rest.trim() {
                "Keyboard" => return Some("Keyboard"),
                "QuickAccess2" => return Some("QuickAccess2"),
                _ => {}
            }
        }
    }
    None
}

pub(crate) fn action_events(
    button: &str,
    action: &str,
) -> Result<Vec<(&'static str, String)>, Error> {
    if button_source(button).is_none() || !is_valid_action(action) {
        return Err(Error::refusal("unsupported button action"));
    }
    let resolved = if action == "default" {
        if button == "desktop" {
            "keyboard"
        } else {
            "screenshot"
        }
    } else {
        action
    };
    if let Some(num) = resolved.strip_prefix('f')
        && let Ok(n) = num.parse::<u8>()
        && (1..=12).contains(&n)
        && num == n.to_string()
    {
        return Ok(vec![("keyboard", format!("KeyF{n}"))]);
    }
    let events: Vec<(&'static str, &str)> = match resolved {
        "keyboard" => vec![("gamepad", "Guide"), ("gamepad", "North")],
        "screenshot" => vec![("gamepad", "Screenshot")],
        "steam" => vec![("gamepad", "Guide")],
        "quick_access" => vec![("gamepad", "QuickAccess")],
        "zoom" => vec![("gamepad", "Guide"), ("gamepad", "LeftBumper")],
        "show_desktop" => vec![("keyboard", "KeyLeftMeta"), ("keyboard", "KeyD")],
        "alt_tab" => vec![("keyboard", "KeyLeftAlt"), ("keyboard", "KeyTab")],
        "escape" => vec![("keyboard", "KeyEsc")],
        "enter" => vec![("keyboard", "KeyEnter")],
        "page_up" => vec![("keyboard", "KeyPageUp")],
        "page_down" => vec![("keyboard", "KeyPageDown")],
        "insert" => vec![("keyboard", "KeyInsert")],
        "home" => vec![("keyboard", "KeyHome")],
        "end" => vec![("keyboard", "KeyEnd")],
        "left_click" => vec![("mouse", "Left")],
        "right_click" => vec![("mouse", "Right")],
        "disabled" => vec![],
        _ => return Err(Error::refusal("unsupported button action")),
    };
    Ok(events.into_iter().map(|(k, v)| (k, v.to_owned())).collect())
}

pub(crate) fn render_mapping(button: &str, action: &str) -> Result<String, Error> {
    let source =
        button_source(button).ok_or_else(|| Error::refusal("unsupported button action"))?;
    let label = if button == "desktop" {
        "Desktop"
    } else {
        "Page"
    };
    let mut out = format!(
        "- name: Companion {label}\n  source_event:\n    gamepad:\n      button: {source}\n  target_events:\n"
    );
    for (kind, value) in action_events(button, action)? {
        match kind {
            "gamepad" => {
                out.push_str("  - gamepad:\n      button: ");
                out.push_str(&value);
                out.push('\n');
            }
            "mouse" => {
                out.push_str("  - mouse:\n      button: ");
                out.push_str(&value);
                out.push('\n');
            }
            _ => {
                out.push_str("  - keyboard: ");
                out.push_str(&value);
                out.push('\n');
            }
        }
    }
    Ok(out)
}

pub(crate) fn events_for_block(block: &str) -> Option<Vec<(String, String)>> {
    let lines: Vec<&str> = block.lines().map(|l| l.trim_end_matches('\r')).collect();
    let start = lines.iter().position(|line| {
        if let Some(rest) = line.strip_prefix("  target_events:") {
            let t = rest.trim();
            t.is_empty() || t == "[]"
        } else {
            false
        }
    })?;
    let tail = &lines[start + 1..];
    let mut events = Vec::new();
    let mut idx = 0;
    while idx < tail.len() {
        let line = tail[idx];
        if let Some(rest) = line.strip_prefix("  - gamepad:")
            && rest.trim().is_empty()
        {
            if idx + 1 >= tail.len() {
                return None;
            }
            let btn = parse_button_line(tail[idx + 1])?;
            events.push(("gamepad".to_owned(), btn.to_owned()));
            idx += 2;
            continue;
        }
        if let Some(rest) = line.strip_prefix("  - mouse:")
            && rest.trim().is_empty()
        {
            if idx + 1 >= tail.len() {
                return None;
            }
            let btn = parse_button_line(tail[idx + 1])?;
            events.push(("mouse".to_owned(), btn.to_owned()));
            idx += 2;
            continue;
        }
        if let Some(rest) = line.strip_prefix("  - keyboard:") {
            let key = rest.trim();
            if key.is_empty() || key.contains(char::is_whitespace) {
                return None;
            }
            events.push(("keyboard".to_owned(), key.to_owned()));
            idx += 1;
            continue;
        }
        if !line.trim().is_empty() {
            return None;
        }
        idx += 1;
    }
    Some(events)
}

// deliberate: no random test of its own, `events_for_block` feeds it every line of a random mapping
fn parse_button_line(line: &str) -> Option<&str> {
    let rest = line.strip_prefix("      button:")?;
    let val = rest.trim();
    if val.is_empty() || val.contains(char::is_whitespace) {
        return None;
    }
    Some(val)
}

pub(crate) fn expected_mapping(
    state: &RemapState,
    button: &str,
    action_override: Option<&str>,
) -> Result<Option<String>, Error> {
    let action = action_override.unwrap_or_else(|| state.action(button));
    if action != "default" {
        return render_mapping(button, action).map(Some);
    }
    let baseline = state.baseline_profile.as_deref().unwrap_or("");
    let (_, blocks) = mapping_blocks(baseline)?;
    let source = button_source(button).ok_or_else(|| Error::refusal("unsupported button"))?;
    let originals: Vec<String> = blocks
        .into_iter()
        .filter(|b| source_for_block(b) == Some(source))
        .collect();
    if originals.len() > 1 {
        return Err(remap_err(
            "The original profile contains ambiguous dedicated-button mappings.",
        ));
    }
    Ok(originals.into_iter().next())
}

pub(crate) fn mapping_matches(actual: Option<&str>, expected: Option<&str>) -> bool {
    match (actual, expected) {
        (None, None) => true,
        (Some(a), Some(e)) => {
            if let Some(events) = events_for_block(e) {
                events_for_block(a) == Some(events)
            } else {
                a.replace("\r\n", "\n").trim() == e.replace("\r\n", "\n").trim()
            }
        }
        _ => false,
    }
}

fn name_field(header: &str) -> Result<(usize, usize), Error> {
    let lines = split_lines_keepends(header);
    let starts: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, l)| l.starts_with("name:"))
        .map(|(i, _)| i)
        .collect();
    if starts.len() != 1 {
        return Err(remap_err("The profile must contain one top-level name."));
    }
    let start = starts[0];
    let mut end = start + 1;
    while end < lines.len() {
        let l = lines[end];
        let cont = l.trim().is_empty()
            || l.chars().next().is_some_and(char::is_whitespace)
            || l.starts_with('#');
        if !cont {
            break;
        }
        end += 1;
    }
    Ok((start, end))
}

pub(crate) fn replace_name(header: &str, name_header: &str) -> Result<String, Error> {
    let lines = split_lines_keepends(header);
    let (start, end) = name_field(header)?;
    let source = split_lines_keepends(name_header);
    let (first, last) = name_field(name_header)?;
    let mut replacement: String = source[first..last].concat();
    if !replacement.ends_with('\n') {
        replacement.push('\n');
    }
    let mut out = String::new();
    for l in &lines[..start] {
        out.push_str(l);
    }
    out.push_str(&replacement);
    for l in &lines[end..] {
        out.push_str(l);
    }
    Ok(out)
}

pub(crate) fn join_profile(mut header: String, blocks: &[String]) -> Result<String, Error> {
    if blocks.is_empty() {
        let mut rebuilt = String::with_capacity(header.len() + 3);
        for line in split_lines_keepends(&header) {
            let trimmed = strip_eol(line);
            if let Some(rest) = trimmed.strip_prefix("mapping:")
                && rest.chars().all(|c| c == ' ' || c == '\t')
            {
                rebuilt.push_str("mapping: []");
                if line.ends_with("\r\n") {
                    rebuilt.push_str("\r\n");
                } else if line.ends_with('\n') {
                    rebuilt.push('\n');
                }
            } else {
                rebuilt.push_str(line);
            }
        }
        header = rebuilt;
    }
    let mut result = String::new();
    for part in std::iter::once(&header).chain(blocks.iter()) {
        result.push_str(part);
        if !part.ends_with('\n') {
            result.push('\n');
        }
    }
    if result.len() > MAX_PROFILE_BYTES {
        return Err(remap_err(
            "The resulting InputPlumber profile is too large.",
        ));
    }
    Ok(result)
}

pub(crate) fn by_source(blocks: &[String]) -> Result<HashMap<&'static str, String>, Error> {
    let mut found = HashMap::new();
    for block in blocks {
        if let Some(source) = source_for_block(block) {
            if found.contains_key(source) {
                return Err(remap_err(
                    "The active profile contains ambiguous dedicated-button mappings.",
                ));
            }
            found.insert(source, block.clone());
        }
    }
    Ok(found)
}

pub(crate) fn build_profile(base_profile: &str, state: &RemapState) -> Result<String, Error> {
    let (header, blocks) = mapping_blocks(base_profile)?;
    let _ = by_source(&blocks)?;
    let mut replacements: HashMap<&'static str, Option<String>> = HashMap::new();
    for (button, source) in BUTTONS {
        replacements.insert(source, expected_mapping(state, button, None)?);
    }
    let mut output_blocks = Vec::new();
    let mut replaced: HashSet<&'static str> = HashSet::new();
    for block in blocks {
        if let Some(source) = source_for_block(&block)
            && replacements.contains_key(source)
        {
            if let Some(Some(rep)) = replacements.get(source) {
                output_blocks.push(rep.clone());
            }
            replaced.insert(source);
        } else {
            output_blocks.push(block);
        }
    }
    for (_, source) in BUTTONS {
        if !replaced.contains(source)
            && let Some(Some(rep)) = replacements.get(source)
        {
            output_blocks.push(rep.clone());
        }
    }
    let header = replace_name(&header, &format!("name: {PROFILE_NAME}\n"))?;
    join_profile(header, &output_blocks)
}

pub(crate) fn profile_matches(profile: &str, state: &RemapState) -> bool {
    if profile_name(profile) != PROFILE_NAME {
        return false;
    }
    let Ok((_, blocks)) = mapping_blocks(profile) else {
        return false;
    };
    let Ok(found) = by_source(&blocks) else {
        return false;
    };
    for (button, source) in BUTTONS {
        let Ok(exp) = expected_mapping(state, button, None) else {
            return false;
        };
        if !mapping_matches(found.get(source).map(String::as_str), exp.as_deref()) {
            return false;
        }
    }
    true
}

pub(crate) fn owned_actions(state: &RemapState, button: &str) -> Vec<String> {
    let mut actions = vec![state.action(button).to_owned()];
    if let Some(prev) = state
        .previous_actions
        .as_ref()
        .and_then(|m| m.get(button))
        .and_then(|v| v.as_deref())
        && !actions.iter().any(|a| a == prev)
    {
        actions.push(prev.to_owned());
    }
    actions
}

pub(crate) fn previous_actions(
    current: &str,
    state: &RemapState,
) -> Result<HashMap<String, Option<String>>, Error> {
    let mut result: HashMap<String, Option<String>> = BUTTONS
        .iter()
        .map(|(b, _)| ((*b).to_owned(), None))
        .collect();
    if !state.enabled || profile_name(current) != PROFILE_NAME {
        return Ok(result);
    }
    let (_, blocks) = mapping_blocks(current)?;
    let found = by_source(&blocks)?;
    for (button, source) in BUTTONS {
        let actual = found.get(source).map(String::as_str);
        let mut matched = None;
        for action in owned_actions(state, button) {
            let exp = expected_mapping(state, button, Some(&action))?;
            if mapping_matches(actual, exp.as_deref()) {
                matched = Some(action);
                break;
            }
        }
        result.insert(button.to_owned(), matched);
    }
    Ok(result)
}

pub(crate) fn restore_confirmed(restored: &str, desired: &str) -> bool {
    if restored == desired {
        return true;
    }
    if profile_name(restored) != profile_name(desired) {
        return false;
    }
    let Ok((_, got)) = mapping_blocks(restored) else {
        return false;
    };
    let Ok((_, want)) = mapping_blocks(desired) else {
        return false;
    };
    got.len() == want.len()
        && got
            .iter()
            .zip(want.iter())
            .all(|(a, b)| mapping_matches(Some(a.as_str()), Some(b.as_str())))
}
