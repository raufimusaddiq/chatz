# T-46: Design-Track Integration into Real Screens

## Demo & Source References Followed

- `rune-kit` shell components & layout:
  - `demo/kit/shell-dark.png`, `demo/kit/shell-light.png`, `demo/kit/shell-page.png`, `demo/kit/shell-peek.png`
  - `crates/rune-kit/examples/shell.rs`, `crates/rune-kit/src/shell/{split.rs,sidebar.rs,toolbar.rs,pane.rs,titlebar.rs}`
- Chat & composer aesthetic:
  - `demo/light/chat.png`
  - `demo/sticky-headers.png`
  - `demo/opencode/home.png`, `demo/opencode/session-top.png`, `demo/opencode/session-light.png`
- Settings grouped card & swatch/segmented styling:
  - `demo/settings-dark.png`, `demo/settings-light.png`
  - `examples/settings/src/main.rs`

## Module Split & Architecture

- `crates/app-ui/src/lib.rs` (state, `AppSpec`, initialization, `poll`, pure laws/helpers) split with zero behavior change before design wiring into:
  - `shell/mod.rs` — `AppTheme` resolution (`theme_for`), `SplitView` shell, `Toolbar`, global `on_key`, `ToastDeck` overlay
  - `shell/sidebar.rs` — `rune-kit` `Sidebar` + `SidebarRow` platform filters, status indicators, unread badges, sync progress, re-link
  - `room_list.rs` — inbox sorting, FTS5 global search, `Avatar` rows, roving keyboard navigation, empty states
  - `conversation.rs` — auth dispatch helper (`auth_panel_for`), message list, sticky date headers, `Avatar`, T-43 media icons, status ticks, hover `message_action_bar` + quick reaction picker, `jump_to_latest`
  - `composer.rs` — rounded composer card (`composer-shell`), reply bar, attachment chip, emoji picker overlay, `IconButton` utility bar, primary `Send` button
  - `auth.rs` — `Page`-wrapped `Welcome` view + Telegram/WhatsApp/Slack/Instagram/Messenger auth cards using `design::controls`, `Roles` callouts, and T-43 brand icons
  - `settings.rs` — `Page`-wrapped grouped Settings screen with **Appearance** (Auto/Light/Dark `SegmentedControl`, 6 `tok::accent` swatches with animated ring, text zoom), **Motion** (`Reduce motion` `Switch`), **Accounts**, **Notifications**, **General**, **Data location**, and **About**
  - `tray.rs` — window geometry restore/save (`WindowGeometry`), custom `Titlebar` + Windows `chrome_insets` clearance, `WindowOptions::min_size`, `tab_visits_controls`, tray & taskbar badge

## Design Module Coverage

- **T-37 (`design::theme`)**: `AppTheme` resolves `theme_dark`, OS/`tok::accent` hue, `Roles`, `brand(platform)`, `BUBBLE_RADIUS`.
- **T-38 (`design::window`)**: `Titlebar::new(TOOLBAR_HEIGHT)`, `chrome_insets().trailing` spacer on `Toolbar`/`Page` headers, `window::backdrop`, `WindowOptions { min_size: Some(MIN_SIZE) }`, `WindowGeometry` load/clamp/save via `pick_work_area` + `restored_geometry`.
- **T-39 (`design::motion`)**: `Motion::new(cx.is_reduced_motion())` synced with `settings.reduce_motion`, `motion.row`, `motion.control`, `motion.overlay`, `PaneMotion`, `tx.color_motion(motion::CALM)` on theme/accent switches.
- **T-40 (`design::controls`)**: `controls::kit_with_accent`, `controls::button` (`Primary`/`Secondary`/`Ghost`/`Danger`), `IconButton`, `Switch`, `SegmentedControl`, `Badge`, `Spinner`.
- **T-41 (`design::feedback`)**: `ToastDeck` mounted at root `view`, `sync_progress` inline during `Syncing`, `empty_state(EmptyPreset::NoChats/NoResults/SignedOut)`.
- **T-42 (`design::chat_fx`)**: `date_separator`, `unread_badge` with replay generation tracking in `Ui::poll`, `status_ticks`, `typing_indicator`, `jump_to_latest`, `highlight_flash`, `message_action_bar`, `quick_reaction_picker`.
- **T-43 (`design::icons`)**: Replaced raw text/emoji chrome glyphs across sidebar, room list, toolbar, media cards, retry/discard, and composer with crisp SVG `Icon` elements.
- **T-44 (`design::a11y`)**: `roving_list`, `list_row`, `row_label`, `roving_target`, `focus_ring`, `ring_color`, `focus_overlay`, `clamp_zoom` (`cx.zoom`), `is_skip_composer`, `tab_visits_controls(true)`.
- **T-45 (`design::avatar`)**: `Avatar::new(...).platform(...).size(...).dark(...)` in room list rows (`36pt`), main toolbar (`28pt`), and incoming message groups (`32pt`).
