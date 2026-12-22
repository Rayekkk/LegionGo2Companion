# Backend comparison with Legion Go 2 Companion 2.5.0

Plain functions are compared by `tests/vectors.py`, which asks 2.5.0 and writes `backend/src/testdata/vectors.json` for
the Rust tests:

```sh
git archive 2.5.0 | tar -x -C /tmp/companion-2.5.0
python3.14 tests/vectors.py /tmp/companion-2.5.0
```

Two builds of the Rust backend are compared by DeckyKit-RS's `tools/compare` on the cases of `tests/diff/fixtures.py`
(WSL, Python 3.14). It writes stand-in consoles (`/sys`, `/run`, `/var/lib` and the programs the backend runs) and 26 cases
into `tests/diff/fixture/`: every read, every setting that needs no hardware to answer, refusals, damaged and old settings
files, an unload and an uninstall on Go 2, Go 1, Go S and another machine. They do not cover a running fan session, a Wi-Fi
change, a firmware install, gyro and the EDID, which the unit tests do.

```sh
python3.14 tests/diff/fixtures.py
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
| An InputPlumber restart that came due within 10 minutes of the last one was dropped. | It is tried again at the end of the 10 minutes. | `spaces_restarts_by_ten_minutes_and_stops_after_three` |
| After resume from suspend, HID events arrived before the sleep clock was read, starting a second 12-second settle window and dropping the `settled` callback. | The sleep clock is also read on HID events so a coinciding wake neither doubles the settle window nor suppresses `settled`. | `looks_again_twelve_seconds_after_a_wake` |
| After a controller reattached or InputPlumber reset its profile without exiting, button remapping waited up to 60 seconds for the next periodic check. | Controller events open a 30-second fast-check window with 5-second ticks and repair immediately. | `the_watch_repairs_fast_after_an_event_and_slowly_otherwise` |
| Saving the USB path as the controller's identity locked gyro control after the path had changed; a release cut short was then refused for good. | The identity has no path, and such a release is finished under any path. | `of_2_5_0_is_taken_over_under_any_path_and_stays_readable_for_it`, `of_a_release_2_5_0_did_not_finish_goes_back_to_its_owner` |
| "System default" without a controller, or with a pad that does not answer, was refused. | The choice is saved, what cannot be given back now is given back later, and the status says so. | `holds_up_neither_the_filters_nor_the_choice_of_system_default`, `the_controller_system_default_is_kept_and_finished_later` |
| A pad that does not answer blocked choosing the other one. | Each pad is dealt with on its own. | `is_no_obstacle_to_the_other_one` |
| A single bad IMU bypass read aborted release and rolled back already-restored InputPlumber filters. | IMU bypass reads use settled two-read confirmation, and releasing restores InputPlumber filters independently of pad IMU reads. | `holds_up_neither_the_filters_nor_the_choice_of_system_default`, `one_bad_or_stale_reply_does_not_count` |
| After a controller pad reconnected, gyro recovery waited up to 60 seconds and raised a false external-change conflict. | Controller events wake the gyro watch immediately and re-apply baseline-reset pads without conflict. | `restores_a_pad_that_came_back_with_its_own_value` |
| In `combined` gyro mode, reconnecting a single pad left one side at baseline and one applied, triggering a permanent conflict. | Left and right IMU bypass states are checked independently against applied and baseline values. | `restores_a_pad_that_came_back_with_its_own_value` |
| A pad whose IMU bypass was on when Companion first saw it comes back from a power loss with it off; that was reported as an external change for good, also after restarts. | After a new connection, a start or a silence of the pad, a bypass that is off is the pad's own state, and the saved source is applied again. A change while the pad stays connected is still a conflict. | `of_pads_that_lost_their_power_is_no_conflict`, `of_a_pad_that_lost_its_power_outlives_a_failed_change`, `that_changes_a_pad_is_not_overridden` |
| On Go S, loading settings clamped saved limits to the last temporary firmware ceiling, permanently overwriting saved profiles on any subsequent write. | Loading clamps only to the hard safety bounds; live firmware ceilings are applied only when writing to hardware or turning Extras off. | `temporary_firmware_ceiling_never_mutates_saved_limits_on_go_s` |
| On the RyzenAdj path, a 6 W drift tolerance was applied to all three limits, hiding reverted SPPT and FPPT values in Extras. | The 6 W tolerance applies only to SPL (STAPM); SPPT and FPPT use the 1 W tolerance. | `ryzenadj_drift_detects_reverted_sppt_within_6w_band` |
| After both fan processes were killed, the next session read the sensors first; without a reading it ended and left the fan at the old speed. A start with the fan off skipped the release for the same reason, and an uninstall never tried. | The release comes before the sensors, everywhere; the uninstall does it too. | `the_next_session_frees_the_fan_also_without_a_temperature`, `a_leftover_is_released_also_without_a_temperature`, `an_uninstall_frees_what_two_killed_processes_left` |
| What killed processes had left was released once: one failed look at the fan or a refusal of the EC, and the fan stayed at the old speed with Fan Control off. | The record in `/run` counts when the look fails and stays until the fan is back, and a refused release is tried five more times, also after a first start that failed. Turning the module off and an uninstall say when it did not work. | `a_leftover_is_released_also_when_the_look_at_it_failed`, `a_release_the_ec_refused_at_the_start_is_tried_again`, `a_refused_release_is_tried_a_few_more_times`, `a_release_that_is_owed_is_never_lost`, `a_first_start_that_fails_does_not_leave_an_old_override` |
| A RyzenAdj that hangs was waited for up to 5 s, and its change was then undone with more runs, longer than a stop may take. | A stop gives a running one 0.5 s and all of them together about 2 s; a change it was ended in is undone. | `a_stop_ends_a_ryzenadj_that_hangs_and_the_console_is_given_back`, `an_uninstall_gives_a_hanging_ryzenadj_a_short_time` |
| A change for a game profile that had just been turned off made a second one, which replaced the first when it was turned off again. | It is refused. | `a_change_for_a_profile_that_was_just_turned_off_is_refused` |
| Turning a game's profile on or off failed where neither the firmware nor RyzenAdj sets limits, although a profile has CPU settings too. | It moves between the lists and its CPU settings are applied. One failed read of the firmware is not taken for that: the change is refused and nothing is saved. | `a_profile_is_turned_on_and_off_where_nothing_sets_limits`, `a_switch_while_the_firmware_does_not_answer_is_refused` |
| A TDP change that failed always ended with "previous target restored", also when nothing had been written. | Only what was put back is called restored; otherwise the message is the reason alone. | `a_change_that_failed_before_any_write_gives_only_the_reason`, `a_failed_change_of_cpu_settings_alone_is_undone_without_limits`, `a_refused_change_is_told_and_the_limits_before_come_back` |
| Retry helper download answered that all was well when the RyzenAdj file had vanished. | The file is checked and fetched again. | `a_helper_that_vanished_is_fetched_again_by_a_retry` |
| An InputPlumber restart that systemd refused counted as one that did not help. | It is tried again after 10 minutes. | `tries_again_after_ten_minutes_when_the_restart_itself_failed` |
| A release asked InputPlumber before the pads; when it hangs, the pads kept the plugin's setting. | The pads come first, also when a failed change is undone. | `is_given_back_before_inputplumber_is_asked`, `of_the_filters_puts_the_pads_back` |
| After reopening the panel after a long idle period, the first RAPL package power reading divided a stale energy delta across minutes. | RAPL samples older than 10 seconds or from before suspend are dropped so the next sample starts fresh. | `stale_rapl_sample_is_dropped_after_long_gap` |
| One offline CPU policy returning `EBUSY` disabled all of EPP and CPU Boost. | Offline CPU policies (`EBUSY`/`ENODEV`/`ENOENT`) are skipped while online policies remain readable and writable. | `offline_cpu_policy_returning_ebusy_does_not_disable_epp` |
| Turning Wi-Fi on failed for good when the saved band policy did not apply any more (for example on another Wi-Fi backend). | The module works, the choice waits and is tried again, and the next choice in the panel replaces it. | `a_policy_that_does_not_apply_now_does_not_keep_wifi_off`, `a_refused_restore_keeps_its_code` |
| The Wi-Fi card's driver was detected once at startup, so a card that came later stayed `unknown`. | It is read each time, also by the monitor. | `a_card_that_answers_late_is_served` |
| Non-ASCII SSIDs were escaped differently by `nmcli`, `iw` and `iwd`, breaking reconnect and `Only 5/6 GHz` on `iwd`. | `nmcli` runs with `LC_ALL=C.UTF-8` and escaped hex/octal UTF-8 SSIDs are decoded consistently across `nmcli`, `iw` and `iwd`. | `forty_saved_networks_and_names_that_are_not_ascii_work` |
| After a failed turn-off `Prefer 5/6 GHz` left its monitor stopped until the module was toggled. | The monitor goes on. | `a_change_that_failed_leaves_the_monitor_running` |
| A reconnection by the monitor that could not be undone blocked every Wi-Fi setting. | It ends once there is a connection and does not keep the module off. | `a_connection_the_monitor_could_not_bring_back_does_not_keep_the_module_off` |
| A band change undone without its network coming back kept the Wi-Fi settings locked, also once a network worked again. | They unlock by themselves once a network works, with every policy. | `a_network_that_returns_opens_the_settings_with_every_policy`, `the_module_watches_for_the_network_with_every_policy` |
| The rollback guard ran from the plugin's folder, which an update deletes, and tried once. | It runs from its own checked copy in `/var/lib` and tries three times. | `without_a_guard_nothing_changes`, `the_guard_tries_again_while_wifi_is_still_starting` |
| After an uninstall the guard put the plugin's band policy back. | It ends with the system's own settings. | `when_the_plugin_is_gone_the_guard_ends_with_the_systems_own_settings` |
| The iwd restart of a rollback dropped another network the user had chosen meanwhile. | That network is joined again. | `a_working_network_is_never_dropped_by_a_recovery` |
| Having more than 32 saved Wi-Fi networks caused `iwd` profile verification to refuse every band policy change. | Saved Wi-Fi profiles are queried in 32-profile batches (up to 1024 profiles). | `forty_saved_networks_and_names_that_are_not_ascii_work` |
| When the diagnostics log directory was missing or unreadable, the device report claimed `no warnings or errors`. | An unreadable or missing log is reported explicitly with the reader warnings instead of `no warnings or errors`. | `only_a_log_that_was_read_can_say_that_nothing_went_wrong` |
| Any error writing `.config/autostart` aborted Desktop app installation before `session.json` was written, disabling the entire Desktop app. | The Desktop app launcher and `session.json` are published first; `.config/autostart` is best-effort and never disables the app. | `a_file_of_the_users_stays_and_never_takes_the_app_away` |
| An open Desktop app closed at once on every uninstall, so also on every update, and lost unsaved changes. | It waits up to 60 s for the new version and closes only when none comes. | `replacedExecutableQuitsAfterUninstallAndRestartsOnlyIntoARegisteredUpdate` (Qt) |
| With TDP or Fan turned off the device report still gave their data. | The report says the module is off. | `modules_that_run_are_asked_and_one_that_does_not_answer_is_left_out` |
| A setting the Go S did not take was sent again with every 6-second report of the active app. | It is sent again after 30 s, then ever more rarely up to 300 s, and never after it arrived. | `go_s_sends_a_failed_setting_again_with_back_off_and_nothing_after_it_arrived` |
| Turning Display off in Desktop Mode always reported "turned off", also when the EDID patched in this console start had not been put back. | It is refused in the same start and allowed after a restart. | `after_a_restart_of_the_console_the_module_lets_go_in_desktop_mode` |
| Turning Battery off during a mode conflict with an interrupted change was refused. | The conflict is cleared first, the system's mode returns. | `a_conflict_behind_an_interrupted_change_can_still_be_left` |
| A rollback to Extras right after a write of the firmware's limits ran RyzenAdj at once. | It waits 1 s after the last write. | `every_change_is_undone_after_a_refusal_and_after_a_failed_save` |
| A release at the start that failed half-way was refused as foreign, so the fan stayed at a fixed speed and Fan Control went off. | The override is marked as ours first and its release is finished. | `a_release_at_the_start_that_fails_is_finished` |
| An external AMD card made the sensors ambiguous and turned Fan Control off for good. | The APU is told by its VDDNB rail; a device that vanishes is worth another try. | `an_external_card_is_not_the_apu`, `a_device_unplugged_while_they_are_listed_is_worth_another_try` |
| A session killed without a receipt blocked every later Enable. | Once its process has ended, a new session starts and releases what is left. | `a_dead_session_without_a_proof_never_blocks_the_next_one` |
| A firmware updater was looked for only at startup, so RGB, vibration, remap and gyro went on writing controllers that Steam was updating. | The first access that meets one pauses them until it ends. | `an_updater_that_begins_later_pauses_the_controllers_until_it_ends`, `a_module_whose_start_met_an_updater_starts_after_it` |
| The fwupd service writing a controller for Discover was not noticed. | It counts while it works on a device. | `the_fwupd_service_counts_while_it_writes_a_device` |
| Every network failure of a firmware check or download had one common text. | Each has its own, and the reason is in the log. | `each_failure_has_its_own_text_and_its_reason_in_the_log`, `a_download_fails_with_its_reason_and_can_begin_again` |
| A stop between two components of a firmware install began the next one. | The running write ends, no further one begins. | `a_stop_does_not_touch_the_running_write_and_begins_no_other` |

Differences that are intended:

- Errors in the log have no traceback locations; the runtime record has no `python` field.
- Module choices that cannot be read (not only damaged ones) keep every module off until the next start.
- The button remapping status has no `inputplumber_version`: no interface read it. The device report still names the version.
- "Unexpected error (TypeError)" and the like are "Unexpected error" now, also for a call with the wrong arguments.
- An error's text names no Python class any more: the event log's `type` of a fan error is `Fault` or `FanTimeout`
  (2.5.0: `RuntimeError`, `TimeoutError`), and a plain error of the plugin has none. The device report shows only the text
  of such an error.
- The states in the log are words (`confirmed`, `deferred`, `failed`), not `True` and `False`.
- A number in a settings file or a driver's attribute has no underscores: 2.5.0 read `1_00` as 100, now it is no number.
- `updates_download` with something that is no text as the version ends with "Unexpected error", not with the refusal of an
  unknown version. The panel sends only texts.
- A module the console does not have is not reported as `ready`; both interfaces hide it either way.
- A fan reading that fails because `/dev/port` is missing does not name the file: errors in the panel have no paths.
- An empty `resume` of a module that is off is not saved; 2.5.0 reads a missing one as empty.
- `nmcli` is asked for more fields at once, and the device report asks `journalctl` in another order. Both only read.
