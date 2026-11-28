PREFIX ?= $(HOME)/.local

.PHONY: all core agent relay test-relay baseline install test test-ci test-benchmark benchmark benchmark-env clean

all: core agent

core:
	python3 scripts/build.py

agent:
	python3 scripts/build.py --agent

relay:
	env -u LIBRARY_PATH cargo build --locked --release --manifest-path relay/Cargo.toml
	mkdir -p bin
	cp relay/target/release/masil-relay bin/masil-relay

test-relay:
	env -u LIBRARY_PATH cargo test --locked --manifest-path crates/masil-wire/Cargo.toml
	env -u LIBRARY_PATH cargo test --locked --manifest-path relay/Cargo.toml

baseline:
	python3 scripts/build.py --baseline

install: all
	python3 scripts/install.py --prefix "$(PREFIX)"

# This set is intentionally independent of the private upstream tmux clone and
# third-party Python packages. Keep the names explicit so ignored local tests
# cannot enter the public gate by accident.
test-ci: core agent
	PYTHONPATH=tests python3 -m unittest -v \
		test_compatibility.BasicContracts \
		test_core_ledger.CoreLedger.test_replay_conflict_and_nonretained_receipts \
		test_core_ledger.CoreLedger.test_focus_exact_cross_session_membership_and_legacy_target \
		test_core_ledger.CoreLedger.test_focus_duplicate_link_identity_changes_view_revision \
		test_core_ledger.CoreLedger.test_focus_grouped_move_preserves_peer_revision_and_membership \
		test_core_ledger.CoreLedger.test_focus_membership_survives_preserving_moves_and_rejects_relink \
		test_core_ledger.CoreLedger.test_focus_membership_target_schema_is_strict \
		test_core_ledger.CoreLedger.test_pane_launch_reserved_empty_replays_exact_receipt_and_literal_argv \
		test_core_ledger.CoreLedger.test_pane_launch_rejects_wrong_slot_stale_generation_and_live_target \
		test_core_ledger.CoreLedger.test_pane_launch_staged_spec_uses_existing_reserved_pane \
		test_core_ledger.CoreLedger.test_pane_launch_restore_slot_schema_is_mode_specific \
		test_core_prompt.CorePrompt.test_delivery_replay_uses_the_core_receipt_and_fences_old_options \
		test_core_prompt.CorePrompt.test_a_32k_multiline_prompt_arrives_once_with_bracket_markers \
		test_install \
		test_managed_agents \
		test_managed_restore.ManagedRestore.test_restore_and_repeat_do_not_duplicate_an_agent \
		test_managed_restore.ManagedRestore.test_autosave_captures_every_native_reference_past_the_management_bound \
		test_managed_restore.ManagedRestore.test_conversation_history_search_is_scoped_readonly_and_copies_native_command \
		test_managed_restore.ManagedRestore.test_conversation_resume_reuses_renamed_live_session_and_fences_changed_history \
		test_managed_restore.ManagedRestore.test_conversation_resume_concurrent_receipts_launch_only_once \
		test_managed_restore.ManagedRestore.test_conversation_resume_missing_directory_or_old_boot_has_no_effect \
		test_managed_restore.ManagedRestore.test_conversation_history_bounds_saved_files_and_keeps_newest_reference \
		test_managed_restore.ManagedRestore.test_conversation_native_menu_search_copy_and_resume \
		test_managed_restore.ManagedRestore.test_conversation_new_selection_cannot_bypass_unknown_launch \
		test_managed_restore.ManagedRestore.test_conversation_conflicting_report_cannot_duplicate_requested_session \
		test_managed_restore.ManagedRestore.test_conversation_reused_receipt_is_final_after_agent_closes \
		test_managed_restore.ManagedRestore.test_conversation_menu_paging_preserves_option_shaped_query \
		test_managed_restore.ManagedRestore.test_provider_history_is_explicit_readonly_and_resumes_through_durable_admission \
		test_managed_restore.ManagedRestore.test_provider_history_selection_refuses_changed_deleted_and_unsafe_sources \
		test_managed_restore.ManagedRestore.test_provider_history_rejects_symlinks_fifos_and_invalid_native_references \
		test_managed_restore.ManagedRestore.test_provider_history_native_chooser_reads_only_after_selection_and_opens_reference \
		test_managed_restore.ManagedRestore.test_cold_workspace_startup_restores_native_first_pane_and_layout \
		test_managed_restore.ManagedRestore.test_closed_shell_before_native_slot_keeps_correct_resume_binding \
		test_managed_restore.ManagedRestore.test_implicit_cold_entry_restores_agent_or_layout_using_saved_policy \
		test_managed_restore.ManagedRestore.test_failed_native_reference_is_carried_into_the_next_workspace_snapshot \
		test_managed_restore.ManagedRestore.test_missing_native_directory_survives_autosave_and_second_restart \
		test_managed_restore.ManagedRestore.test_excluded_agent_keeps_native_reference_across_save_and_restart \
		test_managed_restore.ManagedRestore.test_project_exclusion_holds_descendants_but_resumes_sibling_project \
		test_managed_restore.ManagedRestore.test_invalid_exclusions_refuse_startup_before_layout_and_allow_fixed_retry \
		test_managed_restore.ManagedRestore.test_resume_slot_rechecks_exclusion_and_does_not_stop_a_live_run \
		test_managed_restore.ManagedRestore.test_recovery_report_retries_only_failed_target_and_verifies_native_binding \
		test_managed_restore.ManagedRestore.test_recovery_report_never_retries_an_unknown_launch \
		test_managed_restore.ManagedRestore.test_recovery_retry_does_not_restart_another_verified_target \
		test_managed_restore.ManagedRestore.test_recovery_report_refuses_stale_selection_and_changed_snapshot \
		test_managed_restore.ManagedRestore.test_recovery_report_opens_agent_for_the_named_client \
		test_managed_restore.ManagedRestore.test_recovery_detail_menu_displays_disabled_labels_and_routes_retry_and_open \
		test_managed_restore.ManagedRestore.test_startup_chooses_newer_manual_snapshot_over_old_autosave \
		test_managed_restore.ManagedRestore.test_cold_start_never_replays_saved_shell_commands \
		test_managed_restore.ManagedRestore.test_workspace_snapshot_keeps_structured_native_resume_identity \
		test_managed_restore.ManagedRestore.test_workspace_resume_uses_reserved_pane_and_replays_without_duplication \
		test_managed_restore.ManagedRestore.test_workspace_resume_refuses_changed_target_and_disabled_policy \
		test_managed_restore.ManagedRestore.test_workspace_failed_resume_survives_autosave_retention_and_restart \
		test_managed_restore.ManagedRestore.test_workspace_resume_reuses_renamed_live_native_conversation \
		test_managed_restore.ManagedRestore.test_invalid_workspace_placement_does_not_poison_a_retry \
		test_managed_restore.ManagedRestore.test_workspace_storage_lock_defers_pruning_and_resume_admission \
		test_managed_restore.ManagedRestore.test_interrupted_layout_resume_adopts_created_panes_and_creates_only_missing \
		test_managed_restore.ManagedRestore.test_interrupted_layout_resume_leaves_a_changed_window_and_keeps_its_reference \
		test_managed_restore.ManagedRestore.test_interrupted_layout_restarts_from_the_original_snapshot_after_server_exit \
		test_managed_restore.ManagedRestore.test_layout_resume_waits_for_a_running_startup \
		test_managed_restore.ManagedRestore.test_interrupted_layout_resume_waits_for_a_close_the_core_has_not_recorded \
		test_managed_restore.ManagedRestore.test_interrupted_layout_does_not_bring_back_a_closed_session_after_server_exit \
		test_managed_restore.ManagedRestore.test_layout_resume_menu_keeps_every_client_where_it_was \
		test_managed_restore.ManagedRestore.test_interrupted_layout_resume_does_not_recreate_a_window_closed_before_binding \
		test_managed_restore.ManagedRestore.test_interrupted_layout_resume_does_not_recreate_a_session_closed_before_binding \
		test_managed_restore.ManagedRestore.test_interrupted_layout_resume_finds_a_closed_session_whose_saved_first_pane_was_filtered \
		test_managed_restore.ManagedRestore.test_interrupted_layout_resume_refuses_a_session_the_person_kept_with_their_own_window \
		test_managed_restore.ManagedRestore.test_interrupted_layout_resume_with_an_error_exits_nonzero_and_stays_pending \
		test_managed_restore.ManagedRestore.test_interrupted_layout_resume_with_a_missing_provider_keeps_the_reference \
		test_managed_restore.ManagedRestore.test_interrupted_layout_resume_keeps_a_window_the_person_moved \
		test_managed_restore.ManagedRestore.test_layout_resume_after_a_launch_before_the_stop_does_not_launch_again \
		test_restore.Restore.test_a_previewed_restore_saves_the_files_first_and_writes_only_them \
		test_session_storage \
		test_workspace_startup \
		test_workspace_closures \
		test_workspace_navigation \
		test_workspace_groups \
		test_workspace_views \
		test_workspace_attention \
		test_workspace_titles.WorkspaceTitles.test_no_desk_agent_publishes_git_titles_and_external_branch_changes \
		test_workspace_titles.WorkspaceTitles.test_never_managed_provider_and_command_use_native_fallback_only \
		test_remote_links.RemoteLinks.test_disconnect_ends_the_stream_and_starts_nothing_there

# Every tests/test_*.py runs, so a new suite is never left out. A failure
# does not stop the rest, the Rust tests included; the failed suites are
# listed at the end.
test: core baseline agent benchmark-env
	@failed=; for suite in tests/test_*.py; do \
		echo "== $$suite"; \
		.build/bench-venv/bin/python "$$suite" || failed="$$failed $$suite"; \
	done; \
	cargo test --locked --manifest-path agent/Cargo.toml || failed="$$failed cargo-test"; \
	if [ -n "$$failed" ]; then echo "failed:$$failed"; exit 1; fi

benchmark-env:
	python3 -m venv .build/bench-venv
	PIP_DISABLE_PIP_VERSION_CHECK=1 .build/bench-venv/bin/python -m pip install -r tests/performance/requirements.txt

test-benchmark: benchmark-env
	.build/bench-venv/bin/python tests/test_benchmark_harness.py
	.build/bench-venv/bin/python tests/test_performance_compare.py
	.build/bench-venv/bin/python tests/test_management_probe.py

benchmark: core baseline benchmark-env
	.build/bench-venv/bin/python tests/performance/benchmark.py

clean:
	python3 scripts/build.py --clean
