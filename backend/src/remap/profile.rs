// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! Pure InputPlumber YAML profile parsing, editing and semantic comparison.

use std::collections::{BTreeMap, HashMap};

use dk::Error;
use serde_json::{Map, Value, json};

use super::macros::{Macro, Macros};
use crate::core::active_app::{DEFAULT_APP, app_id};

pub(crate) const MAX_PROFILE_BYTES: usize = 128 * 1024;
const MAX_GAMES: usize = 512;
pub(crate) const PROFILE_NAME: &str = "Legion Go 2 Companion Buttons";

/// Each button: its id, InputPlumber's name for it and the one in our mapping.
pub(crate) const BUTTONS: [(&str, &str, &str); 4] = [
    ("desktop", "Keyboard", "Desktop"),
    ("page", "QuickAccess2", "Page"),
    ("m1", "LeftStickTouch", "M1"),
    ("m2", "RightStickTouch", "M2"),
];

/// The name of every macro: the profile is the same whatever it types.
pub(crate) const MACRO: &str = "macro";

pub(crate) const ACTION_LABELS: [(&str, &str); 33] = [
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
    ("tab", "Tab"),
    ("page_up", "Page Up"),
    ("page_down", "Page Down"),
    ("insert", "Insert"),
    ("home", "Home"),
    ("end", "End"),
    ("left_click", "Left mouse click"),
    ("right_click", "Right mouse click"),
    ("middle_click", "Middle mouse click"),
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
    (MACRO, "Macro"),
    ("disabled", "Disabled"),
];

pub(crate) fn remap_err(msg: impl Into<String>) -> Error {
    Error::new("RemapError", msg).into_refusal()
}

/// The button with this id.
pub(crate) fn button_id(id: &str) -> Option<&'static str> {
    BUTTONS.iter().find(|(b, ..)| *b == id).map(|(b, ..)| *b)
}

pub(crate) fn source_button(source: &str) -> Option<&'static str> {
    BUTTONS.iter().find(|(_, s, _)| *s == source).map(|b| b.0)
}

/// Whether 3.0.0 knows the button. Its choice is in `state`, which 3.0.0 reads only with exactly these two; the
/// others are in `extras`.
fn in_state(button: &str) -> bool {
    matches!(button, "desktop" | "page")
}

/// Whether 3.0.0 reads this in `previous_actions`; one action it does not know makes it refuse all of `state`.
fn previous_in_state(button: &str, action: &str) -> bool {
    in_state(button) && !matches!(action, "tab" | "middle_click" | MACRO)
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

/// What a button does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    /// One of [`ACTION_LABELS`], never [`MACRO`].
    Named(String),
    Macro(Macro),
}

impl Action {
    pub(crate) fn name(&self) -> &str {
        match self {
            Self::Named(name) => name,
            Self::Macro(_) => MACRO,
        }
    }

    /// From the panel or the file. A macro without its keys is none.
    pub(crate) fn read(value: &Value) -> Result<Self, Error> {
        match value {
            Value::Object(_) => Macro::read(value).map(Self::Macro),
            Value::String(name) if is_valid_action(name) && name != MACRO => {
                Ok(Self::Named(name.clone()))
            }
            _ => Err(remap_err("Unsupported button or action.")),
        }
    }

    fn to_json(&self) -> Value {
        match self {
            Self::Named(name) => json!(name),
            Self::Macro(keys) => keys.to_json(),
        }
    }
}

type Actions = BTreeMap<&'static str, Action>;

fn saved_actions(actions: &Actions) -> Value {
    let saved = actions.iter();
    saved.map(|(button, a)| (*button, a.to_json())).collect()
}

/// The buttons of one game.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct GameButtons {
    /// False: kept for later, the game uses the global ones.
    pub active: bool,
    /// By button; one that is missing has the global action.
    pub actions: Actions,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct RemapState {
    pub enabled: bool,
    /// The global ones, by button; one that is missing has `default`.
    pub actions: Actions,
    /// By app id.
    pub games: BTreeMap<String, GameButtons>,
    /// The running game, "" for none. Not saved.
    pub game: String,
    /// The profile to give back; also with `enabled` false while a pressed button holds that back.
    pub baseline_profile: Option<String>,
    /// What was active before a change that is not confirmed yet.
    pub previous_actions: Option<BTreeMap<&'static str, String>>,
}

impl RemapState {
    /// The running game when it uses its own buttons, else "".
    pub(crate) fn scope(&self) -> &str {
        match self.games.get(&self.game) {
            Some(own) if own.active => &self.game,
            _ => "",
        }
    }

    fn global(&self, button: &str) -> &str {
        self.actions.get(button).map_or("default", Action::name)
    }

    /// `None`: Default.
    fn chosen(&self, button: &str) -> Option<&Action> {
        let own = self.games.get(self.scope());
        own.and_then(|own| own.actions.get(button))
            .or_else(|| self.actions.get(button))
    }

    /// The action that counts now: the running game's or the global one.
    pub(crate) fn action(&self, button: &str) -> &str {
        self.chosen(button).map_or("default", Action::name)
    }

    /// The macros that count now.
    pub(crate) fn macros(&self) -> Macros {
        let own = BUTTONS
            .into_iter()
            .filter_map(|(button, ..)| match self.chosen(button)? {
                Action::Macro(keys) => Some((button, keys.clone())),
                Action::Named(_) => None,
            });
        own.collect()
    }

    /// Change what [`RemapState::action`] reads.
    pub(crate) fn set_action(&mut self, button: &'static str, action: Action) {
        let scope = self.scope().to_owned();
        if let Some(own) = self.games.get_mut(&scope) {
            own.actions.insert(button, action);
        } else if action.name() == "default" {
            self.actions.remove(button);
        } else {
            self.actions.insert(button, action);
        }
    }

    /// Whether the running game uses its own buttons; the first time they are those it had until now.
    pub(crate) fn set_per_game(&mut self, on: bool) -> Result<(), Error> {
        let known = self.games.contains_key(&self.game);
        if on && !known {
            if self.games.len() >= MAX_GAMES {
                return Err(remap_err(
                    "The limit of games with their own buttons has been reached.",
                ));
            }
            let actions = BUTTONS.map(|(button, ..)| {
                let global = self.actions.get(button).cloned();
                (
                    button,
                    global.unwrap_or(Action::Named("default".to_owned())),
                )
            });
            let actions = actions.into();
            let own = GameButtons {
                active: on,
                actions,
            };
            self.games.insert(self.game.clone(), own);
        } else if let Some(own) = self.games.get_mut(&self.game) {
            own.active = on;
        }
        Ok(())
    }

    /// From the saved `state` and `extras`. Nothing in `extras` is an error: a bad entry is left out alone.
    pub(crate) fn sanitize(raw: &Value, extras: &Value) -> Result<Self, Error> {
        let mut state = Self::default();
        if let Some(map) = raw.as_object() {
            state.enabled = map.get("enabled") == Some(&Value::Bool(true));
            for (button, ..) in BUTTONS.into_iter().filter(|b| in_state(b.0)) {
                if let Some(Ok(action @ Action::Named(_))) =
                    map.get(&format!("{button}_action")).map(Action::read)
                {
                    state.set_action(button, action);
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
                state.previous_actions = Some(saved_previous(prev).ok_or_else(|| {
                    remap_err(
                        "The saved button transition is invalid; restoration data must be recovered first.",
                    )
                })?);
            }
        }
        for (button, ..) in BUTTONS {
            // of Desktop and Page only a macro, which `state` has as Default; a choice made in 3.0.0 counts more
            if let Ok(action) = Action::read(&extras["buttons"][button])
                && (!in_state(button)
                    || action.name() == MACRO && state.global(button) == "default")
            {
                state.set_action(button, action);
            }
            let previous = extras["previous"][button].as_str();
            if let Some(action) = previous.filter(|action| is_valid_action(action)) {
                let previous = state.previous_actions.get_or_insert_default();
                previous.entry(button).or_insert(action.to_owned());
            }
        }
        for (id, saved) in extras["games"].as_object().into_iter().flatten() {
            if id == DEFAULT_APP || app_id(&json!(id)).is_none() || !saved.is_object() {
                continue;
            }
            let actions = BUTTONS.into_iter().filter_map(|(button, ..)| {
                Some((button, Action::read(&saved["buttons"][button]).ok()?))
            });
            let own = GameButtons {
                active: saved["active"] == true,
                actions: actions.collect(),
            };
            state.games.insert(id.clone(), own);
        }
        Ok(state)
    }

    /// `state` as 3.0.0 reads it.
    pub(crate) fn to_json(&self) -> Value {
        let previous = self.previous_actions.as_ref().map(|previous| {
            let known = |button| {
                previous
                    .get(button)
                    .filter(|a| previous_in_state(button, a))
            };
            json!({"desktop": known("desktop"), "page": known("page")})
        });
        let known = |button| match self.global(button) {
            MACRO => "default",
            action => action,
        };
        json!({
            "enabled": self.enabled,
            "desktop_action": known("desktop"),
            "page_action": known("page"),
            "baseline_profile": self.baseline_profile,
            "previous_actions": previous,
        })
    }

    /// The keys of `extras` that are ours to write.
    pub(crate) fn extras_json(&self) -> Map<String, Value> {
        let mut buttons = self.actions.clone();
        buttons.retain(|button, action| !in_state(button) || action.name() == MACRO);
        let mut previous = self.previous_actions.clone().unwrap_or_default();
        previous.retain(|button, action| !previous_in_state(button, action));
        let games = self.games.iter().map(|(id, own)| {
            let own = json!({"active": own.active, "buttons": saved_actions(&own.actions)});
            (id.clone(), own)
        });
        Map::from_iter([
            ("buttons".to_owned(), saved_actions(&buttons)),
            ("games".to_owned(), games.collect()),
            ("previous".to_owned(), json!(previous)),
        ])
    }
}

/// Exactly the two buttons of 3.0.0, each with an action or null.
fn saved_previous(saved: &Value) -> Option<BTreeMap<&'static str, String>> {
    let saved = saved.as_object().filter(|saved| saved.len() == 2)?;
    let mut previous = BTreeMap::new();
    for (button, ..) in BUTTONS.into_iter().filter(|b| in_state(b.0)) {
        match saved.get(button)? {
            Value::Null => {}
            Value::String(action) if is_valid_action(action) => {
                previous.insert(button, action.clone());
            }
            _ => return None,
        }
    }
    Some(previous)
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
            let known = BUTTONS.iter().find(|(_, source, _)| *source == rest.trim());
            if let Some((_, source, _)) = known {
                return Some(source);
            }
        }
    }
    None
}

pub(crate) fn action_events(
    button: &str,
    action: &str,
) -> Result<Vec<(&'static str, String)>, Error> {
    if button_id(button).is_none() || !is_valid_action(action) {
        return Err(Error::refusal("unsupported button action"));
    }
    let resolved = match (button, action) {
        ("desktop", "default") => "keyboard",
        ("page", "default") => "screenshot",
        _ => action,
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
        "tab" => vec![("keyboard", "KeyTab")],
        "page_up" => vec![("keyboard", "KeyPageUp")],
        "page_down" => vec![("keyboard", "KeyPageDown")],
        "insert" => vec![("keyboard", "KeyInsert")],
        "home" => vec![("keyboard", "KeyHome")],
        "end" => vec![("keyboard", "KeyEnd")],
        "left_click" => vec![("mouse", "Left")],
        "right_click" => vec![("mouse", "Right")],
        "middle_click" => vec![("mouse", "Middle")],
        MACRO => return Ok(vec![("dbus", format!("companion_{button}"))]),
        "disabled" => vec![],
        _ => return Err(Error::refusal("unsupported button action")),
    };
    Ok(events.into_iter().map(|(k, v)| (k, v.to_owned())).collect())
}

pub(crate) fn render_mapping(button: &str, action: &str) -> Result<String, Error> {
    let (_, source, label) = BUTTONS
        .into_iter()
        .find(|(b, ..)| *b == button)
        .ok_or_else(|| Error::refusal("unsupported button action"))?;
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
            _ => out.push_str(&format!("  - {kind}: {value}\n")),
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
        let named = ["keyboard", "dbus"].into_iter().find_map(|kind| {
            let rest = line.strip_prefix("  - ")?.strip_prefix(kind)?;
            Some((kind, rest.strip_prefix(':')?.trim()))
        });
        if let Some((kind, value)) = named {
            if value.is_empty() || value.contains(char::is_whitespace) {
                return None;
            }
            events.push((kind.to_owned(), value.to_owned()));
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

/// The mappings of a button that has this action: ours, or for `default` those of the original profile.
pub(crate) fn expected_blocks(
    state: &RemapState,
    button: &str,
    action: &str,
) -> Result<Vec<String>, Error> {
    if action != "default" {
        return Ok(vec![render_mapping(button, action)?]);
    }
    let baseline = state.baseline_profile.as_deref().unwrap_or("");
    let (_, blocks) = mapping_blocks(baseline)?;
    let originals = Vec::from_iter(
        blocks
            .into_iter()
            .filter(|b| source_for_block(b).and_then(source_button) == Some(button)),
    );
    if originals.len() > 1 && in_state(button) {
        return Err(remap_err(
            "The original profile contains ambiguous dedicated-button mappings.",
        ));
    }
    Ok(originals)
}

/// The mappings a button is to have in place of `now`. M1 and M2 without an action keep what others gave them; only a
/// mapping we made before goes.
fn wanted_blocks(state: &RemapState, button: &str, now: &[String]) -> Result<Vec<String>, Error> {
    let action = state.action(button);
    if action == "default" && !in_state(button) {
        let mut made = owned_actions(state, button);
        made.retain(|action| *action != "default");
        let made = made
            .into_iter()
            .map(|action| render_mapping(button, action));
        let made = made.collect::<Result<Vec<_>, _>>()?;
        let ours = |block: &String| made.iter().any(|made| mapping_matches(block, made));
        if !now.iter().any(ours) {
            return Ok(now.to_vec());
        }
    }
    expected_blocks(state, button, action)
}

pub(crate) fn mapping_matches(actual: &str, expected: &str) -> bool {
    match events_for_block(expected) {
        Some(events) => events_for_block(actual) == Some(events),
        None => actual.replace("\r\n", "\n").trim() == expected.replace("\r\n", "\n").trim(),
    }
}

fn blocks_match(actual: &[String], expected: &[String]) -> bool {
    let mut pairs = actual.iter().zip(expected);
    actual.len() == expected.len() && pairs.all(|(a, e)| mapping_matches(a, e))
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

/// The mappings of each button.
fn by_source(blocks: &[String]) -> Result<HashMap<&'static str, Vec<String>>, Error> {
    let mut found: HashMap<&'static str, Vec<String>> = HashMap::new();
    for block in blocks {
        if let Some(button) = source_for_block(block).and_then(source_button) {
            let own = found.entry(button).or_default();
            if !own.is_empty() && in_state(button) {
                return Err(remap_err(
                    "The active profile contains ambiguous dedicated-button mappings.",
                ));
            }
            own.push(block.clone());
        }
    }
    Ok(found)
}

pub(crate) fn build_profile(base_profile: &str, state: &RemapState) -> Result<String, Error> {
    let (header, blocks) = mapping_blocks(base_profile)?;
    let mut mappings = by_source(&blocks)?;
    for (button, ..) in BUTTONS {
        let now = mappings.remove(button).unwrap_or_default();
        mappings.insert(button, wanted_blocks(state, button, &now)?);
    }
    let mut output_blocks = Vec::new();
    for block in blocks {
        match source_for_block(&block).and_then(source_button) {
            // all of them in the place of the first
            Some(button) => output_blocks.extend(mappings.remove(button).unwrap_or_default()),
            None => output_blocks.push(block),
        }
    }
    for (button, ..) in BUTTONS {
        output_blocks.extend(mappings.remove(button).unwrap_or_default());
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
    BUTTONS.iter().all(|(button, ..)| {
        let now = found.get(button).map_or(&[][..], Vec::as_slice);
        wanted_blocks(state, button, now).is_ok_and(|wanted| blocks_match(now, &wanted))
    })
}

/// Every action a mapping of ours can have, the one that counts now first. Those of all games: after a crash, or a
/// stay on 3.0.0, nobody knows for which one the active profile was made.
pub(crate) fn owned_actions<'a>(state: &'a RemapState, button: &str) -> Vec<&'a str> {
    let mut actions = vec![state.action(button)];
    let previous = state.previous_actions.iter().filter_map(|p| p.get(button));
    let games = state.games.values().filter_map(|g| g.actions.get(button));
    let more = previous.map(String::as_str).chain(games.map(Action::name));
    for action in std::iter::once(state.global(button)).chain(more) {
        if !actions.contains(&action) {
            actions.push(action);
        }
    }
    actions
}

/// The action each button has in the active profile, where it is one of ours.
pub(crate) fn previous_actions(
    current: &str,
    state: &RemapState,
) -> Result<BTreeMap<&'static str, String>, Error> {
    let mut result = BTreeMap::new();
    // turned off but not given back yet, it is still ours
    if state.baseline_profile.is_none() || profile_name(current) != PROFILE_NAME {
        return Ok(result);
    }
    let (_, blocks) = mapping_blocks(current)?;
    let found = by_source(&blocks)?;
    for (button, ..) in BUTTONS {
        let now = found.get(button).map_or(&[][..], Vec::as_slice);
        for action in owned_actions(state, button) {
            if blocks_match(now, &expected_blocks(state, button, action)?) {
                result.insert(button, action.to_owned());
                break;
            }
        }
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
    blocks_match(&got, &want)
}
