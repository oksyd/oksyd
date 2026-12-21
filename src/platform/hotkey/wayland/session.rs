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
use crate::ui::ShortcutTarget;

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
            bindings.managed = bindings.managed.union(requested);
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
        if self.gnome && listed.shortcuts().is_empty() {
            return gnome::saved_shortcuts();
        }
        Ok(PortalBindings::read(listed.shortcuts()).managed)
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
        let mut hints = self
            .preferences
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .shortcuts();
        if let Some(new) = request {
            match new.target {
                ShortcutTarget::Launcher => hints.launcher = new.suggestion,
                ShortcutTarget::Clipboard => hints.clipboard = new.suggestion,
            }
        }
        let shortcuts = requested.shortcuts(hints);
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
        *request = None;
        self.confirmed(
            registration,
            requested,
            PortalBindings::read(response.shortcuts()),
        );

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
    use crate::platform::hotkey::wayland::{CLIPBOARD, LAUNCHER};

    const LAUNCH_ONLY: Actions = Actions {
        launcher: true,
        clipboard: false,
    };
    const BOTH: Actions = Actions {
        launcher: true,
        clipboard: true,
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
        for saved in [Actions::default(), LAUNCH_ONLY, BOTH] {
            assert_eq!(state.requested(saved, None), saved);
        }
        let fresh = state.requested(Actions::default(), Some(clipboard()));
        assert!(!fresh.launcher);
        assert!(fresh.clipboard);
        assert!(!state.requested(Actions::default(), None).clipboard);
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
