//! Main window shell: top-level view dispatch and sidebar + room list + chat layout.

use rune::tok::{Theme, type_};
use rune::{Cx, El, SystemMaterial, col, el, row, text};

use crate::auth::welcome_view;
use crate::conversation::chat_area;
use crate::room_list::room_list;
use crate::settings::settings_view;
use crate::{Screen, Ui};

pub mod sidebar;

pub(crate) fn view(s: &Ui, cx: &mut Cx<Ui>) -> El {
    let t = rune::tok::theme(cx.system_dark());
    match s.screen {
        Screen::Main => main_view(s, cx, t),
        Screen::Welcome => welcome_view(s, t),
        Screen::Settings => settings_view(s, t),
    }
}

pub(crate) fn main_view(s: &Ui, cx: &mut Cx<Ui>, t: Theme) -> El {
    let mut root = col()
        .key("root")
        .w_full()
        .h_full()
        .system_material(SystemMaterial::Glass)
        .fill(t.bg.alpha(0.94));
    // Persistence failure notice: visible, never a silent downgrade.
    if let Some(error) = s.store_error.as_ref() {
        root = root.child(
            row()
                .key("store-error")
                .w_full()
                .h(30.0)
                .px(12.0)
                .center_y()
                .fill(t.card)
                .child(
                    text(format!("Storage error: {error}"))
                        .font(type_::LABEL)
                        .color(t.text)
                        .truncate(),
                ),
        );
    }
    root.child(
        row()
            .w_full()
            .h_full()
            .child(sidebar::platform_sidebar(s, t))
            .child(el().w(1.0).h_full().fill(t.separator))
            .child(room_list(s, t))
            .child(el().w(1.0).h_full().fill(t.separator))
            .child(chat_area(s, cx, t)),
    )
}
