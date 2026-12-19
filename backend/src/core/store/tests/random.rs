// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! Settings files and journals, with random data.

use proptest::prelude::*;

use super::*;
use crate::core::testing::random::{any_json, cases, damage};

proptest! {
    #![proptest_config(cases(48))]

    #[test]
    fn what_was_saved_is_read_and_a_damaged_file_gives_the_good_copy(
        first in any_json(), second in any_json(), damage in damage(), key in "[a-z]{1,8}"
    ) {
        let root = Scratch::new();
        let (store, _) = open(&root);
        // a JSON text does not tell -0.0 and other ends of a float apart from what it writes: compare what is read
        for value in [&first, &second] {
            store.set(&key, value.clone()).unwrap();
            store.commit().unwrap();
        }
        let saved = store.all().unwrap();
        let again = open(&root).0;
        prop_assert_eq!(again.all().unwrap(), saved.clone());
        prop_assert!(again.lost().is_none());

        let good = std::fs::read(root.0.join(FILE)).unwrap();
        let damaged = damage.of(&good);
        std::fs::write(root.0.join(FILE), &damaged).unwrap();
        let object = serde_json::from_slice::<Object>(&damaged).ok();
        let direct = load_object(&root.0.join(FILE));
        let (store, _) = open(&root);
        let read = store.all().unwrap();
        match object {
            // damage inside a text or a number can leave valid JSON
            Some(object) if direct.is_ok() => prop_assert_eq!(read, object),
            _ => {
                assert_eq!(direct.unwrap_err().name(), CORRUPT);
                prop_assert_eq!(read, saved);
            }
        }
        prop_assert!(store.lost().is_none());
    }

    /// Without a copy, anything that is no object is lost settings, not a first install.
    #[test]
    fn a_file_of_anything_is_read_or_lost(content in prop::collection::vec(any::<u8>(), 0..60), any in any_json()) {
        let root = Scratch::new();
        root.write(FILE, "");
        for content in [content, any.to_string().into_bytes()] {
            std::fs::write(root.0.join(FILE), &content).unwrap();
            let object = serde_json::from_slice::<Object>(&content).ok();
            let (store, _) = open(&root);
            prop_assert_eq!(store.lost().is_none(), object.is_some());
            prop_assert_eq!(store.all().unwrap(), object.unwrap_or_default());
            let _ = std::fs::remove_file(root.0.join(GOOD));
        }
    }

    #[test]
    fn a_journal_is_written_and_read_the_same(any in any_json()) {
        let root = Scratch::new();
        let diag = env(&root).diag;
        let path = root.0.join("state/journal.json");
        prop_assert_eq!(load_object(&path).unwrap(), None);
        let journal = Object::from_iter([("phase".to_owned(), json!("pending")), ("any".to_owned(), any)]);
        let strict = Replace { strict_sync: true, ..Replace::default() };
        write_object(&diag, &path, &journal, strict).unwrap();
        prop_assert_eq!(load_object(&path).unwrap(), Some(journal));
    }
}
