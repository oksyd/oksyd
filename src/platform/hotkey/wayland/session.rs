use anyhow::{Context, Result};
use ashpd::desktop::{
    CreateSessionOptions, Session,
    global_shortcuts::{
        BindShortcutsOptions, ConfigureShortcutsOptions, GlobalShortcuts, ListShortcutsOptions,
    },
};
use futures_util::{
    StreamExt,
    future::{Either, select},
};

use super::{
    Actions, Authorization, Command, PortalBindings, PortalEvent, Worker, configuration_failed,
    gnome,
};

enum Next {
    Idle,
    Authorize(Authorization),
    Stop,
}

#[derive(Default)]
struct Registration {
    active: Actions,
    failed: Actions,
}

impl Registration {
    fn requested(&self, saved: Actions, request: Option<Authorization>) -> Actions {
        let existing = self.active.union(saved);
        request.map_or(existing, |new| existing.with(new.target))
    }

    // A cancelled addition must not disable an already functioning shortcut.
    // Only restore the previous session once; never repeat the failed prompt.
    fn reject(&mut self, intent: Option<Authorization>) -> bool {
        if let Some(new) = intent {
            self.failed = self.failed.with(new.target);
            return self.active != Actions::default();
        }
        self.failed = self.failed.union(self.active);
        if self.failed == Actions::default() {
            self.failed.launcher = true;
        }
        false
    }

    fn update(&mut self, requested: Actions, bindings: &PortalBindings) {
        let expected = self.failed.union(requested).union(bindings.managed);
        self.active = bindings.managed;
        self.failed = Actions {
            launcher: expected.launcher && bindings.launcher.is_none(),
            clipboard: expected.clipboard && bindings.clipboard.is_none(),
            // A managed screenshot action without an accelerator was disabled
            // in system settings. Only a missing registration is retryable.
            screenshot: expected.screenshot && !bindings.managed.screenshot,
        };
    }
}

impl Worker {
    fn confirmed(
        &self,
        registration: &mut Registration,
        requested: Actions,
        mut bindings: PortalBindings,
    ) {
        // GNOME omits actions whose accelerator was cleared. They still
        // belong to the system editor, not the first-time setup flow.
        if self.gnome {
            bindings.managed = bindings.managed.union(registration.active);
        }
        registration.update(requested, &bindings);
        self.publish(bindings, registration.failed);
    }

    pub(super) async fn run(&self) {
        let mut registration = Registration::default();
        let mut request = None;
        loop {
            match self.session(&mut registration, &mut request).await {
                Ok(Next::Authorize(next)) => {
                    request = Some(next);
                    continue;
                }
                Ok(Next::Stop) => return,
                Ok(Next::Idle) => {}
                Err(error) => {
                    crate::diagnostics::error("Wayland global shortcut", &format!("{error:#}"));
                    if registration.reject(request.take()) {
                        continue;
                    }
                }
            }
            self.publish(PortalBindings::default(), registration.failed);
            request = self.wait_for_authorization().await;
            if request.is_none() {
                return;
            }
        }
    }

    async fn wait_for_authorization(&self) -> Option<Authorization> {
        while let Ok(command) = self.commands.recv().await {
            match command {
                Command::Authorize(request) => return Some(request),
                Command::Configure => {
                    configuration_failed(&self.main, &"no active shortcut session");
                }
            }
        }
        None
    }

    async fn session(
        &self,
        registration: &mut Registration,
        request: &mut Option<Authorization>,
    ) -> Result<Next> {
        crate::platform::portal::ensure_host_app_registered().await?;
        let portal = GlobalShortcuts::new()
            .await
            .context("the desktop does not provide the GlobalShortcuts portal")?;
        let session = portal
            .create_session(CreateSessionOptions::default())
            .await
            .context("failed to create a global shortcut session")?;
        let outcome = self
            .bind_and_listen(&portal, &session, registration, request)
            .await;
        // A second session cannot grab the old session's keys on GNOME.
        // Explicitly close on rejection as well as successful replacement.
        if let Err(error) = session.close().await
            && outcome.is_ok()
        {
            anyhow::bail!("failed to close the global shortcut session: {error}");
        }
        outcome
    }

    async fn existing(
        &self,
        portal: &GlobalShortcuts,
        session: &Session<GlobalShortcuts>,
    ) -> Result<Actions> {
        let listed = portal
            .list_shortcuts(session, ListShortcutsOptions::default())
            .await?
            .response()?;
        let mut saved = PortalBindings::read(listed.shortcuts()).managed;
        if self.gnome {
            // ListShortcuts can omit cleared accelerators even when other
            // actions are present. Binding a subset would delete those IDs.
            saved = saved.union(gnome::saved_shortcuts()?);
        }
        Ok(saved)
    }

    async fn bind_and_listen(
        &self,
        portal: &GlobalShortcuts,
        session: &Session<GlobalShortcuts>,
        registration: &mut Registration,
        request: &mut Option<Authorization>,
    ) -> Result<Next> {
        let saved = self.existing(portal, session).await?;
        if self.gnome {
            // A desktop reset can remove actions without notifying this session.
            registration.active = saved;
        }
        let requested = registration.requested(saved, *request);
        if requested == Actions::default() {
            return Ok(Next::Idle);
        }
        let shortcuts = requested.shortcuts(request.filter(|new| !saved.contains(new.target)));
        let activations = portal
            .receive_activated()
            .await?
            .map(PortalEvent::Activated);
        let changes = portal
            .receive_shortcuts_changed()
            .await?
            .map(PortalEvent::ShortcutsChanged);
        let mut closed = session.receive_closed().await?;
        let events = futures_util::stream::select(activations, changes).take_until(closed.next());
        futures_util::pin_mut!(events);
        let handle = serde_json::to_value(session)?;
        let handle = handle
            .as_str()
            .context("invalid global shortcut session handle")?;
        let response = portal
            .bind_shortcuts(session, &shortcuts, None, BindShortcutsOptions::default())
            .await
            .context("failed to request global shortcuts")?
            .response()
            .context("the user or system rejected the shortcut binding")?;
        let mut bindings = PortalBindings::read(response.shortcuts());
        if let Some(new) = request.take()
            && self.gnome
            && !bindings.managed.contains(new.target)
            && gnome::saved_shortcuts().is_ok_and(|saved| saved.contains(new.target))
        {
            // An omitted first-time request is not evidence of consent.
            // Only mark it managed if GNOME really persisted its ID.
            bindings.managed = bindings.managed.with(new.target);
        }
        self.confirmed(registration, requested, bindings);

        loop {
            let command = std::pin::pin!(self.commands.recv());
            match select(command, events.next()).await {
                Either::Left((Ok(Command::Authorize(next)), _)) => {
                    return Ok(Next::Authorize(next));
                }
                Either::Left((Err(_), _)) => return Ok(Next::Stop),
                Either::Left((Ok(Command::Configure), _)) => {
                    if let Err(error) = portal
                        .configure_shortcuts(session, None, ConfigureShortcutsOptions::default())
                        .await
                    {
                        configuration_failed(&self.main, &error);
                    }
                }
                Either::Right((None, _)) => anyhow::bail!("the global shortcut session ended"),
                Either::Right((Some(event), _)) if event.belongs_to(handle) => match event {
                    PortalEvent::ShortcutsChanged(change) => {
                        self.confirmed(
                            registration,
                            requested,
                            PortalBindings::read(change.shortcuts()),
                        );
                    }
                    PortalEvent::Activated(event) => self.activate(event.shortcut_id()),
                },
                Either::Right(_) => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::HotkeyPreference;
    use crate::platform::hotkey::wayland::{CLIPBOARD, LAUNCHER, SCREENSHOT};
    use crate::ui::ShortcutTarget;

    const LAUNCH_ONLY: Actions = Actions {
        launcher: true,
        clipboard: false,
        screenshot: false,
    };
    const BOTH: Actions = Actions {
        launcher: true,
        clipboard: true,
        screenshot: false,
    };
    const ALL: Actions = Actions {
        screenshot: true,
        ..BOTH
    };

    fn clipboard() -> Authorization {
        Authorization {
            target: ShortcutTarget::Clipboard,
            suggestion: HotkeyPreference::from_ui_event("v", [false, false, false, true]).unwrap(),
        }
    }

    #[test]
    fn startup_only_restores_existing_actions_without_a_new_prompt() {
        let state = Registration::default();
        for saved in [Actions::default(), LAUNCH_ONLY, BOTH, ALL] {
            assert_eq!(state.requested(saved, None), saved);
        }
        let fresh = state.requested(Actions::default(), Some(clipboard()));
        assert!(!fresh.launcher);
        assert!(fresh.clipboard);
        assert!(!state.requested(Actions::default(), None).clipboard);
    }

    #[test]
    fn screenshot_authorization_preserves_existing_shortcuts_on_cancel_and_retry() {
        let mut state = Registration::default();
        let existing =
            PortalBindings::from_descriptions([(LAUNCHER, "Alt+Space"), (CLIPBOARD, "Super+V")]);
        state.update(BOTH, &existing);
        let request = Some(Authorization {
            target: ShortcutTarget::Screenshot,
            suggestion: HotkeyPreference::SCREENSHOT,
        });
        assert_eq!(state.requested(BOTH, request), ALL);
        assert!(state.reject(request));
        assert_eq!(state.requested(BOTH, None), BOTH);
        state.update(BOTH, &existing);
        assert_eq!(
            state.failed,
            Actions::default().with(ShortcutTarget::Screenshot)
        );
        let granted = PortalBindings::from_descriptions([
            (SCREENSHOT, "Super+Shift+S"),
            (LAUNCHER, "Alt+Space"),
            (CLIPBOARD, "Super+V"),
        ]);
        state.update(ALL, &granted);
        assert_eq!(state.active, ALL);
        assert_eq!(state.failed, Actions::default());
    }

    #[test]
    fn screenshot_only_sends_the_new_trigger_and_never_resubmits_it_on_restore() {
        let request = Authorization {
            target: ShortcutTarget::Screenshot,
            suggestion: HotkeyPreference::SCREENSHOT,
        };
        let submitted = serde_json::to_value(ALL.shortcuts(Some(request))).unwrap();
        assert_eq!(submitted[0][0], LAUNCHER);
        assert_eq!(submitted[1][0], CLIPBOARD);
        assert_eq!(submitted[2][0], SCREENSHOT);
        assert!(submitted[0][1].get("preferred_trigger").is_none());
        assert!(submitted[1][1].get("preferred_trigger").is_none());
        assert!(
            submitted[2][1]["preferred_trigger"]
                .to_string()
                .contains("SHIFT+LOGO+s")
        );
        let restored = serde_json::to_string(&ALL.shortcuts(None)).unwrap();
        assert!(!restored.contains("preferred_trigger"));
    }

    #[test]
    fn screenshot_denial_is_retryable_but_clearing_in_settings_is_not_an_error() {
        let mut state = Registration::default();
        let screenshot = Actions::default().with(ShortcutTarget::Screenshot);
        assert!(!state.reject(Some(Authorization {
            target: ShortcutTarget::Screenshot,
            suggestion: HotkeyPreference::SCREENSHOT,
        })));
        assert_eq!(state.failed, screenshot);
        assert_eq!(
            state.requested(Actions::default(), None),
            Actions::default()
        );
        state.update(screenshot, &PortalBindings::default());
        assert_eq!(state.failed, screenshot);
        assert_eq!(state.active, Actions::default());
        let cleared = PortalBindings::from_descriptions([(SCREENSHOT, " ")]);
        assert!(cleared.screenshot.is_none());
        state.update(screenshot, &cleared);
        assert_eq!(state.active, screenshot);
        assert_eq!(state.failed, Actions::default());
    }

    #[test]
    fn cancelled_clipboard_authorization_restores_only_the_launcher_once() {
        let mut state = Registration::default();
        let existing = PortalBindings::from_descriptions([(LAUNCHER, "Alt+Space")]);
        state.update(LAUNCH_ONLY, &existing);
        let request = Some(clipboard());
        assert_eq!(state.requested(Actions::default(), request), BOTH);
        assert!(state.reject(request));
        assert_eq!(state.requested(Actions::default(), None), LAUNCH_ONLY);
        state.update(LAUNCH_ONLY, &existing);
        assert!(!state.failed.launcher);
        assert!(state.failed.clipboard);
        assert_eq!(state.requested(LAUNCH_ONLY, request), BOTH);
        assert!(state.reject(request));
        assert!(!state.reject(None));
        assert_eq!(state.failed, BOTH);
    }

    #[test]
    fn retry_requires_confirmation_and_an_unassigned_system_key_remains_managed() {
        let mut state = Registration::default();
        assert!(!state.reject(Some(clipboard())));
        assert!(state.failed.clipboard);
        let partial = PortalBindings::from_descriptions([(LAUNCHER, "Alt+Space")]);
        state.update(BOTH, &partial);
        assert_eq!(state.active, LAUNCH_ONLY);
        assert!(state.failed.clipboard);
        let unassigned =
            PortalBindings::from_descriptions([(LAUNCHER, "Alt+Space"), (CLIPBOARD, "")]);
        state.update(BOTH, &unassigned);
        assert_eq!(state.active, BOTH);
        assert!(state.failed.clipboard);
        let confirmed =
            PortalBindings::from_descriptions([(LAUNCHER, "Alt+Space"), (CLIPBOARD, "Super+V")]);
        state.update(BOTH, &confirmed);
        assert_eq!(state.failed, Actions::default());
    }
}
