//! The "Configure Cloud Sync" dialog.

use gpui::{DismissEvent, EventEmitter, FocusHandle, Focusable};
use ui::{Modal, ModalFooter, ModalHeader, Section};
use ui_input::InputField;
use workspace::ModalView;
use zzed_sync::normalize_database_url;

use super::*;

pub(super) struct ConfigureModal {
    database_url: Entity<InputField>,
    auth_token: Entity<InputField>,
    passphrase: Entity<InputField>,
    /// What's in use now. Its token and passphrase stay when their fields are left empty.
    current: Option<SyncConfig>,
    error: Option<SharedString>,
    save: Option<Task<()>>,
}

pub(super) fn open(workspace: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
    let Some(sync) = try_global(cx) else {
        return;
    };
    let current = sync.read(cx).config.clone();
    let database_url = sync.read(cx).database_url.clone();
    workspace.toggle_modal(window, cx, |window, cx| {
        ConfigureModal::new(current, database_url, window, cx)
    });
}

impl ConfigureModal {
    fn new(
        current: Option<SyncConfig>,
        database_url: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut field = |label: &'static str, placeholder: &str, tab_index, masked| {
            cx.new(|cx| {
                InputField::new(window, cx, placeholder)
                    .label(label)
                    .tab_index(tab_index)
                    .masked(masked)
            })
        };
        let secret_placeholder = |placeholder| {
            if current.is_some() {
                "Leave empty to keep the current one"
            } else {
                placeholder
            }
        };
        let this = Self {
            database_url: field("Database URL", "libsql://zzed-sync-you.turso.io", 1, false),
            auth_token: field(
                "Database Token",
                secret_placeholder("From: turso db tokens create zzed-sync"),
                2,
                true,
            ),
            passphrase: field(
                "Encryption Passphrase",
                secret_placeholder("The same one on every device"),
                3,
                true,
            ),
            current,
            error: None,
            save: None,
        };
        if let Some(database_url) = database_url {
            this.database_url.update(cx, |field, cx| {
                field.set_text(&database_url, window, cx);
            });
        }
        this
    }

    fn entered_config(&self, cx: &App) -> Result<SyncConfig> {
        let database_url = normalize_database_url(&self.database_url.read(cx).text(cx))?;
        let current = self.current.as_ref();
        let secret = |field: &Entity<InputField>, kept: Option<&String>, missing: &'static str| {
            let text = field.read(cx).text(cx);
            if text.trim().is_empty() {
                kept.cloned().context(missing)
            } else {
                Ok(text)
            }
        };
        // The token belongs to one database, so it isn't sent to another host.
        let current_token = current
            .filter(|current| current.database_url == database_url)
            .map(|current| &current.auth_token);
        Ok(SyncConfig {
            auth_token: secret(&self.auth_token, current_token, "Enter the database token")?
                .trim()
                .to_string(),
            passphrase: secret(
                &self.passphrase,
                current.map(|current| &current.passphrase),
                "Enter a passphrase",
            )?,
            database_url,
        })
    }

    fn confirm(&mut self, _: &menu::Confirm, _window: &mut Window, cx: &mut Context<Self>) {
        if self.save.is_some() {
            return;
        }
        let config = match self.entered_config(cx) {
            Ok(config) => config,
            Err(error) => {
                self.error = Some(error.to_string().into());
                cx.notify();
                return;
            }
        };
        let Some(sync) = try_global(cx) else {
            return;
        };
        self.error = None;
        let step = Step::Connect {
            http_client: sync.read(cx).http_client.clone(),
            config: config.clone(),
            device_id: sync.read(cx).device_id.clone(),
        };
        self.save = Some(cx.spawn(async move |this, cx| {
            let connect = cx.background_spawn(step.run()).fuse();
            let timeout = cx.background_executor().timer(STEP_TIMEOUT).fuse();
            futures::pin_mut!(connect, timeout);
            let connected = futures::select_biased! {
                result = connect => result.map_err(anyhow::Error::from),
                _ = timeout => Err(anyhow::anyhow!("Turso didn't answer in time")),
            };
            let result = match connected {
                Ok(StepResult::Connected(client)) => {
                    sync.update(cx, |sync, cx| sync.configure(config, client, cx))
                        .await
                }
                Ok(_) => Ok(()),
                Err(error) => Err(error),
            };
            this.update(cx, |this, cx| {
                this.save = None;
                match result {
                    Ok(()) => cx.emit(DismissEvent),
                    Err(error) => this.error = Some(format!("{error:#}").into()),
                }
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }
}

impl EventEmitter<DismissEvent> for ConfigureModal {}

impl Focusable for ConfigureModal {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.database_url.focus_handle(cx)
    }
}

impl ModalView for ConfigureModal {}

impl Render for ConfigureModal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_saving = self.save.is_some();
        v_flex()
            .id("zzed-configure-cloud-sync")
            .key_context("ZzedConfigureCloudSync")
            .w(rems(32.))
            .elevation_3(cx)
            .on_action(cx.listener(Self::confirm))
            .on_action(cx.listener(|_, _: &menu::Cancel, _, cx| cx.emit(DismissEvent)))
            .on_action(|_: &menu::SelectNext, window, cx| window.focus_next(cx))
            .on_action(|_: &menu::SelectPrevious, window, cx| window.focus_prev(cx))
            .child(
                Modal::new("zzed-configure-cloud-sync-modal", None)
                    .header(
                        ModalHeader::new()
                            .headline("Configure Cloud Sync")
                            .description(
                                "Copies agent sessions to your own Turso database, encrypted \
                                 on this device. Everything keeps working without it.",
                            )
                            .show_dismiss_button(true),
                    )
                    .section(
                        Section::new().child(
                            v_flex()
                                .gap_3()
                                .child(self.database_url.clone())
                                .child(self.auth_token.clone())
                                .child(self.passphrase.clone())
                                .child(
                                    Label::new(
                                        "Titles, paths and transcripts can't be recovered \
                                         without the passphrase. All three are kept in your \
                                         system keychain.",
                                    )
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                                )
                                .children(self.error.clone().map(|error| {
                                    Label::new(error).size(LabelSize::Small).color(Color::Error)
                                })),
                        ),
                    )
                    .footer(
                        ModalFooter::new().end_slot(
                            h_flex()
                                .gap_1()
                                .child(
                                    Button::new("cancel-cloud-sync", "Cancel")
                                        .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))),
                                )
                                .child(
                                    Button::new(
                                        "save-cloud-sync",
                                        if is_saving { "Checking…" } else { "Save" },
                                    )
                                    .style(ButtonStyle::Filled)
                                    .disabled(is_saving)
                                    .on_click(cx.listener(
                                        |this, _, window, cx| {
                                            this.confirm(&menu::Confirm, window, cx)
                                        },
                                    )),
                                ),
                        ),
                    ),
            )
    }
}
