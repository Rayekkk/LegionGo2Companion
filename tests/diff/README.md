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
| An out-of-range controller profile (`EINVAL` on `profile`/`effect`/`speed`) prevented enabling RGB control and blocked restoring the original state. | Enabling control seeds profile 3 on `EINVAL` before taking the snapshot; restoring a saved original no longer requires reading the current state. | `enabling_control_with_out_of_range_profile_seeds_profile_3_and_succeeds`, `restore_original_succeeds_when_current_profile_is_unreadable` |
| A failed power-button LED reconcile left the status error empty or stale, and successful RGB changes did not clear old errors until the next drift tick. | Ring and power-button errors are tracked separately, set on failed power writes, and cleared immediately by confirmed changes or reads. | `reconcile_power_led_write_failure_sets_power_error_and_successful_change_clears_it` |
| The 6-second active-app heartbeat wrote all five vibration attributes unconditionally whenever the last apply was unconfirmed, bypassing drift backoff and buzzing sleeping pads. | A heartbeat without an app or profile change only renews the lease; real app changes apply with `verify` so matching attributes are skipped. | `heartbeat_without_app_or_profile_change_never_writes_even_when_unconfirmed`, `app_change_applies_with_verify_and_skips_matching_attributes` |
| Capturing the vibration baseline used a single read and permanently stored `{}` on error, losing the pre-plugin values on future restores. | Baseline capture uses `settled_read`, keeps `pending` on failure and blocks the first write until it succeeds. | `baseline_capture_uses_settled_read_and_blocks_first_write_on_error` |
| Swapping to a display with DisplayID and no CTA luminance (or an unreadable/unsafe EDID) left stale `edid_patched: true` and old peak nits in the display state. | Every EDID pass recomputes `edid_patched` and `edid_game_nits` from scratch, resetting them to `false` and `0.0` on any non-applied outcome. | `swapping_to_sdr_monitor_with_displayid_resets_patched_and_nits` |
| Restoring the EDID on a fresh process did not load the saved backup or discover the EDID path on its own, reporting success while leaving the EDID trimmed. | Restore loads the backup and discovers the EDID path itself (gamescope atom or pending record) and refuses to report restored when a backup exists without a path. | `withdraw_on_fresh_process_loads_backup_and_path_and_restores_edid` |
| When InputPlumber lost the controller a second time within the 10-minute spacing window, the check dropped it without scheduling a retry when the spacing expired. | A spacing-limited check schedules a follow-up check right at the end of the 10-minute window. | `spacing_limited_restart_schedules_followup_at_end_of_spacing` |
| After resume from suspend, HID events arrived before the sleep clock was read, starting a second 12-second settle window and dropping the `settled` callback. | The sleep clock is also read on HID events so a coinciding wake neither doubles the settle window nor suppresses `settled`. | `wake_coinciding_with_hid_event_does_not_double_window_or_drop_settled` |
| After a controller reattached or InputPlumber reset its profile without exiting, button remapping waited up to 60 seconds for the next periodic check. | Controller events open a 30-second fast-check window with 5-second ticks and repair immediately. | `controller_event_opens_fast_check_window_and_repairs_within_30s` |
| Saving the USB bus path as the controller identity locked gyro control permanently after USB bus re-enumeration, even blocking release to `System`. | Controller identity is bus-independent, and releasing to `System` or withdrawing always clears ownership. | `usb_bus_change_does_not_lock_gyro_and_system_always_releases` |
| A single bad IMU bypass read aborted release and rolled back already-restored InputPlumber filters. | IMU bypass reads use settled two-read confirmation, and releasing restores InputPlumber filters independently of pad IMU reads. | `release_restores_filters_even_when_imu_bypass_read_fails` |
| After a controller pad reconnected, gyro recovery waited up to 60 seconds and raised a false external-change conflict. | Controller events wake the gyro watch immediately and re-apply baseline-reset pads without conflict. | `controller_event_restores_gyro_promptly_without_false_conflict` |
| In `combined` gyro mode, reconnecting a single pad left one side at baseline and one applied, triggering a permanent conflict. | Left and right IMU bypass states are checked independently against applied and baseline values. | `combined_mode_single_pad_reconnect_restores_without_conflict` |
| A stale controller error remained in status after a healthy watch check, especially when gyro source was `system`. | Any healthy watch check clears stale error and conflict flags, including in `system` mode. | `healthy_watch_check_clears_stale_error_including_system_mode` |
| On Go S, loading settings clamped saved limits to the last temporary firmware ceiling, permanently overwriting saved profiles on any subsequent write. | Loading clamps only to the hard safety bounds; live firmware ceilings are applied only when writing to hardware or turning Extras off. | `temporary_firmware_ceiling_never_mutates_saved_limits_on_go_s` |
| On the RyzenAdj path, a 6 W drift tolerance was applied to all three limits, hiding reverted SPPT and FPPT values in Extras. | The 6 W tolerance applies only to SPL (STAPM); SPPT and FPPT use the 1 W tolerance. | `ryzenadj_drift_detects_reverted_sppt_within_6w_band` |
| After reopening the panel after a long idle period, the first RAPL package power reading divided a stale energy delta across minutes. | RAPL samples older than 10 seconds or from before suspend are dropped so the next sample starts fresh. | `stale_rapl_sample_is_dropped_after_long_gap` |
| One offline CPU policy returning `EBUSY` disabled all of EPP and CPU Boost. | Offline CPU policies (`EBUSY`/`ENODEV`/`ENOENT`) are skipped while online policies remain readable and writable. | `offline_cpu_policy_returning_ebusy_does_not_disable_epp` |

Differences that are intended:

- Errors in the log have no traceback locations; the runtime record has no `python` field.
- Module choices that cannot be read (not only damaged ones) keep every module off until the next start.
