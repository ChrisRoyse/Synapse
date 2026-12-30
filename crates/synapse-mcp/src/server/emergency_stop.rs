//! Second stage of the operator emergency-stop hotkey.
//!
//! The first stage (`crate::safety`) releases held input, disables reflexes and
//! takes the input lease synchronously. This stage then proves that nothing else is
//! still acting: it closes and drains every browser mutation owner, waits for
//! in-flight MCP mutations to finish, and runs a final release sweep.

use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{Value, json};
use synapse_core::error_codes;

use super::{ErrorData, SynapseService, command_audit::CommandAuditInput};
use crate::safety::OperatorHotkeyImmediateReport;

const MUTATION_QUIESCENCE_POLL: Duration = Duration::from_millis(25);

#[derive(Clone, Debug, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OperatorPanicKillAllResponse {
    pub immediate: OperatorHotkeyImmediateReport,
    pub chrome_extension_mutation_owners: OperatorPanicChromeExtensionOwnersReadback,
    pub durable_browser_mutation_owners_drain:
        synapse_a11y::CdpDurableBrowserMutationOwnersDrainReadback,
    pub durable_browser_mutation_owners_after:
        synapse_a11y::CdpDurableBrowserMutationOwnersReadback,
    pub durable_browser_mutation_owners_terminal: bool,
    pub chrome_mutation_command_owners_drain:
        crate::chrome_debugger_bridge::ChromeDebuggerMutationOwnersDrainReadback,
    pub chrome_mutation_command_owners_after:
        crate::chrome_debugger_bridge::ChromeDebuggerMutationOwnersReadback,
    pub chrome_mutation_command_owners_terminal: bool,
    pub prior_lease_owner_session_id: Option<String>,
    pub prior_lease_row_cleanup: Option<super::session_continuity::LeaseContinuityCleanupReadback>,
    pub prior_lease_row_cleanup_error: Option<String>,
    pub operator_lease_cleared: Option<synapse_action::LeaseStatus>,
    pub lease_after: synapse_action::LeaseStatus,
    pub operator_panic_safety_after: synapse_action::OperatorPanicSafetyReadback,
    pub mcp_mutation_activity: OperatorPanicMutationActivityReadback,
    pub final_safety_sweep: Option<OperatorPanicFinalSafetySweepReadback>,
    pub final_safety_sweep_error: Option<String>,
    pub all_stopped: bool,
    pub audit_intent_error: Option<String>,
    pub audit_final_error: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OperatorPanicChromeExtensionOwnersReadback {
    pub disable: Option<crate::chrome_debugger_bridge::ChromeDebuggerExtensionOwnerReadback>,
    pub disable_error: Option<String>,
    pub cleanup: Option<crate::chrome_debugger_bridge::ChromeDebuggerExtensionCleanupReadback>,
    pub cleanup_error: Option<String>,
    pub cdp_target_owner_reconciliation:
        Option<super::m1_tools::OperatorPanicCdpTargetOwnerReconciliationReadback>,
    pub cdp_target_owner_reconciliation_error: Option<String>,
    pub before_command_drain:
        Option<crate::chrome_debugger_bridge::ChromeDebuggerExtensionOwnerReadback>,
    pub before_command_drain_error: Option<String>,
    pub after_command_drain:
        Option<crate::chrome_debugger_bridge::ChromeDebuggerExtensionOwnerReadback>,
    pub after_command_drain_error: Option<String>,
    pub terminal: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OperatorPanicMutationActivityReadback {
    pub initial: Option<super::operator_panic_boundary::McpMutationActivitySnapshot>,
    pub stable_before: Option<super::operator_panic_boundary::McpMutationActivitySnapshot>,
    pub after: Option<super::operator_panic_boundary::McpMutationActivitySnapshot>,
    pub quiescent: bool,
    pub error: Option<String>,
    pub elapsed_ms: u128,
}

#[derive(Clone, Debug, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OperatorPanicEmitterStateReadback {
    pub held_keys: usize,
    pub held_key_bits: usize,
    pub held_key_timer_keys: usize,
    pub held_key_timer_count: usize,
    pub held_buttons: usize,
    pub held_button_bits: usize,
    pub held_pads: usize,
    pub held_keys_by_backend_entries: usize,
    pub held_keys_by_backend_values: usize,
    pub held_buttons_by_backend_entries: usize,
    pub held_buttons_by_backend_values: usize,
    pub terminal: bool,
}

impl OperatorPanicEmitterStateReadback {
    fn from_snapshot(snapshot: &synapse_action::ActionStateSnapshot) -> Self {
        let mut readback = Self {
            held_keys: snapshot.held_keys.len(),
            held_key_bits: snapshot.held_key_bits.len(),
            held_key_timer_keys: snapshot.held_key_timer_keys.len(),
            held_key_timer_count: snapshot.held_key_timer_count,
            held_buttons: snapshot.held_buttons.len(),
            held_button_bits: snapshot.held_button_bits.len(),
            held_pads: snapshot.pad_state.len(),
            held_keys_by_backend_entries: snapshot.held_keys_by_backend.len(),
            held_keys_by_backend_values: snapshot.held_keys_by_backend.values().map(Vec::len).sum(),
            held_buttons_by_backend_entries: snapshot.held_buttons_by_backend.len(),
            held_buttons_by_backend_values: snapshot
                .held_buttons_by_backend
                .values()
                .map(Vec::len)
                .sum(),
            terminal: false,
        };
        readback.terminal = readback.held_keys == 0
            && readback.held_key_bits == 0
            && readback.held_key_timer_keys == 0
            && readback.held_key_timer_count == 0
            && readback.held_buttons == 0
            && readback.held_button_bits == 0
            && readback.held_pads == 0
            && readback.held_keys_by_backend_entries == 0
            && readback.held_keys_by_backend_values == 0
            && readback.held_buttons_by_backend_entries == 0
            && readback.held_buttons_by_backend_values == 0;
        readback
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OperatorPanicFinalSafetySweepReadback {
    pub release_all: crate::safety::ReleaseAllReport,
    pub reflex_disable: crate::safety::DisableReport,
    pub reflex_active_count_after: Option<usize>,
    pub reflex_readback_error: Option<String>,
    pub emitter_after: Option<OperatorPanicEmitterStateReadback>,
    pub emitter_readback_error: Option<String>,
    pub lease_after: synapse_action::LeaseStatus,
    pub operator_lease_generation_after: Option<u64>,
    pub terminal: bool,
}

fn operator_panic_mcp_mutation_activity_stable(
    before: &super::operator_panic_boundary::McpMutationActivitySnapshot,
    after: &super::operator_panic_boundary::McpMutationActivitySnapshot,
) -> bool {
    before.in_flight == 0 && after.in_flight == 0 && before.sequence == after.sequence
}

async fn wait_for_operator_panic_mcp_mutation_quiescence(
    initial: Result<super::operator_panic_boundary::McpMutationActivitySnapshot, String>,
) -> OperatorPanicMutationActivityReadback {
    let started = Instant::now();
    let deadline = started + crate::safety::OPERATOR_PANIC_K2_STOP_TIMEOUT;
    let initial = match initial {
        Ok(snapshot) => snapshot,
        Err(error) => {
            return OperatorPanicMutationActivityReadback {
                initial: None,
                stable_before: None,
                after: None,
                quiescent: false,
                error: Some(error),
                elapsed_ms: started.elapsed().as_millis(),
            };
        }
    };
    let mut first = initial;
    loop {
        if Instant::now() >= deadline {
            return OperatorPanicMutationActivityReadback {
                initial: Some(initial),
                stable_before: Some(first),
                after: Some(first),
                quiescent: false,
                error: Some(format!(
                    "MCP mutation activity did not reach stable zero within {} ms",
                    crate::safety::OPERATOR_PANIC_K2_STOP_TIMEOUT.as_millis()
                )),
                elapsed_ms: started.elapsed().as_millis(),
            };
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        tokio::time::sleep(MUTATION_QUIESCENCE_POLL.min(remaining)).await;
        let second = match super::operator_panic_boundary::mcp_mutation_activity_snapshot() {
            Ok(snapshot) => snapshot,
            Err(error) => {
                return OperatorPanicMutationActivityReadback {
                    initial: Some(initial),
                    stable_before: Some(first),
                    after: None,
                    quiescent: false,
                    error: Some(error),
                    elapsed_ms: started.elapsed().as_millis(),
                };
            }
        };
        if operator_panic_mcp_mutation_activity_stable(&first, &second) {
            return OperatorPanicMutationActivityReadback {
                initial: Some(initial),
                stable_before: Some(first),
                after: Some(second),
                quiescent: true,
                error: None,
                elapsed_ms: started.elapsed().as_millis(),
            };
        }
        first = second;
    }
}

async fn operator_panic_final_safety_sweep(
    service: &SynapseService,
) -> OperatorPanicFinalSafetySweepReadback {
    let context = service.m2_release_all_context();
    // With request-owned mutation reservations at stable zero, no admitted MCP
    // request can register a new combo after this point. Disable first, then
    // drain the emitter so a final reflex tick cannot reassert held input after
    // the final ReleaseAll.
    let reflex_disable = crate::safety::disable_reflexes(&service.m3_state_handle());
    let (release_all, snapshot_handle, context_error) = match context {
        Ok((handle, snapshot_handle, _reflex_runtime)) => (
            crate::safety::fire_release_all_with_handle_timeout(
                &handle,
                crate::safety::OPERATOR_PANIC_K2_STOP_TIMEOUT,
            ),
            Some(snapshot_handle),
            None,
        ),
        Err(error) => {
            let detail = error.message.to_string();
            (
                crate::safety::ReleaseAllReport {
                    result: "error",
                    error_code: Some(error_codes::TOOL_INTERNAL_ERROR),
                    detail: Some(detail.clone()),
                },
                None,
                Some(detail),
            )
        }
    };
    let (reflex_active_count_after, reflex_readback_error) =
        match crate::safety::operator_panic_reflex_active_count_readback(&service.m3_state_handle())
        {
            Ok(count) => (count, None),
            Err(error) => (None, Some(error)),
        };
    let (emitter_after, emitter_readback_error) = match snapshot_handle {
        Some(snapshot_handle) => match tokio::time::timeout(
            crate::safety::OPERATOR_PANIC_K2_STOP_TIMEOUT,
            snapshot_handle.snapshot(),
        )
        .await
        {
            Ok(Ok(snapshot)) => (
                Some(OperatorPanicEmitterStateReadback::from_snapshot(&snapshot)),
                None,
            ),
            Ok(Err(error)) => (None, Some(error.to_string())),
            Err(_elapsed) => (
                None,
                Some(format!(
                    "action emitter readback timed out after {} ms",
                    crate::safety::OPERATOR_PANIC_K2_STOP_TIMEOUT.as_millis()
                )),
            ),
        },
        None => (None, context_error),
    };
    let lease_safety_after = synapse_action::input_lease_safety_snapshot();
    let emitter_terminal = emitter_readback_error.is_none()
        && emitter_after
            .as_ref()
            .is_some_and(|readback| readback.terminal);
    let release_all_terminal =
        release_all.result == "ok" || (release_all.error_code.is_some() && emitter_terminal);
    let terminal = release_all_terminal
        && matches!(reflex_disable.result, "ok" | "not_initialized")
        && reflex_readback_error.is_none()
        && reflex_active_count_after.unwrap_or(0) == 0
        && emitter_terminal;
    OperatorPanicFinalSafetySweepReadback {
        release_all,
        reflex_disable,
        reflex_active_count_after,
        reflex_readback_error,
        emitter_after,
        emitter_readback_error,
        lease_after: lease_safety_after.status,
        operator_lease_generation_after: lease_safety_after.operator_panic_generation,
        terminal,
    }
}

fn chrome_debugger_bridge_error_detail(
    error: &crate::chrome_debugger_bridge::ChromeDebuggerBridgeError,
) -> String {
    format!("{}: {}", error.code(), error.detail())
}

fn operator_panic_chrome_extension_owner_terminal(
    readback: &crate::chrome_debugger_bridge::ChromeDebuggerExtensionOwnerReadback,
    expected_disable_sequence: u64,
) -> bool {
    !readback.enabled
        && readback.disable_sequence == expected_disable_sequence
        && readback.command_in_flight_count == 1
        && readback.command_activity_sequence
            == readback.command_last_completed_sequence.saturating_add(1)
        && readback.mutation_handlers_started_count == readback.mutation_handlers_completed_count
        && !readback.worker_boot_id.is_empty()
        && readback
            .browser_session_id
            .as_deref()
            .is_some_and(|session_id| !session_id.is_empty())
        && !readback.ledger_browser_session_id.is_empty()
        && readback.browser_session_id.as_deref()
            == Some(readback.ledger_browser_session_id.as_str())
        && readback.browser_session_continuity_matched
        && readback.stale_browser_session_owner_count == 0
        && readback.storage_state_loaded
        && readback.storage_state_load_error.is_none()
        && readback.persisted_state_revision > 0
        && readback.persisted_in_flight_mutation.is_none()
        && readback.unresolved_debugger_command_timeouts.is_empty()
        && readback.unresolved_worker_restart_mutation_count == 0
        && readback.owner_continuity_healthy
        && readback.active_after.is_empty()
        && readback.fully_drained
}

fn operator_panic_chrome_extension_terminal(
    readback: &OperatorPanicChromeExtensionOwnersReadback,
) -> bool {
    if readback.disable_error.is_some()
        || readback.cleanup_error.is_some()
        || readback.cdp_target_owner_reconciliation_error.is_some()
        || readback.before_command_drain_error.is_some()
        || readback.after_command_drain_error.is_some()
    {
        return false;
    }
    let Some(disable) = readback.disable.as_ref() else {
        return false;
    };
    let expected_disable_sequence = disable.disable_sequence;
    if disable.enabled
        || expected_disable_sequence == 0
        || disable.worker_boot_id.is_empty()
        || disable
            .browser_session_id
            .as_deref()
            .is_none_or(str::is_empty)
        || disable.ledger_browser_session_id.is_empty()
        || disable.browser_session_id.as_deref() != Some(disable.ledger_browser_session_id.as_str())
        || !disable.browser_session_continuity_matched
        || disable.stale_browser_session_owner_count != 0
        || !disable.storage_state_loaded
        || disable.storage_state_load_error.is_some()
        || disable.persisted_state_revision == 0
        || disable.unresolved_worker_restart_mutation_count != 0
        || !disable.owner_continuity_healthy
    {
        return false;
    }
    let Some(cleanup) = readback.cleanup.as_ref() else {
        return false;
    };
    let Some(owner_reconciliation) = readback.cdp_target_owner_reconciliation.as_ref() else {
        return false;
    };
    if cleanup.expected_disable_sequence != expected_disable_sequence
        || !cleanup.failures.is_empty()
        || !owner_reconciliation.terminal
        || cleanup.opened_tabs_found != cleanup.opened_tabs_closed
        || cleanup.opened_tabs_closed != cleanup.closed_opened_tabs.len()
        || !cleanup.remaining_opened_tabs.is_empty()
        || owner_reconciliation.successful_physical_closes != cleanup.closed_opened_tabs.len()
        || !operator_panic_chrome_extension_owner_terminal(
            &cleanup.owner,
            expected_disable_sequence,
        )
        || cleanup.init_scripts_found != cleanup.init_scripts_removed
        || cleanup.init_script_effects_found != cleanup.init_script_effects_cleared
        || cleanup.bindings_found != cleanup.bindings_removed
        || cleanup.debugger_tabs_found != cleanup.debugger_tabs_detached
        || cleanup.debugger_tabs_detached != cleanup.detached_debugger_tabs.len()
        || cleanup.dialog_policies_found != cleanup.dialog_policies_disabled
        || cleanup.file_chooser_interceptions_found != cleanup.file_chooser_interceptions_disabled
        || cleanup.clocks_found != cleanup.clocks_uninstalled
    {
        return false;
    }
    let (Some(before), Some(after)) = (
        readback.before_command_drain.as_ref(),
        readback.after_command_drain.as_ref(),
    ) else {
        return false;
    };
    operator_panic_chrome_extension_owner_terminal(before, expected_disable_sequence)
        && operator_panic_chrome_extension_owner_terminal(after, expected_disable_sequence)
        && before.mutation_handlers_started_count == after.mutation_handlers_started_count
        && before.mutation_handlers_completed_count == after.mutation_handlers_completed_count
        && before.worker_boot_id == after.worker_boot_id
        && before.browser_session_id == after.browser_session_id
        && before.ledger_browser_session_id == after.ledger_browser_session_id
        && before.persisted_state_revision == after.persisted_state_revision
        && after.command_activity_sequence == before.command_activity_sequence.saturating_add(1)
        && after.command_last_completed_sequence == before.command_activity_sequence
}

fn operator_panic_k2_lease_retained(
    immediate_generation: u64,
    current_epoch: u64,
    tagged_generation: Option<u64>,
    lease: &synapse_action::LeaseStatus,
) -> bool {
    lease.held
        && lease.owner_session_id.as_deref()
            == Some(synapse_action::OPERATOR_LEASE_OWNER_SESSION_ID)
        && tagged_generation.is_some_and(|generation| {
            generation == immediate_generation
                || (generation > immediate_generation && generation <= current_epoch)
        })
}

impl SynapseService {
    pub(crate) async fn operator_panic_kill_all(
        &self,
        immediate: OperatorHotkeyImmediateReport,
    ) -> Result<OperatorPanicKillAllResponse, ErrorData> {
        let mcp_mutation_activity_initial =
            super::operator_panic_boundary::mcp_mutation_activity_snapshot();
        // The extension gives operatorPanicDisable a priority admission lane:
        // it closes and persists mutation admission without waiting behind the
        // long normal-command tail. Then wait for every pre-K1 MCP mutation
        // reservation to finish. K1 prevents new reservations; stable zero is
        // therefore the terminal cut before all verdict-bearing owner drains.
        let (chrome_extension_disable, chrome_extension_disable_error) =
            match crate::chrome_debugger_bridge::operator_panic_disable().await {
                Ok(readback) => (Some(readback), None),
                Err(error) => (None, Some(chrome_debugger_bridge_error_detail(&error))),
            };
        let expected_chrome_extension_disable_sequence = chrome_extension_disable
            .as_ref()
            .map(|readback| readback.disable_sequence);
        let mcp_mutation_activity =
            wait_for_operator_panic_mcp_mutation_quiescence(mcp_mutation_activity_initial.clone())
                .await;

        // Remove extension-owned durable effects only after the request-wide
        // mutation registry reached its stable terminal cut. The independent
        // readback also authoritatively reconciles a response whose transport
        // disappeared after the extension had already completed its mutation.
        let (chrome_extension_cleanup, chrome_extension_cleanup_error) =
            match expected_chrome_extension_disable_sequence {
                Some(disable_sequence) => {
                    match crate::chrome_debugger_bridge::operator_panic_cleanup(disable_sequence)
                        .await
                    {
                        Ok(readback) => (Some(readback), None),
                        Err(error) => {
                            (None, Some(chrome_debugger_bridge_error_detail(&error)))
                        }
                    }
                }
                None => (
                    None,
                    Some(
                        "operatorPanicCleanup was not attempted because operatorPanicDisable did not return an exact generation"
                            .to_owned(),
                    ),
                ),
            };
        let (
            chrome_extension_cdp_target_owner_reconciliation,
            chrome_extension_cdp_target_owner_reconciliation_error,
        ) = match chrome_extension_cleanup.as_ref() {
            Some(cleanup) => {
                let closed_targets = cleanup
                    .closed_opened_tabs
                    .iter()
                    .map(|target| (target.tab_id, target.target_id.clone()))
                    .collect::<Vec<_>>();
                (
                    Some(
                        self.reconcile_operator_panic_extension_target_owners(
                            cleanup.expected_disable_sequence,
                            &closed_targets,
                        )
                        .await,
                    ),
                    None,
                )
            }
            None => (
                None,
                Some(
                    "M1 CDP target-owner reconciliation was not attempted because extension cleanup returned no physical-close readback"
                        .to_owned(),
                ),
            ),
        };
        let (chrome_extension_before_command_drain, chrome_extension_before_command_drain_error) =
            match crate::chrome_debugger_bridge::operator_panic_readback().await {
                Ok(readback) => (Some(readback), None),
                Err(error) => (None, Some(chrome_debugger_bridge_error_detail(&error))),
            };

        // K1 synchronously closed the daemon's durable browser-owner admission
        // gate. Drain those exact async owners after the extension itself is
        // closed and independently read back.
        let durable_browser_mutation_owners_drain =
            synapse_a11y::durable_browser_mutation_owners_disable_and_drain().await;
        let durable_browser_mutation_owners_after =
            synapse_a11y::durable_browser_mutation_owners_readback();
        let durable_browser_mutation_owners_terminal = durable_browser_mutation_owners_drain
            .fully_drained
            && durable_browser_mutation_owners_drain.failures.is_empty()
            && durable_browser_mutation_owners_drain.persisted_cdp_input_owners_drained
                == durable_browser_mutation_owners_drain.persisted_cdp_input_owners_found
            && durable_browser_mutation_owners_drain.persisted_cdp_evaluate_owners_drained
                == durable_browser_mutation_owners_drain.persisted_cdp_evaluate_owners_found
            && durable_browser_mutation_owners_drain
                .persisted_cdp_init_script_effect_owners_drained
                == durable_browser_mutation_owners_drain
                    .persisted_cdp_init_script_effect_owners_found
            && durable_browser_mutation_owners_drain.persisted_cdp_input_owners_remaining == 0
            && durable_browser_mutation_owners_drain.persisted_cdp_evaluate_owners_remaining == 0
            && durable_browser_mutation_owners_drain
                .persisted_cdp_init_script_effect_owners_remaining
                == 0
            && durable_browser_mutation_owners_drain.persisted_cdp_mutation_owners_remaining == 0
            && durable_browser_mutation_owners_drain
                .persisted_cdp_input_owners_found
                .checked_add(
                    durable_browser_mutation_owners_drain.persisted_cdp_evaluate_owners_found,
                )
                .and_then(|subtotal| {
                    subtotal.checked_add(
                        durable_browser_mutation_owners_drain
                            .persisted_cdp_init_script_effect_owners_found,
                    )
                })
                .is_some_and(|total| {
                    durable_browser_mutation_owners_drain.persisted_cdp_mutation_owners_found
                        == total
                })
            && durable_browser_mutation_owners_drain.readback
                == durable_browser_mutation_owners_after
            && !durable_browser_mutation_owners_after.enabled
            && durable_browser_mutation_owners_after.registry_readback_healthy
            && durable_browser_mutation_owners_after
                .registry_readback_failures
                .is_empty()
            && durable_browser_mutation_owners_after.fetch_interception_active_count == 0
            && durable_browser_mutation_owners_after.network_override_active_count == 0
            && durable_browser_mutation_owners_after.dialog_auto_policy_active_count == 0
            && durable_browser_mutation_owners_after.clock_active_count == 0
            && durable_browser_mutation_owners_after.init_script_active_count == 0
            && durable_browser_mutation_owners_after.unresolved_raw_cdp_evaluate_timeout_count == 0
            && durable_browser_mutation_owners_after.unresolved_raw_cdp_input_owner_count == 0
            && durable_browser_mutation_owners_after.persisted_cdp_mutation_owner_count == 0
            && durable_browser_mutation_owners_after.persisted_cdp_input_owner_count == 0
            && durable_browser_mutation_owners_after.persisted_cdp_evaluate_owner_count == 0
            && durable_browser_mutation_owners_after.persisted_cdp_init_script_effect_owner_count
                == 0;
        if !durable_browser_mutation_owners_terminal {
            synapse_action::record_operator_panic_safety_incident();
        }
        let chrome_mutation_command_owners_drain =
            crate::chrome_debugger_bridge::drain_mutation_command_owners(
                crate::safety::OPERATOR_PANIC_K2_STOP_TIMEOUT,
            )
            .await;
        let chrome_mutation_command_owners_after =
            crate::chrome_debugger_bridge::mutation_command_owners_readback();
        let chrome_mutation_command_owners_terminal = chrome_mutation_command_owners_drain
            .fully_drained
            && chrome_mutation_command_owners_drain.failures.is_empty()
            && chrome_mutation_command_owners_drain.readback
                == chrome_mutation_command_owners_after
            && chrome_mutation_command_owners_after.registry_readback_healthy
            && chrome_mutation_command_owners_after
                .registry_readback_failure
                .is_none()
            && chrome_mutation_command_owners_after.queued_mutation_count == 0
            && chrome_mutation_command_owners_after.delivered_mutation_count == 0
            && chrome_mutation_command_owners_after.delivered_caller_timed_out_count == 0
            && chrome_mutation_command_owners_after
                .delivered_command_ids
                .is_empty();
        let (chrome_extension_after_command_drain, chrome_extension_after_command_drain_error) =
            match crate::chrome_debugger_bridge::operator_panic_readback().await {
                Ok(readback) => (Some(readback), None),
                Err(error) => (None, Some(chrome_debugger_bridge_error_detail(&error))),
            };
        let mut chrome_extension_mutation_owners = OperatorPanicChromeExtensionOwnersReadback {
            disable: chrome_extension_disable,
            disable_error: chrome_extension_disable_error,
            cleanup: chrome_extension_cleanup,
            cleanup_error: chrome_extension_cleanup_error,
            cdp_target_owner_reconciliation: chrome_extension_cdp_target_owner_reconciliation,
            cdp_target_owner_reconciliation_error:
                chrome_extension_cdp_target_owner_reconciliation_error,
            before_command_drain: chrome_extension_before_command_drain,
            before_command_drain_error: chrome_extension_before_command_drain_error,
            after_command_drain: chrome_extension_after_command_drain,
            after_command_drain_error: chrome_extension_after_command_drain_error,
            terminal: false,
        };
        chrome_extension_mutation_owners.terminal =
            operator_panic_chrome_extension_terminal(&chrome_extension_mutation_owners);
        if !chrome_extension_mutation_owners.terminal || !chrome_mutation_command_owners_terminal {
            synapse_action::record_operator_panic_safety_incident();
        }
        let prior_lease_owner_session_id = immediate
            .preempted_lease
            .as_ref()
            .and_then(|status| status.owner_session_id.clone())
            .filter(|session_id| {
                session_id.as_str() != synapse_action::OPERATOR_LEASE_OWNER_SESSION_ID
            });
        let payload = json!({
            "reason": "operator_hotkey",
            "mode": "kill",
            "grace_ms": 0,
            "prior_lease_owner_session_id": prior_lease_owner_session_id,
        });
        let before = json!({
            "source_of_truth": "synapse_action::lease + server::operator_panic_boundary MCP mutation registry + synapse_a11y durable browser-owner registry + Chrome debugger pending-command registry + extension chrome.storage.session durable-owner ledger/live readback + M1 CdpTargetOwner registry/CF_SESSIONS owner rows + CF_SESSIONS session lease row + reflex scheduler/emitter state + CF_ACTION_LOG",
            "immediate": &immediate,
            "mcp_mutation_activity_initial": &mcp_mutation_activity_initial,
            "chrome_extension_mutation_owners": &chrome_extension_mutation_owners,
            "durable_browser_mutation_owners_drain": &durable_browser_mutation_owners_drain,
            "durable_browser_mutation_owners_after": &durable_browser_mutation_owners_after,
            "durable_browser_mutation_owners_terminal": durable_browser_mutation_owners_terminal,
            "chrome_mutation_command_owners_drain": &chrome_mutation_command_owners_drain,
            "chrome_mutation_command_owners_after": &chrome_mutation_command_owners_after,
            "chrome_mutation_command_owners_terminal": chrome_mutation_command_owners_terminal,
        });
        let audit_intent_error = self
            .command_audit_intent(
                CommandAuditInput::mcp(
                    "operator_hotkey",
                    "panic_kill_all",
                    Some(synapse_action::OPERATOR_LEASE_OWNER_SESSION_ID.to_owned()),
                    None,
                    payload.clone(),
                    before.clone(),
                    Value::Null,
                    "pending",
                )
                .with_channel("operator_hotkey"),
            )
            .err()
            .map(|error| error.message.to_string());

        let (prior_lease_row_cleanup, prior_lease_row_cleanup_error) =
            match prior_lease_owner_session_id.as_deref() {
                Some(owner) => match super::session_continuity::delete_persisted_session_lease_row(
                    &self.m3_state_handle(),
                    owner,
                ) {
                    Ok(readback) => (Some(readback), None),
                    Err(error) => (None, Some(error)),
                },
                None => (None, None),
            };

        let (final_safety_sweep, final_safety_sweep_error) = if mcp_mutation_activity.quiescent
            && mcp_mutation_activity.error.is_none()
        {
            (Some(operator_panic_final_safety_sweep(self).await), None)
        } else {
            (
                    None,
                    Some(
                        "final K2 ReleaseAll/reflex/emitter sweep was not terminally ordered because MCP mutation activity did not reach stable zero"
                            .to_owned(),
                    ),
                )
        };

        // K2 intentionally retains the generation-tagged operator lease. The
        // unique last-completer token in safety.rs clears only its exact
        // generation after this transaction and its audit are proven terminal.
        let operator_lease_cleared = None;
        let lease_after = final_safety_sweep.as_ref().map_or_else(
            || synapse_action::input_lease_safety_snapshot().status,
            |sweep| sweep.lease_after.clone(),
        );
        let operator_lease_generation_after = final_safety_sweep
            .as_ref()
            .map_or_else(synapse_action::operator_panic_lease_generation, |sweep| {
                sweep.operator_lease_generation_after
            });
        let operator_panic_safety_after = synapse_action::operator_panic_safety_readback();
        let all_stopped = immediate.k1_safety_terminal
            && prior_lease_row_cleanup_error.is_none()
            && audit_intent_error.is_none()
            && mcp_mutation_activity.quiescent
            && mcp_mutation_activity.error.is_none()
            && final_safety_sweep_error.is_none()
            && final_safety_sweep
                .as_ref()
                .is_some_and(|sweep| sweep.terminal)
            && chrome_extension_mutation_owners.terminal
            && durable_browser_mutation_owners_terminal
            && chrome_mutation_command_owners_terminal
            && operator_panic_safety_after.pending
            && !operator_panic_safety_after.accounting_incident
            && operator_panic_k2_lease_retained(
                immediate.operator_panic_generation,
                operator_panic_safety_after.epoch,
                operator_lease_generation_after,
                &lease_after,
            );

        let mut response = OperatorPanicKillAllResponse {
            immediate,
            chrome_extension_mutation_owners,
            durable_browser_mutation_owners_drain,
            durable_browser_mutation_owners_after,
            durable_browser_mutation_owners_terminal,
            chrome_mutation_command_owners_drain,
            chrome_mutation_command_owners_after,
            chrome_mutation_command_owners_terminal,
            prior_lease_owner_session_id,
            prior_lease_row_cleanup,
            prior_lease_row_cleanup_error,
            operator_lease_cleared,
            lease_after,
            operator_panic_safety_after,
            mcp_mutation_activity,
            final_safety_sweep,
            final_safety_sweep_error,
            all_stopped,
            audit_intent_error,
            audit_final_error: None,
        };

        let after = json!({
            "source_of_truth": "synapse_action::lease + server::operator_panic_boundary MCP mutation registry + synapse_a11y durable browser-owner registry + Chrome debugger pending-command registry + extension chrome.storage.session durable-owner ledger/live readback + M1 CdpTargetOwner registry/CF_SESSIONS owner rows + CF_SESSIONS session lease row + reflex scheduler/emitter state + CF_ACTION_LOG",
            "response": &response,
        });
        response.audit_final_error = self
            .command_audit_final(
                CommandAuditInput::mcp(
                    "operator_hotkey",
                    "panic_kill_all",
                    Some(synapse_action::OPERATOR_LEASE_OWNER_SESSION_ID.to_owned()),
                    None,
                    payload,
                    before,
                    after,
                    if response.all_stopped { "ok" } else { "error" },
                )
                .with_channel("operator_hotkey"),
            )
            .err()
            .map(|error| error.message.to_string());
        if response.audit_final_error.is_some() {
            response.all_stopped = false;
        }

        if response.audit_intent_error.is_some() || response.audit_final_error.is_some() {
            tracing::error!(
                code = error_codes::SAFETY_OPERATOR_HOTKEY_FIRED,
                audit_intent_error = ?response.audit_intent_error,
                audit_final_error = ?response.audit_final_error,
                "operator hotkey panic audit write had errors"
            );
        }
        tracing::warn!(
            code = error_codes::SAFETY_OPERATOR_HOTKEY_FIRED,
            lease_after_held = response.lease_after.held,
            mcp_mutation_activity_quiescent = response.mcp_mutation_activity.quiescent,
            final_safety_sweep_terminal = response
                .final_safety_sweep
                .as_ref()
                .is_some_and(|sweep| sweep.terminal),
            chrome_extension_mutation_owners_terminal =
                response.chrome_extension_mutation_owners.terminal,
            durable_browser_mutation_owners_terminal =
                response.durable_browser_mutation_owners_terminal,
            chrome_mutation_command_owners_terminal =
                response.chrome_mutation_command_owners_terminal,
            all_stopped = response.all_stopped,
            "operator hotkey second-stage stop completed"
        );
        Ok(response)
    }
}
