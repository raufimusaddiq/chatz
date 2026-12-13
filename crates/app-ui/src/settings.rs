//! Settings screen, account removal, and local settings persistence helpers.

use std::path::Path;

use chat_core::{AppAction, AuthState, Platform, Settings, Store, StoreJob, seed_purge_needed};
use rune::tok::{self, Theme, radius, space, type_};
use rune::{El, ScrollSpec, SystemMaterial, col, el, row, text};

use crate::auth::{begin_sign_in, sign_out_platform};
use crate::{
    ALL_PLATFORMS, JobPlaced, PendingJob, Screen, Ui, held_job_platform, platform_label,
    prune_buffered_events, queue_job,
};

pub(crate) fn settings_view(s: &Ui, t: Theme) -> El {
    let mut body = col()
        .key("settings-body")
        .w(720.0)
        .h_full()
        .min_h(0.0)
        .gap(space::S2)
        .scroll(ScrollSpec {
            stick_bottom: false,
        });

    let mut accounts = col()
        .key("settings-accounts")
        .w_full()
        .padding(12.0)
        .gap(space::S2)
        .radius(radius::LG)
        .fill(t.card)
        .border(1.0, t.card_border)
        .child(text("Accounts").font(type_::TITLE).color(t.text));
    for platform in ALL_PLATFORMS {
        let connected = s.app.auth_state(platform) == AuthState::Connected;
        let status = if connected {
            "Signed in on this device"
        } else {
            "Not signed in"
        };
        accounts = accounts.child(
            row()
                .key(format!("settings-account-{}", platform.as_str()))
                .w_full()
                .h(38.0)
                .gap(space::S2)
                .center_y()
                .child(
                    col()
                        .grow(1.0)
                        .shrink()
                        .min_w(0.0)
                        .gap(1.0)
                        .child(
                            text(platform_label(platform))
                                .font(type_::BODY)
                                .color(t.text),
                        )
                        .child(
                            text(status.to_owned())
                                .font(type_::LABEL)
                                .color(t.text_secondary),
                        ),
                )
                .child(
                    row()
                        .key(format!("settings-remove-{}", platform.as_str()))
                        .role("button")
                        .label("Remove data")
                        .h(30.0)
                        .px(12.0)
                        .center()
                        .radius(radius::MD)
                        .fill(t.card)
                        .border(1.0, t.card_border)
                        .hover(t.hover)
                        .on_press(move |s: &mut Ui| s.purge_confirm = Some(platform))
                        .child(
                            text("Remove data")
                                .font(type_::LABEL)
                                .color(t.text_secondary),
                        ),
                )
                .child(
                    row()
                        .key(format!("settings-action-{}", platform.as_str()))
                        .role("button")
                        .label(if connected { "Sign out" } else { "Sign in" })
                        .h(30.0)
                        .px(12.0)
                        .center()
                        .radius(radius::MD)
                        .fill(if connected {
                            t.bg
                        } else {
                            tok::accent(0, true)
                        })
                        .hover(t.hover)
                        .on_press(move |s: &mut Ui| {
                            if s.app.auth_state(platform) == AuthState::Connected {
                                sign_out_platform(s, platform);
                            } else {
                                begin_sign_in(s, platform);
                            }
                        })
                        .child(
                            text(if connected { "Sign out" } else { "Sign in" })
                                .font(type_::LABEL)
                                .color(if connected {
                                    t.text_secondary
                                } else {
                                    rune::Color::WHITE
                                }),
                        ),
                ),
        );
        if s.purge_confirm == Some(platform) {
            accounts = accounts.child(
                row()
                    .key(format!("settings-confirm-{}", platform.as_str()))
                    .w_full()
                    .padding(8.0)
                    .gap(space::S2)
                    .center_y()
                    .radius(radius::MD)
                    .fill(tok::accent(2, true).alpha(0.15))
                    .child(
                        text(format!(
                            "Delete every {} room and message on this device?",
                            platform_label(platform)
                        ))
                        .font(type_::LABEL)
                        .color(tok::accent(2, true))
                        .wrap(),
                    )
                    .child(el().grow(1.0))
                    .child(
                        row()
                            .key(format!("settings-confirm-delete-{}", platform.as_str()))
                            .role("button")
                            .label("Delete")
                            .h(28.0)
                            .px(10.0)
                            .center()
                            .radius(radius::MD)
                            .fill(tok::accent(2, true))
                            .on_press(move |s: &mut Ui| remove_platform_data(s, platform))
                            .child(text("Delete").font(type_::LABEL).color(rune::Color::WHITE)),
                    )
                    .child(
                        row()
                            .key(format!("settings-confirm-cancel-{}", platform.as_str()))
                            .role("button")
                            .label("Cancel")
                            .h(28.0)
                            .px(10.0)
                            .center()
                            .radius(radius::MD)
                            .fill(t.card)
                            .on_press(|s: &mut Ui| s.purge_confirm = None)
                            .child(text("Cancel").font(type_::LABEL).color(t.text_secondary)),
                    ),
            );
        }
    }
    body = body.child(accounts);

    let mut notifications = col()
        .key("settings-notifications")
        .w_full()
        .padding(12.0)
        .gap(space::S2)
        .radius(radius::LG)
        .fill(t.card)
        .border(1.0, t.card_border)
        .child(text("Notifications").font(type_::TITLE).color(t.text));
    notifications = notifications
        .child(setting_toggle(
            "settings-toggle-notifications",
            "Desktop notifications",
            "Show a native toast for new messages.",
            s.settings.notifications,
            t,
            toggle_notifications,
        ))
        .child(setting_toggle(
            "settings-toggle-previews",
            "Message previews",
            "Off shows the sender only, never the message body.",
            s.settings.previews,
            t,
            toggle_previews,
        ));
    body = body.child(notifications);

    body = body.child(
        col()
            .key("settings-general")
            .w_full()
            .padding(12.0)
            .gap(space::S2)
            .radius(radius::LG)
            .fill(t.card)
            .border(1.0, t.card_border)
            .child(text("General").font(type_::TITLE).color(t.text))
            .child(setting_toggle(
                "settings-toggle-start-minimized",
                "Start minimized to tray",
                "Open without a window; use the tray icon to show ChatMux.",
                s.settings.start_minimized,
                t,
                toggle_start_minimized,
            )),
    );

    body = body.child(
        col()
            .key("settings-data")
            .w_full()
            .padding(12.0)
            .gap(space::S2)
            .radius(radius::LG)
            .fill(t.card)
            .border(1.0, t.card_border)
            .child(text("Data location").font(type_::TITLE).color(t.text))
            .child(data_path_row(
                "settings-open-app-folder",
                "App data (settings, database, Telegram session)",
                &s.data_dir,
                t,
                open_data_folder,
            ))
            .child(data_path_row(
                "settings-open-sidecar-folder",
                "Sidecar data (WhatsApp, Instagram, Messenger)",
                &s.sidecar_dir,
                t,
                open_sidecar_folder,
            ))
            .child(data_path_row(
                "settings-open-logs-folder",
                "Logs (sidecar + provider/sync events)",
                &s.sidecar_dir.join("logs"),
                t,
                open_logs_folder,
            )),
    );

    body = body.child(
        col()
            .key("settings-about")
            .w_full()
            .padding(12.0)
            .gap(2.0)
            .radius(radius::LG)
            .fill(t.card)
            .border(1.0, t.card_border)
            .child(text("About").font(type_::TITLE).color(t.text))
            .child(
                text(format!("ChatMux {}", env!("CARGO_PKG_VERSION")))
                    .font(type_::LABEL)
                    .color(t.text)
                    .key("settings-version"),
            )
            .child(
                text(format!("Laws proven: {}", laws_proven()))
                    .font(type_::LABEL)
                    .color(t.text_secondary)
                    .key("settings-laws"),
            ),
    );

    col()
        .key("settings-screen")
        .w_full()
        .h_full()
        .system_material(SystemMaterial::Glass)
        .fill(t.bg.alpha(0.94))
        .child(
            row()
                .key("settings-header")
                .w_full()
                .h(58.0)
                .px(16.0)
                .gap(space::S2)
                .center_y()
                .fill(t.card.alpha(0.4))
                .child(
                    row()
                        .key("settings-back")
                        .role("button")
                        .label("Back")
                        .h(30.0)
                        .px(12.0)
                        .center()
                        .radius(radius::MD)
                        .hover(t.hover)
                        .on_press(|s: &mut Ui| s.screen = Screen::Main)
                        .child(text("Back").font(type_::LABEL).color(t.text_secondary)),
                )
                .child(text("Settings").font(type_::TITLE).color(t.text)),
        )
        .child(el().w_full().h(1.0).fill(t.separator))
        .child(
            row()
                .key("settings-scroll")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .child(col().grow(1.0).h_full())
                .child(body)
                .child(col().grow(1.0).h_full()),
        )
}

fn setting_toggle(
    key: &'static str,
    title: &'static str,
    hint: &'static str,
    value: bool,
    t: Theme,
    action: fn(&mut Ui),
) -> El {
    row()
        .key(key)
        .w_full()
        .h(44.0)
        .gap(space::S2)
        .center_y()
        .child(
            col()
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .gap(1.0)
                .child(text(title).font(type_::BODY).color(t.text))
                .child(
                    text(hint.to_owned())
                        .font(type_::LABEL)
                        .color(t.text_secondary),
                ),
        )
        .child(
            row()
                .key(format!("{key}-value"))
                .role("button")
                .label(if value { "On" } else { "Off" })
                .h(28.0)
                .px(12.0)
                .center()
                .radius(radius::MD)
                .fill(if value { tok::accent(0, true) } else { t.bg })
                .border(1.0, t.card_border)
                .hover(t.hover)
                .on_press(action)
                .child(
                    text(if value { "On" } else { "Off" })
                        .font(type_::LABEL)
                        .color(if value {
                            rune::Color::WHITE
                        } else {
                            t.text_secondary
                        }),
                ),
        )
}

/// Settings > Remove data: purge that platform's SQLite rows (transaction, FTS
/// included), sign it out, then clear its rooms/messages/unread in the model.
fn remove_platform_data(s: &mut Ui, platform: Platform) {
    // T-36 FIX (round 2): purge end to end — drop this platform's held jobs
    // and buffered provider events first, so nothing re-inserts rows after
    // the purge job (store_purge_after_queue covers queued, held and
    // buffered work).
    s.pending_jobs
        .retain(|job| held_job_platform(job) != platform);
    prune_buffered_events(s, platform);
    // The purge is a writer job, ordered behind every job queued before it:
    // nothing of that platform survives. A gone worker or a full overflow
    // buffer settles it synchronously.
    match queue_job(s, || StoreJob::Purge(platform)) {
        JobPlaced::Queued => {}
        JobPlaced::Held => s.pending_jobs.push_back(PendingJob::Purge(platform)),
        JobPlaced::SyncNow => {
            if let Some(store) = s.store.as_ref()
                && let Err(error) = store.purge_platform(platform)
            {
                s.store_error = Some(format!("remove data failed: {error}"));
                s.purge_confirm = None;
                return;
            }
        }
    }
    sign_out_platform(s, platform);
    s.app.reduce(AppAction::PlatformPurged { platform });
    s.avatar_paths.retain(|(p, _), _| *p != platform);
    s.avatar_inflight
        .retain(|_, owner| owner.platform != platform);
    if platform == Platform::WhatsApp {
        s.wa_avatar_queried.clear();
    }
    if s.selected.as_ref().is_some_and(|(p, _)| *p == platform) {
        s.selected = None;
    }
    s.purge_confirm = None;
    s.screen = Screen::Settings;
}

pub(crate) fn save_settings(s: &mut Ui) {
    if let Err(error) = s.settings.save(&s.settings_path) {
        s.store_error = Some(format!("settings save failed: {error}"));
    }
}

/// T-26: a release build deletes the demo seed's cached rows once, so an
/// install that ever ran a demo build cannot show fake chats. The
/// `demo_purged` flag records success, so later starts skip the work; debug
/// builds keep their data so the smoke screenshots stay reproducible.
pub(crate) fn purge_demo_rows(store: &Store, settings: &mut Settings, settings_path: &Path) {
    if !seed_purge_needed(settings.demo_purged, cfg!(debug_assertions)) {
        return;
    }
    match store.purge_demo_rows() {
        Ok(removed) => {
            settings.demo_purged = true;
            if let Err(error) = settings.save(settings_path) {
                // Not fatal: the purge is idempotent, so the next start retries.
                eprintln!("chatmux: could not record demo cleanup: {error}");
            }
            if removed > 0 {
                eprintln!("chatmux: removed {removed} demo rows");
            }
        }
        Err(error) => eprintln!("chatmux: demo row cleanup failed: {error}"),
    }
}

fn toggle_notifications(s: &mut Ui) {
    s.settings.notifications = !s.settings.notifications;
    save_settings(s);
}

fn toggle_previews(s: &mut Ui) {
    s.settings.previews = !s.settings.previews;
    save_settings(s);
}

fn toggle_start_minimized(s: &mut Ui) {
    s.settings.start_minimized = !s.settings.start_minimized;
    save_settings(s);
}

fn open_data_folder(s: &mut Ui) {
    let path = s.data_dir.clone();
    if let Err(error) = std::fs::create_dir_all(&path) {
        s.store_error = Some(format!("cannot create {}: {error}", path.display()));
        return;
    }
    let _ = open_path(&path);
}

fn open_sidecar_folder(s: &mut Ui) {
    let path = s.sidecar_dir.clone();
    if let Err(error) = std::fs::create_dir_all(&path) {
        s.store_error = Some(format!("cannot create {}: {error}", path.display()));
        return;
    }
    let _ = open_path(&path);
}

fn open_logs_folder(s: &mut Ui) {
    let path = s.sidecar_dir.join("logs");
    if let Err(error) = std::fs::create_dir_all(&path) {
        s.store_error = Some(format!("cannot create {}: {error}", path.display()));
        return;
    }
    let _ = open_path(&path);
}

fn data_path_row(
    key: &'static str,
    label: &'static str,
    path: &Path,
    t: Theme,
    action: fn(&mut Ui),
) -> El {
    row()
        .key(key)
        .w_full()
        .gap(space::S2)
        .center_y()
        .child(
            col()
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .gap(1.0)
                .child(text(label).font(type_::LABEL).color(t.text))
                .child(
                    text(path.display().to_string())
                        .font(type_::LABEL)
                        .color(t.text_secondary)
                        .truncate(),
                ),
        )
        .child(
            row()
                .key(format!("{key}-open"))
                .role("button")
                .label("Open")
                .h(28.0)
                .px(10.0)
                .center()
                .radius(radius::MD)
                .fill(t.bg)
                .border(1.0, t.card_border)
                .hover(t.hover)
                .on_press(action)
                .child(text("Open").font(type_::LABEL).color(t.text_secondary)),
        )
}

fn open_path(path: &Path) -> std::io::Result<()> {
    let mut command = if cfg!(windows) {
        std::process::Command::new("explorer")
    } else if cfg!(target_os = "macos") {
        std::process::Command::new("open")
    } else {
        std::process::Command::new("xdg-open")
    };
    command.arg(path).spawn().map(|_| ())
}

/// Number of declared laws, read from the spec at build time. Every one has a
/// proof in `spec/PROOF.bend`; the gate fails if any is missing.
fn laws_proven() -> usize {
    include_str!("../../../spec/LAWS.bend")
        .lines()
        .filter(|line| line.trim_start().starts_with("law "))
        .count()
}
