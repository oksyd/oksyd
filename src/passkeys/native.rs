use std::{
    io::{self, BufReader, BufWriter},
    path::Path,
    sync::{Arc, Mutex},
};

use anyhow::{Context, Result};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use zeroize::Zeroizing;

use crate::{
    APP_ID,
    i18n::{
        self, ActiveWebAuthnMessages, LanguagePreference, NativeText, Preferences, native_text,
    },
    ui::{I18n, OksydTheme, PasskeyChoice, PasskeyPrompt},
};

use super::{
    engine::{Authorization, Authorizer, BlockingReason, PromptContext, process},
    protocol::{NativeResponse, Operation, read_message, write_message},
    vault::{CredentialSummary, VaultSession, default_vault_path},
};

pub struct SlintAuthorizer;

impl Authorizer for SlintAuthorizer {
    fn authorize(&self, context: &PromptContext, vault_path: &Path) -> Result<Authorization> {
        let prompt =
            PasskeyPrompt::new().context("failed to create the passkey authorization window")?;
        let (preferences, warning) = Preferences::load_resilient()?;
        match preferences.language() {
            LanguagePreference::System => {
                i18n::record_resolved_language(LanguagePreference::System);
            }
            language => i18n::activate(language)?,
        }
        if let Some(warning) = warning {
            crate::diagnostics::warn("preferences", &format!("{warning:#}"));
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        slint::set_xdg_app_id(APP_ID).context("failed to set the passkey window application ID")?;
        prompt
            .global::<OksydTheme>()
            .set_mode(preferences.theme().ui_index());
        let messages = prompt.global::<I18n>();
        prompt.set_operation_title(match context.operation {
            super::protocol::Operation::Create => messages.invoke_save_passkey(),
            super::protocol::Operation::Get => messages.invoke_use_passkey(),
        });
        prompt.set_site_name(display_site(context).into());
        prompt.set_origin(context.origin.clone().into());
        prompt.set_account_name(context.account_name.clone().into());
        prompt.set_setup_vault(
            !context.vault_exists
                && matches!(context.operation, super::protocol::Operation::Create),
        );
        if context.blocking_reason == Some(BlockingReason::VaultNotConfigured) {
            prompt.set_blocking_message(messages.invoke_vault_not_configured());
        }

        let state = Arc::new(Mutex::new(PromptState::default()));
        wire_password_policy(&prompt);
        wire_approval(&prompt, state.clone(), context, vault_path);
        wire_completion(&prompt, state.clone());

        prompt
            .show()
            .context("failed to show the passkey authorization window")?;
        prompt.invoke_focus_primary_control();
        slint::run_event_loop_until_quit()
            .context("the passkey authorization event loop exited unexpectedly")?;
        prompt.set_password("".into());
        prompt.set_password_confirmation("".into());

        Ok(state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .outcome
            .take()
            .unwrap_or(Authorization::Denied))
    }
}

fn wire_password_policy(prompt: &PasskeyPrompt) {
    let weak = prompt.as_weak();
    prompt.on_password_edited(move |password| {
        if let Some(prompt) = weak.upgrade() {
            prompt.set_password_policy_valid(password.chars().count() >= 12);
        }
    });
}

#[derive(Default)]
struct PromptState {
    unlocked: Option<VaultSession>,
    choices: Vec<CredentialSummary>,
    outcome: Option<Authorization>,
}

struct UnlockContext {
    operation: Operation,
    rp_id: String,
    allow_credential_ids: Option<Vec<Vec<u8>>>,
}

fn wire_approval(
    prompt: &PasskeyPrompt,
    state: Arc<Mutex<PromptState>>,
    context: &PromptContext,
    vault_path: &Path,
) {
    let weak = prompt.as_weak();
    let path = vault_path.to_path_buf();
    let setup = !context.vault_exists && matches!(context.operation, Operation::Create);
    let unlock = Arc::new(UnlockContext {
        operation: context.operation,
        rp_id: context.rp_id.clone(),
        allow_credential_ids: context.allow_credential_ids.clone(),
    });
    prompt.on_approve(move |password, confirmation, selected_index| {
        let Some(prompt) = weak.upgrade() else {
            return;
        };
        if prompt.get_busy() {
            return;
        }

        if prompt.get_show_choices() {
            approve_selected_choice(&prompt, &state, selected_index);
            return;
        }

        let password = Zeroizing::new(password.to_string());
        if !validate_setup_password(&prompt, &password, &confirmation, setup) {
            return;
        }

        prompt.set_error_text("".into());
        prompt.set_busy(true);
        let path = path.clone();
        let weak = prompt.as_weak();
        let state = Arc::clone(&state);
        let unlock = Arc::clone(&unlock);
        crate::worker::run(
            "oksyd-passkey-unlock",
            move || {
                if setup {
                    VaultSession::create(path, &password)
                } else {
                    VaultSession::open(path, &password)
                }
            },
            move |result| {
                if let Some(prompt) = weak.upgrade() {
                    finish_unlock(&prompt, &state, &unlock, result);
                }
            },
        );
    });
}

fn approve_selected_choice(
    prompt: &PasskeyPrompt,
    state: &Arc<Mutex<PromptState>>,
    selected_index: i32,
) {
    let mut state = state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(selected_id) = usize::try_from(selected_index)
        .ok()
        .and_then(|index| state.choices.get(index))
        .map(|summary| summary.credential_id.clone())
    else {
        prompt.set_error_text(prompt.global::<I18n>().invoke_choose_account());
        return;
    };
    let Some(mut session) = state.unlocked.take() else {
        prompt.set_error_text(prompt.global::<I18n>().invoke_vault_session_expired());
        return;
    };
    session.select_credential(Some(selected_id));
    state.outcome = Some(Authorization::Approved(session));
    drop(state);
    close_prompt(prompt);
}

fn validate_setup_password(
    prompt: &PasskeyPrompt,
    password: &str,
    confirmation: &str,
    setup: bool,
) -> bool {
    let messages = prompt.global::<I18n>();
    let message = if setup && password.chars().count() < 12 {
        Some(messages.invoke_vault_password_too_short())
    } else if setup && password != confirmation {
        Some(messages.invoke_passwords_do_not_match())
    } else {
        None
    };
    if let Some(message) = message {
        prompt.set_error_text(message);
        prompt.invoke_focus_password();
        return false;
    }
    true
}

fn finish_unlock(
    prompt: &PasskeyPrompt,
    state: &Arc<Mutex<PromptState>>,
    context: &UnlockContext,
    result: Result<VaultSession>,
) {
    prompt.set_busy(false);
    if state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .outcome
        .is_some()
    {
        return;
    }
    prompt.set_password("".into());
    prompt.set_password_confirmation("".into());
    let session = match result {
        Ok(session) => session,
        Err(error) => {
            crate::diagnostics::warn("passkey vault unlock", &format!("{error:#}"));
            let message = if error.is::<crate::worker::WorkerFailure>() {
                native_text(NativeText::PasskeyOperationFailed).into()
            } else {
                prompt.global::<I18n>().invoke_vault_unlock_failed()
            };
            prompt.set_error_text(message);
            prompt.invoke_focus_password();
            return;
        }
    };

    if matches!(context.operation, Operation::Create) {
        state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .outcome = Some(Authorization::Approved(session));
        close_prompt(prompt);
        return;
    }
    finish_authentication_unlock(prompt, state, session, context);
}

fn finish_authentication_unlock(
    prompt: &PasskeyPrompt,
    state: &Arc<Mutex<PromptState>>,
    mut session: VaultSession,
    context: &UnlockContext,
) {
    let choices = session.summaries_for(&context.rp_id, context.allow_credential_ids.as_deref());
    if choices.is_empty() {
        prompt.set_blocking_message(prompt.global::<I18n>().invoke_no_passkey_for_site());
        prompt.invoke_focus_primary_control();
        return;
    }
    if choices.len() == 1 {
        session.select_credential(Some(choices[0].credential_id.clone()));
        state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .outcome = Some(Authorization::Approved(session));
        close_prompt(prompt);
        return;
    }

    let unnamed_account = prompt.global::<I18n>().invoke_unnamed_account();
    prompt.set_choices(ModelRc::new(VecModel::from(
        choices
            .iter()
            .map(|choice| PasskeyChoice {
                id: SharedString::from(
                    data_encoding::BASE64URL_NOPAD.encode(&choice.credential_id),
                ),
                title: choice
                    .label()
                    .map_or_else(|| unnamed_account.clone(), SharedString::from),
                subtitle: SharedString::from(&choice.rp_id),
            })
            .collect::<Vec<_>>(),
    )));
    prompt.set_selected_index(0);
    prompt.set_show_choices(true);
    prompt.invoke_focus_primary_control();
    let mut state = state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    state.unlocked = Some(session);
    state.choices = choices;
}

fn wire_completion(prompt: &PasskeyPrompt, state: Arc<Mutex<PromptState>>) {
    let weak = prompt.as_weak();
    let fallback_state = state.clone();
    prompt.on_use_firefox(move || {
        fallback_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .outcome = Some(Authorization::Fallback);
        if let Some(prompt) = weak.upgrade() {
            close_prompt(&prompt);
        }
    });

    let weak = prompt.as_weak();
    let cancel_state = state.clone();
    prompt.on_cancel(move || {
        cancel_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .outcome = Some(Authorization::Denied);
        if let Some(prompt) = weak.upgrade() {
            close_prompt(&prompt);
        }
    });

    prompt.window().on_close_requested(move || {
        state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .outcome = Some(Authorization::Denied);
        // The close response already hides the window.
        let _ = slint::quit_event_loop();
        slint::CloseRequestResponse::HideWindow
    });
}

fn close_prompt(prompt: &PasskeyPrompt) {
    let _ = prompt.hide();
    let _ = slint::quit_event_loop();
}

fn display_site(context: &PromptContext) -> String {
    if context.rp_name.trim().is_empty() {
        context.rp_id.chars().take(80).collect()
    } else {
        context.rp_name.chars().take(80).collect()
    }
}

/// Runs one Firefox Native Messaging request on stdin/stdout.
///
/// # Errors
///
/// Returns an error if framing, disconnect monitoring or writing the response fails.
pub fn run() -> Result<()> {
    let (preferences, warning) = Preferences::load_resilient()?;
    i18n::record_resolved_language(preferences.language());
    if let Some(warning) = warning {
        crate::diagnostics::warn("preferences", &format!("{warning:#}"));
    }
    let mut reader = BufReader::new(io::stdin().lock());
    let request = read_message(&mut reader)?;
    drop(reader);
    monitor_browser_disconnect()?;
    let id = request.id.clone();
    let vault_path = default_vault_path()?;
    let response = process(
        request,
        &vault_path,
        &SlintAuthorizer,
        &ActiveWebAuthnMessages,
    )
    .unwrap_or_else(|error| {
        crate::diagnostics::error("passkey operation", &format!("{error:#}"));
        NativeResponse::error(
            id,
            "UnknownError",
            native_text(NativeText::PasskeyOperationFailed),
            false,
        )
    });
    let mut writer = BufWriter::new(io::stdout().lock());
    write_message(&mut writer, &response)
}

fn monitor_browser_disconnect() -> Result<()> {
    std::thread::Builder::new()
        .name("oksyd-browser-disconnect".into())
        .spawn(|| {
            use std::io::Read;

            let mut byte = [0_u8; 1];
            loop {
                match io::stdin().read(&mut byte) {
                    Ok(0) => {
                        let _ = slint::invoke_from_event_loop(|| {
                            let _ = slint::quit_event_loop();
                        });
                        break;
                    }
                    Ok(_) => {}
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    Err(_) => {
                        let _ = slint::invoke_from_event_loop(|| {
                            let _ = slint::quit_event_loop();
                        });
                        break;
                    }
                }
            }
        })
        .context("failed to monitor browser connection")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        Arc, Mutex, NativeText, Operation, PasskeyPrompt, PromptState, UnlockContext,
        finish_unlock, native_text,
    };

    #[test]
    fn failed_unlock_allows_retry_without_approving() -> Result<(), Box<dyn std::error::Error>> {
        let _runtime = slint_snapshot::SnapshotRuntime::new()?;
        let prompt = PasskeyPrompt::new()?;
        prompt.set_busy(true);
        prompt.set_setup_vault(true);
        prompt.set_password("test input".into());
        prompt.set_password_confirmation("test input".into());
        let state = Arc::new(Mutex::new(PromptState::default()));
        let context = UnlockContext {
            operation: Operation::Create,
            rp_id: "example.test".into(),
            allow_credential_ids: None,
        };

        let result = pollster::block_on(crate::worker::unblock("test-passkey-unlock", || {
            panic!("simulated worker failure")
        }));
        finish_unlock(&prompt, &state, &context, result);

        assert!(!prompt.get_busy());
        assert_eq!(
            prompt.get_error_text().as_str(),
            native_text(NativeText::PasskeyOperationFailed)
        );
        assert!(prompt.get_password().is_empty());
        assert!(prompt.get_password_confirmation().is_empty());
        let state = state.lock().unwrap();
        assert!(state.outcome.is_none());
        assert!(state.unlocked.is_none());
        Ok(())
    }
}
