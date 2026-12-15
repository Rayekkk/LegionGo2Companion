# Backend comparison with Legion Go 2 Companion 2.5.0

Plain functions are compared by `tests/vectors.py`, which asks 2.5.0 and writes `backend/src/testdata/vectors.json` for
the Rust tests:

```sh
git archive 2.5.0 | tar -x -C /tmp/companion-2.5.0
python3.14 tests/vectors.py /tmp/companion-2.5.0
```

Errors of 2.5.0 that are fixed, each with the test that fails on its behaviour:

| What 2.5.0 did | Now | Test |
|---|---|---|
| A stop waited for running calls, also a Wi-Fi band change of up to a minute, before any module put its hardware back; Decky ended it after 5 s. | Every module stops after its own call only, the fan first; 4 s for all. | `a_running_wifi_change_holds_back_no_other_module`, `a_change_that_listens_to_the_stop_is_unloaded_in_time`, `a_restore_cut_short_is_done_at_the_next_start` |
| After an update every page waited until the Wi-Fi band policy was back; switching one module held back all others. | Only the module itself waits. | `bringing_choices_back_holds_back_only_its_module`, `a_slow_switch_holds_back_only_its_module` |
| One damaged settings file on a full or failing disk kept the whole plugin from loading. | The good copy is used from memory; without one only that module says why. | `a_full_disk_does_not_stop_a_store_with_a_good_copy`, `an_unreadable_file_fails_only_until_it_can_be_read` |
| The log lost the fields `modules`, `seconds`, `attempts`, `starting` and `not_applicable`. | They are written; an unknown field does not compile. | `the_fields_that_name_modules_and_times_are_written`, `a_running_wifi_change_holds_back_no_other_module` |
| Disabling or uninstalling the Battery module during a charging-mode conflict failed and left it stuck in `pending`, with reset unavailable. | Releasing in a conflict clears it with `Standard`, restores the baseline and gives up ownership. | `release_in_mode_conflict_clears_conflict_and_restores_baseline`, `uninstall_in_mode_conflict_clears_conflict_and_keeps_choice` |
| On Go 1 and Go S a charging-mode conflict hid the Battery module as inapplicable, removing the reset button. | A mode conflict keeps the module visible so the reason and reset action remain reachable. | `applicable_stays_true_on_go1_and_gos_during_mode_conflict` |

Differences that are intended:

- Errors in the log have no traceback locations; the runtime record has no `python` field.
- Module choices that cannot be read (not only damaged ones) keep every module off until the next start.
