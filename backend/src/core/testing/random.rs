// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! Random outside data: any JSON, and the two ways a good file, answer or packet goes bad.

use dk::{Map, Value, json};
use proptest::prelude::*;
use proptest::sample::Index;

/// So many cases, and no file with the failed ones: a failure prints its input.
pub fn cases(count: u32) -> ProptestConfig {
    ProptestConfig {
        cases: count,
        failure_persistence: None,
        ..ProptestConfig::default()
    }
}

/// Any JSON, with the numbers at the ends of their types.
pub fn any_json() -> impl Strategy<Value = Value> {
    let leaf = prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::from),
        any::<i64>().prop_map(Value::from),
        prop::sample::select(vec![i64::MIN, -1, 0, 1, i64::MAX]).prop_map(Value::from),
        any::<u64>().prop_map(Value::from),
        (-1e300..1e300).prop_map(|n: f64| json!(n)),
        ".{0,12}".prop_map(Value::from),
    ];
    leaf.prop_recursive(2, 16, 4, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..4).prop_map(Value::from),
            prop::collection::vec((".{0,8}", inner), 0..4)
                .prop_map(|pairs| Value::Object(Map::from_iter(pairs))),
        ]
    })
}

/// Data that ended early, had bytes replaced, or both.
#[derive(Clone, Debug)]
pub struct Damage {
    cut: Option<Index>,
    bytes: Vec<(Index, u8)>,
}

pub fn damage() -> impl Strategy<Value = Damage> {
    let bytes = prop::collection::vec(any::<(Index, u8)>(), 0..4);
    (any::<Option<Index>>(), bytes).prop_map(|(cut, bytes)| Damage { cut, bytes })
}

impl Damage {
    pub fn of(&self, data: &[u8]) -> Vec<u8> {
        let mut data = data.to_vec();
        if let Some(cut) = &self.cut {
            data.truncate(cut.index(data.len() + 1));
        }
        for (at, byte) in &self.bytes {
            if !data.is_empty() {
                let at = at.index(data.len());
                data[at] = *byte;
            }
        }
        data
    }

    pub fn text(&self, text: &str) -> String {
        String::from_utf8_lossy(&self.of(text.as_bytes())).into_owned()
    }
}

/// One entry of an object that is gone (`None`) or holds something else.
pub fn with_other(mut object: Value, which: &Index, other: Option<Value>) -> (String, Value) {
    let map = object.as_object_mut().unwrap();
    let key = map.keys().nth(which.index(map.len())).unwrap().clone();
    match other {
        Some(other) => map.insert(key.clone(), other),
        None => map.shift_remove(&key),
    };
    (key, object)
}
