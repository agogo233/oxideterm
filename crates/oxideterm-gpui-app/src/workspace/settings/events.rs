// Copyright (C) 2026 AnalyseDeCircuit
// SPDX-License-Identifier: GPL-3.0-only

//! Dispatches settings-entity events onto cross-system workspace side effects.
//! The Entity owns change detection; WorkspaceApp owns the shared settings
//! store, notices, and runtime handoff, so the handlers live with the app.

use super::*;
use oxideterm_gpui_settings_view::entity::SettingsCompletion;

impl WorkspaceApp {
    pub(in crate::workspace) fn handle_settings_workspace_event(
        &mut self,
        settings: Entity<SettingsWorkspaceEntity>,
        event: &SettingsWorkspaceEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            SettingsWorkspaceEvent::SubmitAiMcp => self.submit_ai_mcp_draft(cx),
            SettingsWorkspaceEvent::ExternalStoresChanged(change) => {
                let _ = self.reload_watched_stores(*change, cx);
            }
            SettingsWorkspaceEvent::HighlightDraftChanged(input) => {
                let Some(draft) = settings.read(cx).settings_entity_input_value(*input) else {
                    return;
                };
                let mut next = self.settings_store.settings().clone();
                if matches!(
                    apply_persisted_settings_input_draft(&mut next, *input, draft),
                    SettingsInputDraftApply::Applied
                ) && &next != self.settings_store.settings()
                {
                    match self.settings_store.replace_and_save(next) {
                        Ok(saved) => {
                            settings.update(cx, |settings, cx| {
                                settings.acknowledge_external_store_state();
                                settings.queue_highlight_preferences_refresh(cx);
                            });
                            if let Ok(value) = serde_json::to_value(saved.settings) {
                                self.emit_native_plugin_app_settings_changed(value, cx);
                            }
                        }
                        Err(error) => {
                            tracing::warn!(
                                error = %format!("{error:#}"),
                                "failed to save terminal highlight settings"
                            );
                        }
                    }
                }
            }
            SettingsWorkspaceEvent::RefreshTerminalHighlightPreferences => {
                self.apply_terminal_preferences_to_panes(cx);
            }
            SettingsWorkspaceEvent::DataDirectoryConfirmOpened => {
                self.reset_standard_confirm_focus();
                cx.notify();
            }
            _ => {
                let completions = settings.update(cx, |settings, _cx| {
                    settings.take_completions(*event, self.settings_store.path(), &self.i18n)
                });
                for completion in completions {
                    match completion {
                        SettingsCompletion::Edit(edit) => self.edit_settings(edit, cx),
                        SettingsCompletion::SaveTheme(save) => {
                            let mut message = None;
                            self.edit_settings(|settings| message = save(settings), cx);
                            if let Some(message) = message {
                                self.send_settings_notice(
                                    message,
                                    TerminalNoticeVariant::Success,
                                    cx,
                                );
                            }
                        }
                        SettingsCompletion::ApplyKeybindings(overrides) => {
                            self.apply_settings_keybinding_import(overrides, cx);
                        }
                        SettingsCompletion::Notice(message, variant) => {
                            let variant = match variant {
                                SettingsWorkspaceToast::Success => TerminalNoticeVariant::Success,
                                SettingsWorkspaceToast::Warning => TerminalNoticeVariant::Warning,
                                SettingsWorkspaceToast::Error => TerminalNoticeVariant::Error,
                            };
                            self.send_settings_notice(message, variant, cx);
                        }
                        SettingsCompletion::RefreshPortableStatus => {
                            self.refresh_portable_settings_snapshot(true, cx)
                        }
                    }
                }
            }
        }
    }

    fn apply_settings_keybinding_import(
        &mut self,
        overrides: serde_json::Map<String, serde_json::Value>,
        cx: &mut Context<Self>,
    ) {
        use crate::keybindings::{
            ACTION_DEFINITIONS, KeybindingSide, effective_combo, runtime_rebind_key_bindings,
        };
        let side = KeybindingSide::current();
        let previous = &self.settings_store.settings().keybindings.overrides;
        let bindings = ACTION_DEFINITIONS
            .iter()
            .flat_map(|definition| {
                let old = effective_combo(definition, previous, side);
                let new = effective_combo(definition, &overrides, side);
                runtime_rebind_key_bindings(&definition.id, old.as_ref(), new.as_ref())
            })
            .collect::<Vec<_>>();
        self.edit_settings(|settings| settings.keybindings.overrides = overrides, cx);
        Self::apply_runtime_key_bindings(bindings, cx);
    }

    pub(in crate::workspace) fn is_offline_mode(&self) -> bool {
        self.settings_store
            .settings()
            .general
            .effective_offline_mode()
    }

    pub(in crate::workspace) fn notify_offline_mode_blocked(&mut self, cx: &mut Context<Self>) {
        self.send_settings_notice(
            self.i18n.t("settings_view.general.offline_mode_blocked"),
            TerminalNoticeVariant::Warning,
            cx,
        );
    }
}
