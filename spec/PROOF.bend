import Base
import ./LAWS.bend as Laws

# ---------------------------------------------------------------------------
# L1
# ---------------------------------------------------------------------------

def Laws.status_read_terminal(next):
  {==}

def Laws.status_failed_terminal(next):
  {==}

def Laws.status_sending_progresses(next):
  {==}

def Laws.status_sent_no_regress():
  {==}

def Laws.status_delivered_no_regress():
  {==}

def Laws.status_sent_to_delivered():
  {==}

def Laws.status_delivered_to_read():
  {==}


def Laws.sql_status_guard_matches(curr, next):
  match curr:
    case Laws.Read{}:
      {==}
    case Laws.Failed{}:
      {==}
    case Laws.Sending{}:
      {==}
    case Laws.Sent{}:
      match next:
        case Laws.Delivered{}:
          {==}
        case Laws.Read{}:
          {==}
        case Laws.Sending{}:
          {==}
        case Laws.Sent{}:
          {==}
        case Laws.Failed{}:
          {==}
    case Laws.Delivered{}:
      match next:
        case Laws.Read{}:
          {==}
        case Laws.Sending{}:
          {==}
        case Laws.Sent{}:
          {==}
        case Laws.Delivered{}:
          {==}
        case Laws.Failed{}:
          {==}

# ---------------------------------------------------------------------------
# L3
# ---------------------------------------------------------------------------

def Laws.unread_self_preserved(curr):
  {==}

def Laws.unread_incoming_increments(curr):
  {==}

def Laws.unread_reset_is_zero():
  {==}

def Laws.unread_reset_from_any(curr):
  {==}

# ---------------------------------------------------------------------------
# L3 + L5: room open
# ---------------------------------------------------------------------------

def Laws.open_room_clears_unread(p):
  match p:
    case Laws.MkRoomPair{first, second}:
      match first:
        case Laws.MkRoom{+msgs, unread}:
          {==}

def Laws.open_room_other_platform_untouched(p):
  match p:
    case Laws.MkRoomPair{_, second}:
      {==}

# ---------------------------------------------------------------------------
# L6
# ---------------------------------------------------------------------------

def Laws.order_singleton(k):
  {==}

def Laws.nat_cmp_refl(n):
  match n:
    case 0n:
      {==}
    case 1n+p:
      Laws.nat_cmp_refl(p)

def Laws.key_cmp_refl(k):
  match k:
    case Laws.MkKey{ts, id}:
      %Equal.sym(Cmp, Nat.cmp(ts, ts), EQ{}, Laws.nat_cmp_refl(ts)) : {Laws.key_cmp_ts(_, id, id) == EQ{} : Cmp}
      %Equal.sym(Cmp, Nat.cmp(id, id), EQ{}, Laws.nat_cmp_refl(id)) : {_ == EQ{} : Cmp}
      {==}

def Laws.contains_same(m, msgs):
  match m:
    case Laws.MkMsg{+key, +from_me}:
      %Equal.sym(Cmp, Laws.key_cmp(key, key), EQ{}, Laws.key_cmp_refl(key)) : {Laws.contains_choose(Laws.contains_msg(Laws.MkMsg{key, from_me}, msgs), Laws.key_eq_cmp(_)) == True{} : Bool}
      {==}

def Laws.upsert_idempotent_present(m, msgs, unread, e):
  %Equal.sym(Bool, Laws.contains_msg(m, msgs), True{}, e) : {Laws.upsert_go(m, Laws.from_me_of(m), msgs, unread, _) == Laws.MkRoom{msgs, unread} : Laws.Room}
  {==}

def Laws.upsert_idempotent_absent(m, msgs, unread):
  %Equal.sym(Bool, Laws.contains_msg(m, Con{m, msgs}), True{}, Laws.contains_same(m, msgs)) : {Laws.upsert_go(m, Laws.from_me_of(m), Con{m, msgs}, Laws.next_unread(unread, Laws.from_me_of(m)), _) == Laws.MkRoom{Con{m, msgs}, Laws.next_unread(unread, Laws.from_me_of(m))} : Laws.Room}
  {==}

def Laws.order_timestamp_first():
  {==}

def Laws.order_id_tiebreak():
  {==}

def Laws.order_arrival_independent():
  {==}

def Laws.order_arrival_tiebreak():
  {==}

# Unified inbox ordering: pinned first, then newest, then (platform, room id).
def Laws.inbox_pinned_first(ta, tb, pla, plb, ra, rb):
  {==}

def Laws.inbox_newest_first():
  {==}

def Laws.inbox_platform_tiebreak():
  {==}

def Laws.inbox_id_tiebreak():
  {==}

# Conversation view: bubble grouping and date separators (T-28).
def Laws.group_same_within_five():
  {==}

def Laws.group_exactly_five_continues():
  {==}

def Laws.group_over_five_breaks():
  {==}

def Laws.group_sender_change_breaks():
  {==}

def Laws.date_separator_first(day):
  {==}

def Laws.date_separator_same_day():
  {==}

def Laws.date_separator_new_day():
  {==}

# ---------------------------------------------------------------------------
# Auth flow
# ---------------------------------------------------------------------------
def Laws.auth_phone_requests_code():
  {==}

def Laws.auth_code_requests_password():
  {==}

def Laws.auth_password_waits():
  {==}

def Laws.auth_phone_ignores_code():
  {==}

def Laws.auth_code_ignores_phone():
  {==}

def Laws.auth_password_ignores_code():
  {==}

def Laws.auth_error_retries_phone():
  {==}

def Laws.auth_error_ignores_code():
  {==}

def Laws.auth_input_connected_only_if_connected(curr, input):
  match curr:
    case Laws.Disconnected{}:
      match input:
        case Laws.Phone{}:
          {==}
        case Laws.Code{}:
          {==}
        case Laws.Password{}:
          {==}
    case Laws.WaitingForQr{}:
      match input:
        case Laws.Phone{}:
          {==}
        case Laws.Code{}:
          {==}
        case Laws.Password{}:
          {==}
    case Laws.WaitingForPhone{}:
      match input:
        case Laws.Phone{}:
          {==}
        case Laws.Code{}:
          {==}
        case Laws.Password{}:
          {==}
    case Laws.WaitingForCode{}:
      match input:
        case Laws.Phone{}:
          {==}
        case Laws.Code{}:
          {==}
        case Laws.Password{}:
          {==}
    case Laws.WaitingForPassword{}:
      match input:
        case Laws.Phone{}:
          {==}
        case Laws.Code{}:
          {==}
        case Laws.Password{}:
          {==}
    case Laws.WaitingForCookies{}:
      match input:
        case Laws.Phone{}:
          {==}
        case Laws.Code{}:
          {==}
        case Laws.Password{}:
          {==}
    case Laws.WaitingForUsername{}:
      match input:
        case Laws.Phone{}:
          {==}
        case Laws.Code{}:
          {==}
        case Laws.Password{}:
          {==}
    case Laws.Submitting{}:
      match input:
        case Laws.Phone{}:
          {==}
        case Laws.Code{}:
          {==}
        case Laws.Password{}:
          {==}
    case Laws.Connected{}:
      match input:
        case Laws.Phone{}:
          {==}
        case Laws.Code{}:
          {==}
        case Laws.Password{}:
          {==}
    case Laws.Error{}:
      match input:
        case Laws.Phone{}:
          {==}
        case Laws.Code{}:
          {==}
        case Laws.Password{}:
          {==}


def Laws.auth_connected_terminal(input):
  match input:
    case Laws.Phone{}:
      {==}
    case Laws.Code{}:
      {==}
    case Laws.Password{}:
      {==}

def Laws.auth_disconnected_ignores(input):
  match input:
    case Laws.Phone{}:
      {==}
    case Laws.Code{}:
      {==}
    case Laws.Password{}:
      {==}

# ---------------------------------------------------------------------------
# L4
# ---------------------------------------------------------------------------

def Laws.auth_connected_may_send():
  {==}

def Laws.auth_disconnected_blocks():
  {==}

def Laws.auth_waiting_blocks():
  {==}

def Laws.auth_error_blocks():
  {==}

# ---------------------------------------------------------------------------
# L5
# ---------------------------------------------------------------------------

def Laws.isolation_crashed_disconnects(s):
  match s:
    case Laws.MkSlots{a, b}:
      {==}

def Laws.isolation_other_untouched(s):
  match s:
    case Laws.MkSlots{a, +b}:
      {==}

def Laws.ig_crash_leaves_whatsapp(s):
  match s:
    case Laws.MkSlots{a, b}:
      {==}

# ---------------------------------------------------------------------------
# T-8: Session file safety
# ---------------------------------------------------------------------------

def Laws.session_load_fails_keeps_file(state):
  match state:
    case Laws.Missing{}:
      {==}
    case Laws.Plain{}:
      {==}
    case Laws.Encrypted{}:
      {==}
    case Laws.Corrupt{}:
      {==}

def Laws.session_plain_migrates():
  {==}

def Laws.session_save_encrypts(state):
  match state:
    case Laws.Missing{}:
      {==}
    case Laws.Plain{}:
      {==}
    case Laws.Encrypted{}:
      {==}
    case Laws.Corrupt{}:
      {==}

# ---------------------------------------------------------------------------
# T-9: Credential resolution order
# ---------------------------------------------------------------------------

def Laws.cred_env_wins(file, baked):
  match file:
    case Laws.PairAbsent{}:
      {==}
    case Laws.PairHalf{}:
      {==}
    case Laws.PairPresent{}:
      {==}

def Laws.cred_file_beats_baked(baked):
  match baked:
    case Laws.PairAbsent{}:
      {==}
    case Laws.PairHalf{}:
      {==}
    case Laws.PairPresent{}:
      {==}

def Laws.cred_baked_last_resort():
  {==}

def Laws.cred_env_half_is_error(file, baked):
  match file:
    case Laws.PairAbsent{}:
      {==}
    case Laws.PairHalf{}:
      {==}
    case Laws.PairPresent{}:
      {==}

def Laws.cred_file_half_is_error(baked):
  match baked:
    case Laws.PairAbsent{}:
      {==}
    case Laws.PairHalf{}:
      {==}
    case Laws.PairPresent{}:
      {==}

def Laws.cred_baked_half_is_error():
  {==}

def Laws.cred_none_missing():
  {==}

def Laws.release_ignores_overrides(env, file):
  {==}

def Laws.release_unbaked_missing(env, file):
  {==}

# ---------------------------------------------------------------------------
# T-5: Search paging
# ---------------------------------------------------------------------------

def Laws.search_page_size_zero_is_one():
  {==}

def Laws.search_page_size_keeps_small():
  {==}

def Laws.search_page_size_caps():
  {==}

def Laws.search_offset_advances_by_rows(offset, returned):
  {==}

def Laws.search_offset_starts_at_zero():
  {==}

# ---------------------------------------------------------------------------
# T-5: Notification gating
# ---------------------------------------------------------------------------

def Laws.notify_self_never(active, muted, live):
  {==}

def Laws.notify_active_room_never(muted, live):
  {==}

def Laws.notify_muted_never(live):
  {==}

def Laws.notify_backfill_never(active, muted):
  match active:
    case True{}:
      {==}
    case False{}:
      match muted:
        case True{}:
          {==}
        case False{}:
          {==}

def Laws.notify_live_other_room_when_unmuted():
  {==}

def Laws.notify_once_per_message(from_me, active, muted, live):
  {==}

def Laws.notify_new_live_toasts():
  {==}

def Laws.live_history_never(ts, watermark):
  {==}

def Laws.live_before_watermark_never():
  {==}

def Laws.live_at_watermark_ok():
  {==}

def Laws.live_after_watermark_ok():
  {==}

def Laws.burst_first_individual():
  {==}

def Laws.burst_cap_collapses():
  {==}

def Laws.burst_no_summary_at_cap():
  {==}

def Laws.burst_summary_over_cap():
  {==}

# T-19: Settings-driven notification rules

def Laws.settings_notifications_off_no_toast(decided):
  {==}

def Laws.settings_notifications_on_keeps():
  {==}

def Laws.settings_previews_off_no_body(len):
  {==}

def Laws.settings_previews_on_keeps_body(len):
  {==}

def Laws.settings_corrupt_quarantined():
  {==}

def Laws.settings_missing_defaults():
  {==}

def Laws.settings_valid_used():
  {==}

def Laws.welcome_start_fresh():
  {==}

def Laws.welcome_start_done():
  {==}

def Laws.welcome_start_connected():
  {==}

# ---------------------------------------------------------------------------
# T-5: Tray unread totals
# ---------------------------------------------------------------------------

def Laws.tray_total_empty():
  {==}

def Laws.tray_total_single():
  {==}

def Laws.tray_total_sums():
  {==}

def Laws.tray_total_zero_counts():
  {==}

# T-34: unread totals exclude muted/archived; badge scale is capped.

def Laws.unread_total_excludes_muted():
  {==}

def Laws.unread_total_mute_expiry():
  {==}

def Laws.unread_total_excludes_archived():
  {==}

def Laws.unread_total_keeps_unmuted():
  {==}

def Laws.auth_secret_cleared_on_switch():
  {==}

def Laws.auth_secret_kept_on_same():
  {==}

def Laws.unread_badge_units_below_1000():
  {==}

def Laws.unread_badge_kilo_from_1000():
  {==}

def Laws.unread_badge_caps_at_99k():
  {==}

def Laws.unread_row_badge_plain():
  {==}

def Laws.unread_row_badge_capped():
  {==}

def Laws.unread_badge_monotonic():
  {==}

# ---------------------------------------------------------------------------
# Phase 3: WhatsApp sidecar lifecycle and auth gate
# ---------------------------------------------------------------------------
def Laws.backoff_starts_small():
  {==}

def Laws.backoff_250_grows():
  {==}

def Laws.backoff_500_grows():
  {==}

def Laws.backoff_1000_grows():
  {==}

def Laws.backoff_2000_grows():
  {==}

def Laws.backoff_4000_grows():
  {==}

def Laws.backoff_is_capped():
  {==}

def Laws.healthy_run_resets_backoff():
  {==}

def Laws.short_run_keeps_backoff():
  {==}

def Laws.crash_from_running_enters_backoff():
  {==}

def Laws.crash_after_stop_stays_stopped():
  {==}

def Laws.restart_returns_running():
  {==}

def Laws.stop_from_running_is_terminal():
  {==}

def Laws.stop_from_backoff_is_terminal():
  {==}

def Laws.stopped_cannot_spawn():
  {==}

def Laws.backoff_may_spawn():
  {==}

def Laws.attach_after_stop():
  {==}

def Laws.no_attach_while_running():
  {==}

def Laws.no_attach_while_backoff():
  {==}

def Laws.wa_pair_connects():
  {==}

def Laws.wa_restored_connects_from_disconnected():
  {==}

def Laws.wa_restored_connects_from_waiting():
  {==}

def Laws.wa_qr_waits_after_restart():
  {==}

def Laws.wa_qr_never_connects():
  {==}

def Laws.wa_error_blocks_send():
  {==}

def Laws.wa_crash_disconnects():
  {==}

def Laws.wa_crash_blocks_send():
  {==}

def Laws.wa_connected_not_from_qr():
  {==}

# T-14: Instagram cookie login and lifecycle.
def Laws.ig_no_cookies_waits():
  {==}

def Laws.ig_no_cookies_never_connect():
  {==}

def Laws.ig_cookies_connect():
  {==}

def Laws.ig_rejected_blocks_send():
  {==}

def Laws.ig_crash_disconnects():
  {==}

def Laws.ig_crash_blocks_send():
  {==}

def Laws.ig_restart_returns_running():
  {==}

def Laws.ig_stop_is_terminal():
  {==}

# T-14 fix: a supervisor drops events tagged with another platform.
def Laws.sidecar_event_platform_scoped():
  {==}

def Laws.sidecar_event_platform_matches():
  {==}

# Bounded NDJSON reader (kept from the original Phase 3 section).
def Laws.ipc_line_at_limit_fits():
  {==}

def Laws.ipc_line_under_limit_fits():
  {==}

def Laws.ipc_line_over_limit_dropped():
  {==}

# T-6: Slack provider auth, reconnect backoff, rate limits, history bounds.
def Laws.slack_token_connects():
  {==}

def Laws.slack_no_token_disconnects(transport_ok):
  match transport_ok:
    case True{}:
      {==}
    case False{}:
      {==}

def Laws.slack_transport_failure_errors():
  {==}

def Laws.slack_backoff_starts_small():
  {==}

def Laws.slack_backoff_doubles():
  {==}

def Laws.slack_backoff_grows():
  {==}

def Laws.slack_backoff_capped():
  {==}

def Laws.slack_backoff_resets_on_connect():
  {==}

def Laws.slack_retry_floor_one():
  {==}

def Laws.slack_retry_honors_server():
  {==}

def Laws.slack_retry_capped():
  {==}

def Laws.slack_history_zero_is_one():
  {==}

def Laws.slack_history_keeps():
  {==}

def Laws.slack_history_caps():
  {==}

def Laws.slack_auth_error_is_fatal():
  {==}

def Laws.slack_transport_error_is_retryable():
  {==}

def Laws.slack_rate_limit_is_retry_after():
  {==}

def Laws.slack_fatal_does_not_retry():
  {==}

def Laws.slack_transport_retries():
  {==}

def Laws.slack_rate_limit_retries():
  {==}

def Laws.slack_socket_disconnect_emits():
  {==}

# T-13: History paging.
def Laws.history_window_capacity():
  {==}

def Laws.history_window_trims_over():
  {==}

def Laws.history_window_keeps_within():
  {==}

def Laws.history_window_keeps_empty():
  {==}

def Laws.history_merge_keeps_order():
  {==}

def Laws.history_reinsert_no_dup():
  {==}

def Laws.history_unread_unchanged(curr):
  {==}

def Laws.history_fetch_one_in_flight():
  {==}

def Laws.history_fetch_when_idle():
  {==}

# T-13 fix: store-decided newness, window state, edge trimming.
def Laws.unread_only_on_new_row(curr, is_from_me):
  {==}

def Laws.unread_new_row_increments(curr):
  {==}

def Laws.notify_only_on_new_row(decided):
  {==}

def Laws.notify_new_row_toasts():
  {==}

def Laws.history_latest_live_shown():
  {==}

def Laws.history_shifted_live_hidden():
  {==}

def Laws.history_shifted_new_pills():
  {==}

def Laws.history_pill_ignores_old():
  {==}

def Laws.history_latest_no_pill():
  {==}

def Laws.history_latest_when_none_newer():
  {==}

def Laws.history_shifted_when_newer():
  {==}

def Laws.history_trim_newer_drops_oldest():
  {==}

def Laws.history_trim_older_drops_newest():
  {==}

# T-15: unparseable/unknown Socket Mode events are ignored; only real
# transport failures reconnect.
def Laws.slack_unknown_event_ignored():
  {==}

def Laws.slack_socket_error_reconnects():
  {==}

# T-13 review: fetch settlement, exhausted clearing, own-send jump.
def Laws.history_fetch_done_idles():
  {==}

def Laws.history_fetch_fail_idles():
  {==}

def Laws.history_fetch_timeout_idles():
  {==}

def Laws.history_exhausted_cleared_on_rows(previous):
  {==}

def Laws.history_exhausted_holds_on_empty():
  {==}

def Laws.own_message_jumps_latest():
  {==}

def Laws.own_message_latest_no_jump():
  {==}

def Laws.own_message_other_no_jump():
  {==}

def Laws.sql_status_advance_matches(curr, next):
  match curr:
    case Laws.Read{}:
      {==}
    case Laws.Failed{}:
      {==}
    case Laws.Sending{}:
      {==}
    case Laws.Sent{}:
      match next:
        case Laws.Delivered{}:
          {==}
        case Laws.Read{}:
          {==}
        case Laws.Sending{}:
          {==}
        case Laws.Sent{}:
          {==}
        case Laws.Failed{}:
          {==}
    case Laws.Delivered{}:
      match next:
        case Laws.Read{}:
          {==}
        case Laws.Sending{}:
          {==}
        case Laws.Sent{}:
          {==}
        case Laws.Delivered{}:
          {==}
        case Laws.Failed{}:
          {==}

# T-16: embedded sidecar spawn policy.
def Laws.sidecar_spawn_runs_only_matching():
  {==}

def Laws.sidecar_spawn_reextracts_on_mismatch():
  {==}

def Laws.sidecar_spawn_extracts_when_missing():
  {==}

def Laws.sidecar_spawn_override_runs():
  {==}

def Laws.sidecar_spawn_refuses_without_source():
  {==}


# ---------------------------------------------------------------------------
# T-18: Meta login, Messenger isolation, cookie validation
# ---------------------------------------------------------------------------

def Laws.meta_prompt_waits():
  {==}

def Laws.meta_ask_submits():
  {==}

def Laws.meta_ok_connects():
  {==}

def Laws.meta_code_challenges():
  {==}

def Laws.meta_bad_fails():
  {==}

def Laws.meta_rate_fails():
  {==}

def Laws.meta_unsupported_fails():
  {==}

def Laws.meta_connected_ignores_events():
  {==}

def Laws.meta_restart_starts_login():
  {==}

def Laws.meta_restart_from_idle_submits():
  {==}

def Laws.meta_ok_connects_from_idle():
  {==}

def Laws.meta_cookie_rejection_fails():
  {==}

def Laws.meta_timeout_fails():
  {==}

def Laws.meta_timeout_never_connects():
  {==}

def Laws.flow_event_current_accepted():
  {==}

def Laws.flow_event_stale_dropped():
  {==}

def Laws.flow_event_unscoped_accepted():
  {==}

def Laws.flow_event_no_current_drops():
  {==}

def Laws.meta_start_blocked_submitting():
  {==}

def Laws.meta_start_blocked_challenge():
  {==}

def Laws.meta_start_allowed_idle():
  {==}

def Laws.meta_failure_needs_attempt(signal):
  match signal:
    case Laws.MetaPrompt{}:
      {==}
    case Laws.MetaAsk{}:
      {==}
    case Laws.MetaSubmit{}:
      {==}
    case Laws.MetaRestart{}:
      {==}
    case Laws.MetaChallengeSignal{c}:
      {==}
    case Laws.MetaTimeoutSignal{}:
      {==}
    case Laws.MetaOk{}:
      {==}
    case Laws.MetaBad{}:
      {==}
    case Laws.MetaRate{}:
      {==}
    case Laws.MetaUnsupportedSignal{}:
      {==}
    case Laws.MetaOffline{}:
      {==}

def Laws.meta_ui_never_connects_early(state):
  match state:
    case Laws.MetaIdle{}:
      {==}
    case Laws.MetaSubmitting{}:
      {==}
    case Laws.MetaChallengeState{c}:
      match c:
        case Laws.MetaPassword{}:
          {==}
        case Laws.MetaTotp{}:
          {==}
        case Laws.MetaSms{}:
          {==}
        case Laws.MetaWhatsapp{}:
          {==}
        case Laws.MetaEmail{}:
          {==}
        case Laws.MetaApprove{}:
          {==}
        case Laws.MetaCookies{}:
          {==}
    case Laws.MetaConnectedState{}:
      {==}
    case Laws.MetaFailedState{f}:
      {==}

def Laws.meta_ui_failed_is_error():
  {==}

def Laws.meta_ui_totp_asks_code():
  {==}

def Laws.meta_ui_cookie_fallback():
  {==}

def Laws.meta_crash_disconnects():
  {==}

def Laws.meta_retry_before_blocked():
  {==}

def Laws.meta_retry_at_deadline_allowed():
  {==}

def Laws.messenger_crash_disconnects(s):
  match s:
    case Laws.MkThree{a, b, c}:
      {==}

def Laws.messenger_crash_leaves_instagram(s):
  match s:
    case Laws.MkThree{a, b, c}:
      {==}

def Laws.messenger_crash_leaves_whatsapp(s):
  match s:
    case Laws.MkThree{a, b, c}:
      {==}

def Laws.purge_clears_platform(r):
  match r:
    case Laws.MkPurgeRows{target, other}:
      {==}

def Laws.purge_leaves_other(r):
  match r:
    case Laws.MkPurgeRows{target, other}:
      {==}

def Laws.store_purge_clears_target():
  {==}

def Laws.store_purge_keeps_other():
  {==}

def Laws.ig_cookie_missing_session():
  {==}

def Laws.ig_cookie_missing_csrf():
  {==}

def Laws.ig_cookie_missing_user():
  {==}

def Laws.ig_cookie_complete():
  {==}

def Laws.messenger_cookie_missing_xs():
  {==}

def Laws.messenger_cookie_missing_user():
  {==}

def Laws.messenger_cookie_missing_datr():
  {==}

def Laws.messenger_cookie_complete():
  {==}

# ---------------------------------------------------------------------------
# T-17: Slack one-click OAuth sign-in
# ---------------------------------------------------------------------------

def Laws.oauth_begin_awaits_browser():
  {==}

def Laws.oauth_callback_exchanges():
  {==}

def Laws.oauth_exchange_connects():
  {==}

def Laws.oauth_state_mismatch_errors():
  {==}

def Laws.oauth_timeout_errors():
  {==}

def Laws.oauth_denied_errors():
  {==}

def Laws.oauth_callback_without_pending_errors():
  {==}

def Laws.oauth_exchange_fail_errors():
  {==}

def Laws.oauth_connected_ignores():
  {==}

def Laws.oauth_signout_returns_idle():
  {==}

def Laws.oauth_error_retries():
  {==}

def Laws.oauth_listener_stops_after_one():
  {==}

def Laws.oauth_listener_stops_on_timeout():
  {==}

def Laws.oauth_listener_waits():
  {==}

def Laws.oauth_state_match_accepts():
  {==}

def Laws.oauth_state_mismatch_rejects():
  {==}

def Laws.slack_cred_env_wins(file, baked):
  match file:
    case True{}:
      match baked:
        case True{}:
          {==}
        case False{}:
          {==}
    case False{}:
      match baked:
        case True{}:
          {==}
        case False{}:
          {==}

def Laws.slack_cred_file_beats_baked(baked):
  match baked:
    case True{}:
      {==}
    case False{}:
      {==}

def Laws.slack_cred_baked_last_resort():
  {==}

def Laws.slack_cred_none_missing():
  {==}

def Laws.slack_release_ignores_overrides(env, file):
  {==}

def Laws.slack_release_unbaked_missing(env, file):
  {==}

def Laws.oauth_listener_probe_waits():
  {==}

def Laws.oauth_callback_counts_valid():
  {==}

def Laws.oauth_callback_counts_probe():
  {==}

def Laws.oauth_callback_counts_wrong_method():
  {==}

def Laws.oauth_callback_counts_wrong_path():
  {==}

def Laws.pkce_uses_s256():
  {==}

def Laws.pkce_len_accepts_min():
  {==}

def Laws.pkce_len_accepts_max():
  {==}

def Laws.pkce_len_rejects_short():
  {==}

def Laws.pkce_len_rejects_long():
  {==}

def Laws.oauth_port_first_when_free():
  {==}

def Laws.oauth_port_first_free():
  {==}

def Laws.oauth_port_none_errors():
  {==}

# ---------------------------------------------------------------------------
# T-20: HTTPS relay page for public Slack distribution
# ---------------------------------------------------------------------------

def Laws.relay_port_allowed():
  {==}

def Laws.relay_never_redirects_elsewhere():
  {==}

def Laws.state_carries_bound_port():
  {==}

def Laws.redirect_uri_consistent():
  {==}

def Laws.redirect_default_relay(debug):
  match debug:
    case True{}:
      {==}
    case False{}:
      {==}

# T-24: WhatsApp history sync progress and backfill safety.

def Laws.sync_connecting_to_syncing():
  {==}

def Laws.sync_syncing_to_up_to_date():
  {==}

def Laws.sync_never_regresses():
  {==}

def Laws.sync_up_to_date_terminal():
  {==}

def Laws.sync_error_from_any(curr):
  match curr:
    case Laws.SyncConnecting{}:
      {==}
    case Laws.SyncSyncing{}:
      {==}
    case Laws.SyncUpToDate{}:
      {==}
    case Laws.SyncFailed{}:
      {==}

def Laws.sync_error_terminal():
  {==}

def Laws.sync_progress_requires_connected(auth):
  match auth:
    case Laws.Disconnected{}:
      {==}
    case Laws.WaitingForQr{}:
      {==}
    case Laws.WaitingForPhone{}:
      {==}
    case Laws.WaitingForUsername{}:
      {==}
    case Laws.WaitingForCode{}:
      {==}
    case Laws.WaitingForPassword{}:
      {==}
    case Laws.WaitingForCookies{}:
      {==}
    case Laws.Submitting{}:
      {==}
    case Laws.Connected{}:
      {==}
    case Laws.Error{}:
      {==}

def Laws.sync_history_never_unread(curr):
  {==}

def Laws.sync_history_never_toasts(ts, watermark):
  {==}

def Laws.sync_quiet_completes_after_threshold():
  {==}

def Laws.sync_quiet_not_before_threshold():
  {==}

def Laws.sync_quiet_needs_a_chunk():
  {==}

def Laws.sync_history_missing_errors():
  {==}

def Laws.sync_history_present_no_error(now, connected_at, wait, fresh_pairing):
  match connected_at:
    case 0n:
      {==}
    case 1n+p:
      {==}

def Laws.sync_history_not_connected_no_error(now, wait, fresh_pairing):
  {==}

def Laws.sync_history_missing_only_after_pairing(now, connected_at, wait):
  match connected_at:
    case 0n:
      {==}
    case 1n+p:
      {==}

def Laws.restored_session_no_history_error():
  {==}

# T-25: Telegram server unread and progress accounting.
def Laws.unread_server_replaces(server, local):
  {==}

def Laws.unread_server_idempotent(server):
  {==}

def Laws.unread_older_snapshot_ignored(server, current):
  {==}

def Laws.unread_live_advances_watermark():
  {==}

def Laws.unread_snapshot_older_than_live_ignored():
  {==}

def Laws.unread_live_covered_by_snapshot_no_add(curr):
  {==}

def Laws.unread_live_after_snapshot_adds(curr):
  {==}

def Laws.sync_done_caps_at_total():
  {==}

def Laws.sync_done_without_total_keeps():
  {==}

def Laws.sync_complete_at_total():
  {==}

def Laws.sync_partial_not_complete():
  {==}

def Laws.sync_no_total_not_complete():
  {==}

def Laws.sync_phase_complete_up_to_date():
  {==}

def Laws.sync_phase_partial_syncing():
  {==}

# T-26: per-platform connection/sync status.
def Laws.status_signed_out_when_disconnected():
  {==}

def Laws.status_signed_out_ignores_sync(phase):
  match phase:
    case Laws.SyncConnecting{}:
      {==}
    case Laws.SyncSyncing{}:
      {==}
    case Laws.SyncUpToDate{}:
      {==}
    case Laws.SyncFailed{}:
      {==}

def Laws.status_waiting_is_signed_out():
  {==}

def Laws.status_auth_error_is_error():
  {==}

def Laws.status_error_ignores_sync(phase):
  match phase:
    case Laws.SyncConnecting{}:
      {==}
    case Laws.SyncSyncing{}:
      {==}
    case Laws.SyncUpToDate{}:
      {==}
    case Laws.SyncFailed{}:
      {==}

def Laws.status_connected_no_report_up_to_date():
  {==}

def Laws.status_connected_connecting():
  {==}

def Laws.status_connected_syncing():
  {==}

def Laws.status_connected_up_to_date():
  {==}

def Laws.status_connected_sync_error():
  {==}

# T-26: one-time release cleanup of demo seed rows.
def Laws.seed_cleanup_clears_demo(r):
  match r:
    case Laws.MkSeedRows{demo, real, same_id_other}:
      {==}

def Laws.seed_cleanup_keeps_real(r):
  match r:
    case Laws.MkSeedRows{demo, real, same_id_other}:
      {==}

def Laws.seed_cleanup_keeps_same_id_other_platform(r):
  match r:
    case Laws.MkSeedRows{demo, real, same_id_other}:
      {==}

def Laws.seed_purge_runs_first_release():
  {==}

def Laws.seed_purge_skipped_when_done():
  {==}

def Laws.seed_purge_skipped_in_debug(demo_purged):
  match demo_purged:
    case True{}:
      {==}
    case False{}:
      {==}

# T-32: media backend.
def Laws.media_download_request_starts():
  {==}

def Laws.media_download_duplicate_keeps():
  {==}

def Laws.media_download_complete_ready():
  {==}

def Laws.media_download_error_failed():
  {==}

def Laws.media_download_cancel_resets():
  {==}

def Laws.media_download_ready_terminal(event):
  match event:
    case Laws.MediaRequest{}:
      {==}
    case Laws.MediaDuplicate{}:
      {==}
    case Laws.MediaComplete{}:
      {==}
    case Laws.MediaError{}:
      {==}
    case Laws.MediaCancel{}:
      {==}
    case Laws.MediaRetry{}:
      {==}

def Laws.media_download_retry_only_failed(state):
  match state:
    case Laws.MediaNotDownloaded{}:
      {==}
    case Laws.MediaDownloading{}:
      {==}
    case Laws.MediaReady{}:
      {==}
    case Laws.MediaFailed{}:
      {==}

def Laws.media_cache_cap_holds():
  {==}

def Laws.media_cache_pinned_not_evicted():
  {==}

def Laws.media_cache_downloading_not_evicted():
  {==}

def Laws.media_cache_ready_requires_file():
  {==}

def Laws.media_cache_missing_restarts():
  {==}

def Laws.media_cache_lru_oldest():
  {==}

def Laws.media_path_inside_root():
  {==}

def Laws.media_path_filename_ignored(hostile):
  match hostile:
    case True{}:
      {==}
    case False{}:
      {==}

def Laws.media_path_naive_would_escape():
  {==}

def Laws.media_open_allowlisted_opens():
  {==}

def Laws.media_open_unknown_refused():
  {==}

def Laws.slack_token_host_allowlist():
  {==}

def Laws.slack_token_host_allowed():
  {==}

def Laws.media_autodl_images_on():
  {==}

def Laws.media_autodl_video_off():
  {==}

def Laws.media_autodl_file_off():
  {==}

def Laws.media_autodl_override_wins():
  {==}

# T-33: WhatsApp recovery.

def Laws.whatsapp_history_missing_when_paired_empty():
  {==}

def Laws.whatsapp_history_missing_requires_pairing(saw_history, rows):
  match saw_history:
    case True{}:
      {==}
    case False{}:
      {==}

def Laws.whatsapp_history_missing_clears_on_rows():
  {==}

def Laws.whatsapp_history_missing_ignores_after_history(rows):
  {==}

def Laws.relink_returns_to_qr():
  {==}

def Laws.relink_without_device_qr():
  {==}

def Laws.relink_clears_local_always(had_device, logout_ok):
  match had_device:
    case True{}:
      match logout_ok:
        case True{}:
          {==}
        case False{}:
          {==}
    case False{}:
      match logout_ok:
        case True{}:
          {==}
        case False{}:
          {==}

def Laws.relink_notifies_on_logout_failure():
  {==}

def Laws.relink_no_notice_on_logout():
  {==}

def Laws.fetch_history_throttle_recent_blocked():
  {==}

def Laws.fetch_history_throttle_after_window_allowed():
  {==}

def Laws.fetch_history_throttle_cap_blocked():
  {==}

def Laws.fetch_history_always_settles(outcome):
  match outcome:
    case Laws.FetchDone{}:
      {==}
    case Laws.FetchFailed{}:
      {==}
    case Laws.FetchTimeout{}:
      {==}

def Laws.fetch_history_settles_once(outcome):
  match outcome:
    case Laws.FetchDone{}:
      {==}
    case Laws.FetchFailed{}:
      {==}
    case Laws.FetchTimeout{}:
      {==}

def Laws.log_redaction_phone_keeps_suffix():
  {==}

def Laws.log_redaction_phone_hides_prefix():
  {==}

def Laws.log_redaction_token_never_echoed(value):
  {==}

def Laws.log_redaction_jid_keeps_server():
  {==}

def Laws.log_redaction_jid_hides_user(user):
  {==}

def Laws.log_redaction_qr_never_echoed(payload):
  {==}

def Laws.log_redaction_qr_ref_never_echoed(device, payload):
  {==}

def Laws.log_redaction_base64_never_echoed(length, payload):
  {==}

def Laws.app_state_name_prefers_full():
  {==}

def Laws.app_state_name_uses_push():
  {==}

def Laws.app_state_name_falls_back_to_jid():
  {==}

def Laws.theme_preference_precedence(sys):
  {==}

def Laws.theme_preference_dark_precedence(sys):
  {==}

def Laws.theme_preference_system_follows_os(sys):
  {==}

def Laws.settings_theme_known_light():
  {==}

def Laws.settings_theme_known_dark():
  {==}

def Laws.settings_unknown_theme_defaults(raw):
  {==}

# ---------------------------------------------------------------------------
# T-45: Avatars
# ---------------------------------------------------------------------------

def Laws.avatar_version_refresh():
  {==}

def Laws.avatar_fetch_visible_only():
  {==}

def Laws.avatar_fallback_initials():
  {==}

def Laws.motion_reduced_disables_nonessential(duration):
  {==}

# T-42: Chat micro-interactions
# ---------------------------------------------------------------------------

def Laws.unread_badge_pop_only_on_change():
  {==}

def Laws.unread_badge_pop_on_change():
  {==}

# T-38: Window geometry restore
# ---------------------------------------------------------------------------

def Laws.window_geometry_restore_clamped():
  {==}

def Laws.window_geometry_restore_dim_clamped():
  {==}

def Laws.window_geometry_restore_too_small_defaults():
  {==}

def Laws.window_geometry_restore_fitting_kept():
  {==}

def Laws.window_geometry_restore_origin_clamped():
  {==}

def Laws.window_geometry_restore_monitor_overlap():
  {==}

def Laws.window_geometry_restore_monitor_disjoint_primary():
  {==}

# ---------------------------------------------------------------------------
# T-29: send pipeline, drafts, typing throttle
# ---------------------------------------------------------------------------

def Laws.send_local_row_sending():
  {==}

def Laws.send_local_row_mine():
  {==}

def Laws.send_ack_replaces_local_id(row, server):
  match row:
    case Laws.MkSendRow{_, status}:
      {==}

def Laws.send_failure_marks_failed():
  {==}

def Laws.send_timeout_fails():
  {==}

def Laws.send_timeout_settled_untouched():
  {==}

def Laws.retry_only_from_failed():
  {==}

def Laws.retry_non_failed_ignored():
  {==}

def Laws.retry_reuses_row(row):
  match row:
    case Laws.MkSendRow{id, status}:
      {==}

def Laws.send_row_replace_guard_holds():
  {==}

def Laws.send_row_replace_failed_replaced():
  {==}

def Laws.draft_survives_switch(book, text):
  match book:
    case Laws.MkDraftBook{here, there}:
      {==}

def Laws.draft_isolation_other_room(book, text):
  match book:
    case Laws.MkDraftBook{here, there}:
      {==}

def Laws.typing_first_emits():
  {==}

def Laws.typing_throttled_within_quiet():
  {==}

def Laws.typing_emits_after_quiet():
  {==}

# ---------------------------------------------------------------------------
# T-29 review round 1: restored sends, local id uniqueness, echo-before-ack
# ---------------------------------------------------------------------------

def Laws.send_restored_sending_fails():
  {==}

def Laws.send_restored_settled_kept():
  {==}

def Laws.send_local_id_unique():
  {==}

def Laws.send_local_id_seq_unique():
  {==}

def Laws.send_echo_before_ack_single_row():
  {==}

def Laws.send_echo_idle_room_inserts():
  {==}

def Laws.send_echo_other_sender_inserts():
  {==}

# ---------------------------------------------------------------------------
# T-29 review round 2: random local ids, otid echo matching, discarded rows
# ---------------------------------------------------------------------------

def Laws.send_local_id_random_unique():
  {==}

def Laws.send_echo_matches_otid():
  {==}

def Laws.send_echo_matches_otid_missing():
  {==}

def Laws.send_discard_drops_row():
  {==}

# T-41: Feedback - bounded toast queue.

def Laws.toast_queue_bounded():
  {==}

def Laws.toast_errors_persist():
  {==}

# ---------------------------------------------------------------------------
# T-44: Accessibility and keyboard focus
# ---------------------------------------------------------------------------

def Laws.focus_order_roving_stop():
  {==}

def Laws.focus_order_roving_step():
  {==}

def Laws.focus_order_roving_home():
  {==}

def Laws.focus_order_roving_end():
  {==}

def Laws.focus_order_trap_while_open(trigger):
  {==}

def Laws.focus_order_return_on_close(trigger):
  {==}

def Laws.text_zoom_floor():
  {==}

def Laws.text_zoom_band():
  {==}

def Laws.text_zoom_cap():
  {==}

# T-36: batched writer, frame budget, persisted rooms.

def Laws.store_batch_preserves_order():
  {==}

def Laws.store_flush_on_shutdown():
  {==}

def Laws.store_purge_after_queue():
  {==}

def Laws.upsert_newer_ts_wins():
  {==}

def Laws.ui_event_budget():
  {==}

def Laws.ui_event_budget_no_drop():
  {==}

def Laws.rooms_restored_before_connect():
  {==}

def Laws.rooms_merge_provider_wins_newer():
  {==}

def Laws.rooms_backfill_from_messages():
  {==}

# ---------------------------------------------------------------------------
# T-49: Native WhatsApp provider (whatsapp-rust)
# ---------------------------------------------------------------------------

def Laws.whatsapp_backend_env_native():
  {==}

def Laws.whatsapp_backend_env_sidecar():
  {==}

def Laws.whatsapp_backend_env_unknown_native():
  {==}

def Laws.whatsapp_backend_stored_follows():
  {==}

def Laws.whatsapp_backend_stored_sidecar():
  {==}

def Laws.whatsapp_backend_default_native(raw):
  {==}

def Laws.settings_backend_switch_writes_stored(env, stored, picked):
  {==}

def Laws.settings_backend_switch_follows_at_restart(picked):
  {==}

def Laws.settings_backend_switch_env_beats(picked):
  {==}

def Laws.wa_native_session_reuses():
  {==}

def Laws.wa_native_fresh_pairs():
  {==}

def Laws.wa_native_history_both_types():
  {==}

def Laws.wa_native_history_full_progress(progress):
  {==}

def Laws.wa_native_history_partial_not_complete():
  {==}

# ---------------------------------------------------------------------------
# T-31: Media previews in chat (album grouping, lightbox navigation)
# ---------------------------------------------------------------------------

def Laws.album_joins_within_window():
  {==}

def Laws.album_stops_at_cap():
  {==}

def Laws.album_non_visual_breaks():
  {==}

def Laws.album_sender_change_breaks():
  {==}

def Laws.album_over_window_breaks():
  {==}

def Laws.lightbox_prev_stops_at_zero():
  {==}

def Laws.lightbox_prev_steps_back():
  {==}

def Laws.lightbox_next_advances():
  {==}

def Laws.lightbox_next_stops_at_end():
  {==}

# ---------------------------------------------------------------------------
# Item 9: message emoji reactions
# ---------------------------------------------------------------------------

def Laws.reaction_add_absent_adds():
  {==}

def Laws.reaction_add_dedups():
  {==}

def Laws.reaction_add_idempotent():
  {==}

def Laws.reaction_remove_removes():
  {==}

def Laws.reaction_remove_idempotent():
  {==}

def Laws.reaction_sync_last_write_wins():
  {==}

def Laws.reaction_toggle_picks_absent():
  {==}

def Laws.reaction_toggle_clears_present():
  {==}

def Laws.reaction_failure_rolls_back():
  {==}
# Telegram archived chats sync (folder 1)
# ---------------------------------------------------------------------------

def Laws.archive_pass_always_archives():
  {==}

def Laws.main_folder_archived_by_folder_id():
  {==}

def Laws.main_folder_plain_not_archived():
  {==}

def Laws.archive_pager_short_page_ends():
  {==}

def Laws.archive_pager_full_page_needs_anchor():
  {==}

def Laws.archive_pager_full_page_with_anchor_continues():
  {==}
# Item 8: Slack external uploads + stale Socket Mode failure signals.
def Laws.slack_stale_failure_dropped():
  {==}

def Laws.slack_live_failure_kept():
  {==}

def Laws.slack_message_always_kept():
  {==}
# ---------------------------------------------------------------------------
# Item 17: Fold navigation, return anchor, and Next-Unread
# ---------------------------------------------------------------------------

def Laws.fold_open_expands(curr, room):
  match curr:
    case Laws.FoldList{}:
      {==}
    case Laws.FoldExpanded{r}:
      {==}

def Laws.fold_search_open_expands(curr, room):
  match curr:
    case Laws.FoldList{}:
      {==}
    case Laws.FoldExpanded{r}:
      {==}

def Laws.fold_back_collapses(room):
  {==}

def Laws.fold_back_in_list_stays():
  {==}

def Laws.fold_timer_never_advances(curr):
  match curr:
    case Laws.FoldList{}:
      {==}
    case Laws.FoldExpanded{r}:
      {==}

def Laws.fold_receipt_never_advances(curr):
  match curr:
    case Laws.FoldList{}:
      {==}
    case Laws.FoldExpanded{r}:
      {==}

def Laws.fold_incoming_never_advances(curr):
  match curr:
    case Laws.FoldList{}:
      {==}
    case Laws.FoldExpanded{r}:
      {==}

def Laws.fold_collapse_keeps_anchor(state):
  match state:
    case Laws.MkFoldState{view, anchor}:
      match view:
        case Laws.FoldList{}:
          {==}
        case Laws.FoldExpanded{r}:
          {==}

def Laws.fold_anchor_round_trip():
  {==}

def Laws.fold_collapse_in_list_keeps_anchor(anchor):
  {==}

def Laws.fold_same_name_distinct_keys():
  {==}

def Laws.fold_same_key_matches():
  {==}

def Laws.fold_same_name_same_room_other_platform():
  {==}

def Laws.fold_muted_never_next():
  {==}

def Laws.fold_archived_never_next():
  {==}

def Laws.fold_read_never_next():
  {==}

def Laws.fold_open_room_skipped():
  {==}

def Laws.fold_only_unread_is_open_room():
  {==}

def Laws.fold_last_unread_next():
  {==}

def Laws.fold_first_eligible_wins():
  {==}

def Laws.fold_simultaneous_arrivals_ordered():
  {==}

def Laws.fold_no_next_during_search():
  {==}

def Laws.fold_next_activation_matches():
  {==}

def Laws.fold_next_activation_stale():
  {==}

def Laws.fold_next_activation_vanished():
  {==}

def Laws.fold_next_activation_ineligible():
  {==}

def Laws.fold_next_activation_search_bound():
  {==}

def Laws.fold_restore_empty():
  {==}

def Laws.fold_restore_keeps_room():
  {==}

def Laws.fold_open_clears_opened():
  {==}

def Laws.fold_open_leaves_other():
  {==}

def Laws.fold_preview_never_clears():
  {==}

# ---------------------------------------------------------------------------
# Item 18: Fold shell — unread filter, search Escape return, column cap
# ---------------------------------------------------------------------------

def Laws.fold_unread_keeps_unread_room():
  {==}

def Laws.fold_unread_drops_read_room():
  {==}

def Laws.fold_unread_drops_muted_room():
  {==}

def Laws.fold_unread_drops_archived_room():
  {==}

def Laws.fold_all_keeps_every_room(count, muted, archived):
  {==}

def Laws.fold_filter_keeps_order():
  {==}

def Laws.fold_escape_first_returns_query():
  {==}

def Laws.fold_escape_second_clears():
  {==}

def Laws.fold_escape_third_folds():
  {==}

def Laws.fold_escape_idle_none():
  {==}

def Laws.fold_column_capped_880():
  {==}

def Laws.fold_window_min_900x600():
  {==}

def Laws.draft_caret_restores_saved():
  {==}

def Laws.draft_caret_clamps_past_end():
  {==}

def Laws.draft_caret_none_is_end():
  {==}

def Laws.draft_caret_none_empty_is_zero():
  {==}

def Laws.fold_next_row_named_when_next():
  {==}

def Laws.fold_next_row_see_all_when_empty():
  {==}

def Laws.fold_next_row_hidden_during_search():
  {==}

def Laws.fold_next_row_hidden_in_list():
  {==}

def Laws.fold_escape_zoom_fit_first():
  {==}

def Laws.fold_escape_lightbox_close():
  {==}

def Laws.fold_escape_overlay_third():
  {==}

def Laws.fold_escape_chat_search_fourth():
  {==}

def Laws.fold_escape_return_query_fifth():
  {==}

def Laws.fold_escape_fold_sixth():
  {==}

def Laws.fold_escape_clear_query_seventh():
  {==}

def Laws.fold_escape_ladder_idle_none():
  {==}

def Laws.fold_caption_above_zoom_bar():
  {==}

def Laws.fold_identity_bar_72():
  {==}

def Laws.fold_composer_74():
  {==}

def Laws.fold_next_row_68():
  {==}

# ---------------------------------------------------------------------------
# Item 20: welcome, Settings return, auth username, slider thumb, tray route
# ---------------------------------------------------------------------------

def Laws.welcome_card_max_560():
  {==}

def Laws.welcome_cta_uniform():
  {==}

def Laws.welcome_lands_in_chats():
  {==}

def Laws.welcome_never_lands_expanded():
  {==}

def Laws.settings_back_returns():
  {==}

def Laws.settings_esc_returns():
  {==}

def Laws.settings_return_keeps_view(c):
  {==}

def Laws.settings_return_never_opens(c):
  {==}

def Laws.account_sign_in_when_disconnected():
  {==}

def Laws.account_sign_out_when_connected():
  {==}

def Laws.auth_username_kept():
  {==}

def Laws.auth_username_cleared():
  {==}

def Laws.media_slider_thumb_circle():
  {==}

def Laws.tray_route_opens():
  {==}

def Laws.tray_route_no_room():
  {==}

# ---------------------------------------------------------------------------
# Inbox preview: strictly one line
# ---------------------------------------------------------------------------

def Laws.preview_collapses_runs():
  {==}

def Laws.preview_trims_ends():
  {==}

def Laws.preview_collapse_idempotent():
  {==}

# ---------------------------------------------------------------------------
# Search re-run: an identical completed query keeps its hits
# ---------------------------------------------------------------------------

def Laws.search_rerun_completed_keeps():
  {==}

def Laws.search_rerun_unfinished_runs():
  {==}

def Laws.search_rerun_changed_runs():
  {==}

def Laws.search_rerun_fresh_runs():
  {==}

def Laws.sign_in_mounts_panel_when_disconnected_expanded():
  {==}

def Laws.sign_in_hidden_when_disconnected_list():
  {==}

def Laws.sign_in_hidden_when_connected_expanded():
  {==}

def Laws.sign_in_lands_expanded_when_disconnected():
  {==}

def Laws.sign_in_lands_list_when_connected():
  {==}

def Laws.auth_back_folds_to_list():
  {==}

def Laws.auth_back_stays_list():
  {==}
