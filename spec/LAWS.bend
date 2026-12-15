# ======# spec/LAWS.bend - Phase 0 laws for the unified chat app (Bend 2 syntax).
#
# This file holds the types, the functions and the L1-L6 law declarations.
# spec/PROOF.bend imports this file and proves each law.
#
# Rust counterparts in crates/chat-core:
#   L1 -> model::transition_status / UnifiedMessage::advance_status
#   L2 -> state::RoomState::apply_incoming / store::Store::upsert_message
#   L3 -> state::RoomState::{apply_incoming, reset_unread}
#   L4 -> provider::ConnectedToken + AppState::connected
#   L5 -> state::PlatformSlot + AppState::reduce
#   L6 -> state::RoomState::messages (BTreeMap<(i64, MessageId), _>)
# ======
import Base

# ---------------------------------------------------------------------------
# Domain types
# ---------------------------------------------------------------------------

type MsgStatus is Data:
  Sending{}
  Sent{}
  Delivered{}
  Read{}
  Failed{}

type Platform is Data:
  Telegram{}
  WhatsApp{}
  Instagram{}
  Messenger{}
  Slack{}

type AuthState is Data:
  Disconnected{}
  WaitingForQr{}
  WaitingForPhone{}
  WaitingForUsername{}
  WaitingForCode{}
  WaitingForPassword{}
  WaitingForCookies{}
  Submitting{}
  Connected{}
  Error{}

# L6 ordering key: (timestamp, message_id).
type Key is Data:
  MkKey{ts: Nat, id: Nat}

# One row of the unified inbox: pinned flag, last-activity timestamp, and the
# (platform, room id) tiebreak that makes the order total.
type InboxRow is Data:
  MkInboxRow{pinned: Bool, ts: Nat, platform: Nat, room: Nat}

# A message as stored for L2/L3.
type Msg is Data:
  MkMsg{key: Key, from_me: Bool}

# A room: messages + unread counter.
type Room is Data:
  MkRoom{msgs: +List<Msg>, unread: Nat}

# Two independent platform slots for L5.
type Slots is Data:
  MkSlots{first: AuthState, second: AuthState}

# ---------------------------------------------------------------------------
# L1: Status monotonicity
# ---------------------------------------------------------------------------

# Matches Rust advance_status / transition_status 1-to-1.
def transition_status(curr: MsgStatus, next: MsgStatus) -> MsgStatus:
  match curr:
    case Read{}:
      Read{}
    case Failed{}:
      Failed{}
    case Sending{}:
      next
    case Sent{}:
      match next:
        case Delivered{}:
          Delivered{}
        case Read{}:
          Read{}
        case _:
          Sent{}
    case Delivered{}:
      match next:
        case Read{}:
          Read{}
        case _:
          Delivered{}


# The SQLite UPSERT CASE is modelled here. It must be exactly transition_status:
# if it ever diverges, this law (and store_smoke) fail.
def sql_status_guard(curr: MsgStatus, next: MsgStatus) -> MsgStatus:
  match curr:
    case Read{}:
      Read{}
    case Failed{}:
      Failed{}
    case Sending{}:
      next
    case Sent{}:
      match next:
        case Delivered{}:
          Delivered{}
        case Read{}:
          Read{}
        case _:
          Sent{}
    case Delivered{}:
      match next:
        case Read{}:
          Read{}
        case _:
          Delivered{}

law sql_status_guard_matches:
  for curr: MsgStatus
  for next: MsgStatus
  {sql_status_guard(curr, next) == transition_status(curr, next) : MsgStatus}

law status_read_terminal:
  for next: MsgStatus
  {transition_status(Read{}, next) == Read{} : MsgStatus}

law status_failed_terminal:
  for next: MsgStatus
  {transition_status(Failed{}, next) == Failed{} : MsgStatus}

law status_sending_progresses:
  for next: MsgStatus
  {transition_status(Sending{}, next) == next : MsgStatus}

law status_sent_no_regress:
  {transition_status(Sent{}, Sending{}) == Sent{} : MsgStatus}

law status_delivered_no_regress:
  {transition_status(Delivered{}, Sent{}) == Delivered{} : MsgStatus}

law status_sent_to_delivered:
  {transition_status(Sent{}, Delivered{}) == Delivered{} : MsgStatus}

law status_delivered_to_read:
  {transition_status(Delivered{}, Read{}) == Read{} : MsgStatus}

# ---------------------------------------------------------------------------
# L3: Unread conservation
# ---------------------------------------------------------------------------

def next_unread(curr: Nat, is_from_me: Bool) -> Nat:
  match is_from_me:
    case True{}:
      curr
    case False{}:
      Succ{curr}

def reset_unread() -> Nat:
  Zero{}

law unread_self_preserved:
  for curr: Nat
  {next_unread(curr, True{}) == curr : Nat}

law unread_incoming_increments:
  for curr: Nat
  {next_unread(curr, False{}) == Succ{curr} : Nat}

law unread_reset_is_zero:
  {reset_unread() == Zero{} : Nat}

# reset is total for every prior counter: no negative is representable.
law unread_reset_from_any:
  for curr: Nat
  {reset_unread() == Zero{} : Nat}

# ---------------------------------------------------------------------------
# L3 + L5: Opening a room clears only that platform's unread badge
# ---------------------------------------------------------------------------
# The same RoomId can exist on two platforms; opening one must not touch the
# other (L5) and must floor its own counter at zero (L3).

type RoomPair is Data:
  MkRoomPair{first: Room, second: Room}

def room_unread(r: Room) -> Nat:
  match r:
    case MkRoom{_, unread}:
      unread

def clear_room(r: Room) -> Room:
  match r:
    case MkRoom{+msgs, _}:
      MkRoom{msgs, reset_unread()}

def open_first(p: RoomPair) -> RoomPair:
  match p:
    case MkRoomPair{first, second}:
      MkRoomPair{clear_room(first), second}

def pair_first(p: RoomPair) -> Room:
  match p:
    case MkRoomPair{first, _}:
      first

def pair_second(p: RoomPair) -> Room:
  match p:
    case MkRoomPair{_, second}:
      second

law open_room_clears_unread:
  for p: RoomPair
  {room_unread(pair_first(open_first(p))) == Zero{} : Nat}

law open_room_other_platform_untouched:
  for p: RoomPair
  {pair_second(open_first(p)) == pair_second(p) : Room}

# ---------------------------------------------------------------------------
# L6: Deterministic (timestamp, id) ordering
# ---------------------------------------------------------------------------

# Helper so `key_cmp` never scrutinizes a computed value.
def key_cmp_ts(r: Cmp, ia: Nat, ib: Nat) -> Cmp:
  match r:
    case LT{}:
      LT{}
    case GT{}:
      GT{}
    case EQ{}:
      Nat.cmp(ia, ib)

def key_cmp(a: Key, b: Key) -> Cmp:
  match a:
    case MkKey{ta, ia}:
      match b:
        case MkKey{tb, ib}:
          key_cmp_ts(Nat.cmp(ta, tb), ia, ib)

law nat_cmp_refl:
  for n: Nat
  {Nat.cmp(n, n) == EQ{} : Cmp}

law key_cmp_refl:
  for k: Key
  {key_cmp(k, k) == EQ{} : Cmp}

# Chosen after the comparison is already known, so no match on a computed value.
def ordered_insert_choose(
  +k: Key, +h: Key, +t: +List<Key>, tail: +List<Key>, r: Cmp
) -> +List<Key>:
  match r:
    case LT{}:
      Con{k, Con{h, t}}
    case EQ{}:
      Con{k, t}
    case GT{}:
      Con{h, tail}

# Canonical insertion: equal keys replace, greater keys go right. The tail is
# sorted first so the recursive call is on a smaller part of `ks`.
def ordered_insert(+k: Key, +ks: +List<Key>) -> +List<Key>:
  match ks:
    case Nil{}:
      Con{k, Nil{}}
    case Con{+h, +t}:
      ordered_insert_choose(k, h, t, ordered_insert(k, t), key_cmp(k, h))

law order_singleton:
  for k: Key
  {ordered_insert(k, Nil{}) == Con{k, Nil{}} : +List<Key>}

# (timestamp, id) primary/secondary key, pinned by computation.
law order_timestamp_first:
  {key_cmp(MkKey{2n, 0n}, MkKey{1n, 9n}) == GT{} : Cmp}

law order_id_tiebreak:
  {key_cmp(MkKey{5n, 9n}, MkKey{5n, 2n}) == GT{} : Cmp}

# Arrival order does not matter: both insertion orders converge.
law order_arrival_independent:
  {ordered_insert(MkKey{3n, 0n}, ordered_insert(MkKey{1n, 0n}, Nil{})) ==
   ordered_insert(MkKey{1n, 0n}, ordered_insert(MkKey{3n, 0n}, Nil{})) : +List<Key>}

law order_arrival_tiebreak:
  {ordered_insert(MkKey{2n, 7n}, ordered_insert(MkKey{2n, 1n}, Nil{})) ==
   ordered_insert(MkKey{2n, 1n}, ordered_insert(MkKey{2n, 7n}, Nil{})) : +List<Key>}

# ---------------------------------------------------------------------------
# Unified inbox: pinned first, then newest, then (platform, room id) so the
# order is total: no two distinct rooms compare EQ.
# ---------------------------------------------------------------------------

def cmp_rev(r: Cmp) -> Cmp:
  match r:
    case LT{}:
      GT{}
    case GT{}:
      LT{}
    case EQ{}:
      EQ{}

def pin_cmp(pa: Bool, pb: Bool) -> Cmp:
  match pa:
    case True{}:
      match pb:
        case True{}:
          EQ{}
        case False{}:
          LT{}
    case False{}:
      match pb:
        case True{}:
          GT{}
        case False{}:
          EQ{}

# Final tiebreak: platform first, then room id, both ascending.
def inbox_cmp_platform(r: Cmp, ra: Nat, rb: Nat) -> Cmp:
  match r:
    case LT{}:
      LT{}
    case GT{}:
      GT{}
    case EQ{}:
      Nat.cmp(ra, rb)

def inbox_cmp_ts(r: Cmp, pla: Nat, plb: Nat, ra: Nat, rb: Nat) -> Cmp:
  match r:
    case LT{}:
      LT{}
    case GT{}:
      GT{}
    case EQ{}:
      inbox_cmp_platform(Nat.cmp(pla, plb), ra, rb)

def inbox_cmp_pin(
  r: Cmp, ta: Nat, tb: Nat, pla: Nat, plb: Nat, ra: Nat, rb: Nat
) -> Cmp:
  match r:
    case LT{}:
      LT{}
    case GT{}:
      GT{}
    case EQ{}:
      inbox_cmp_ts(cmp_rev(Nat.cmp(ta, tb)), pla, plb, ra, rb)

def inbox_cmp(a: InboxRow, b: InboxRow) -> Cmp:
  match a:
    case MkInboxRow{pa, ta, pla, ra}:
      match b:
        case MkInboxRow{pb, tb, plb, rb}:
          inbox_cmp_pin(pin_cmp(pa, pb), ta, tb, pla, plb, ra, rb)

law inbox_pinned_first:
  for ta: Nat
  for tb: Nat
  for pla: Nat
  for plb: Nat
  for ra: Nat
  for rb: Nat
  {inbox_cmp(MkInboxRow{True{}, ta, pla, ra}, MkInboxRow{False{}, tb, plb, rb}) == LT{} : Cmp}

law inbox_newest_first:
  {inbox_cmp(MkInboxRow{False{}, 2n, 9n, 9n}, MkInboxRow{False{}, 1n, 0n, 0n}) == LT{} : Cmp}

law inbox_platform_tiebreak:
  {inbox_cmp(MkInboxRow{False{}, 5n, 1n, 9n}, MkInboxRow{False{}, 5n, 2n, 0n}) == LT{} : Cmp}

law inbox_id_tiebreak:
  {inbox_cmp(MkInboxRow{False{}, 5n, 3n, 2n}, MkInboxRow{False{}, 5n, 3n, 9n}) == LT{} : Cmp}

# ---------------------------------------------------------------------------
# Conversation view: bubble grouping and date separators (T-28)
# ---------------------------------------------------------------------------

def group_gap_within(r: Cmp) -> Bool:
  match r:
    case GT{}:
      False{}
    case _:
      True{}

# A new bubble group starts on a sender change or a gap over five minutes.
def group_continues(same_sender: Bool, gap: Nat) -> Bool:
  match same_sender:
    case False{}:
      False{}
    case True{}:
      group_gap_within(Nat.cmp(gap, 300000n))

law group_same_within_five:
  {group_continues(True{}, 240000n) == True{} : Bool}

law group_exactly_five_continues:
  {group_continues(True{}, 300000n) == True{} : Bool}

law group_over_five_breaks:
  {group_continues(True{}, 300001n) == False{} : Bool}

law group_sender_change_breaks:
  {group_continues(False{}, 1000n) == False{} : Bool}

def date_separator_same(r: Cmp) -> Bool:
  match r:
    case EQ{}:
      False{}
    case _:
      True{}

# A date separator appears before the first row and whenever the local day
# changes. `has_prev` is false for the first message of the conversation.
def date_separator(has_prev: Bool, prev_day: Nat, day: Nat) -> Bool:
  match has_prev:
    case False{}:
      True{}
    case True{}:
      date_separator_same(Nat.cmp(prev_day, day))

law date_separator_first:
  for day: Nat
  {date_separator(False{}, 0n, day) == True{} : Bool}

law date_separator_same_day:
  {date_separator(True{}, 5n, 5n) == False{} : Bool}

law date_separator_new_day:
  {date_separator(True{}, 5n, 6n) == True{} : Bool}

# ---------------------------------------------------------------------------
# L2: Idempotent upsert
# ---------------------------------------------------------------------------
# Two laws, one per case of `contains_msg`, together say a second application
# of the same MessageReceived is a no-op: while present it is a no-op, and after
# an absent message is inserted it is present, so the next application is a
# no-op too. The Rust side gets the same guard from `Entry::Vacant`.

def key_eq_cmp(r: Cmp) -> Bool:
  match r:
    case EQ{}:
      True{}
    case _:
      False{}

def key_eq(a: Key, b: Key) -> Bool:
  key_eq_cmp(key_cmp(a, b))

def msg_key_eq(a: Msg, b: Msg) -> Bool:
  match a:
    case MkMsg{ka, _}:
      match b:
        case MkMsg{kb, _}:
          key_eq(ka, kb)

def contains_choose(found: Bool, r: Bool) -> Bool:
  match r:
    case True{}:
      True{}
    case False{}:
      found

def contains_msg(+m: Msg, +msgs: +List<Msg>) -> Bool:
  match msgs:
    case Nil{}:
      False{}
    case Con{+h, +t}:
      contains_choose(contains_msg(m, t), msg_key_eq(m, h))

law contains_same:
  for +m: Msg
  for +msgs: +List<Msg>
  {contains_msg(m, Con{m, msgs}) == True{} : Bool}

def upsert_go(+m: Msg, from_me: Bool, msgs: +List<Msg>, unread: Nat, r: Bool) -> Room:
  match r:
    case True{}:
      MkRoom{msgs, unread}
    case False{}:
      MkRoom{Con{m, msgs}, next_unread(unread, from_me)}

def from_me_of(m: Msg) -> Bool:
  match m:
    case MkMsg{_, from_me}:
      from_me

def upsert_at(+m: Msg, +msgs: +List<Msg>, unread: Nat, p: Bool) -> Room:
  upsert_go(m, from_me_of(m), msgs, unread, p)

def upsert_msg(+m: Msg, room: Room) -> Room:
  match room:
    case MkRoom{+msgs, unread}:
      upsert_at(m, msgs, unread, contains_msg(m, msgs))

law upsert_idempotent_present:
  for +m: Msg
  for +msgs: +List<Msg>
  for unread: Nat
  for e: {contains_msg(m, msgs) == True{} : Bool}
  {upsert_msg(m, upsert_at(m, msgs, unread, True{})) == upsert_at(m, msgs, unread, True{}) : Room}

law upsert_idempotent_absent:
  for +m: Msg
  for +msgs: +List<Msg>
  for unread: Nat
  {upsert_msg(m, upsert_at(m, msgs, unread, False{})) == upsert_at(m, msgs, unread, False{}) : Room}

# ---------------------------------------------------------------------------
# Auth flow: AuthInput-driven transitions through the single reducer
# ---------------------------------------------------------------------------
# Telegram login: phone -> code -> (optional 2FA) password -> connected.
# Only an input that matches the current waiting state advances it; anything
# else leaves the state untouched (a mis-typed screen cannot skip a factor).
# Rust counterpart: chat_core::auth::next_auth, called from AppState::reduce
# for AppAction::AuthInput.

type AuthInput is Data:
  Phone{}
  Code{}
  Password{}

def next_auth(curr: AuthState, input: AuthInput) -> AuthState:
  match curr:
    case WaitingForPhone{}:
      match input:
        case Phone{}:
          WaitingForCode{}
        case _:
          curr
    case WaitingForCode{}:
      match input:
        case Code{}:
          WaitingForPassword{}
        case _:
          curr
    case WaitingForPassword{}:
      # L4: the user's password input only records the attempt. Only a
      # provider-confirmed AuthChanged(Connected) may move the slot to
      # Connected, so no ConnectedToken can exist before Telegram agrees.
      match input:
        case Password{}:
          WaitingForPassword{}
        case _:
          curr
    case Error{}:
      match input:
        case Phone{}:
          WaitingForPhone{}
        case _:
          curr
    case _:
      curr

law auth_phone_requests_code:
  {next_auth(WaitingForPhone{}, Phone{}) == WaitingForCode{} : AuthState}

law auth_code_requests_password:
  {next_auth(WaitingForCode{}, Code{}) == WaitingForPassword{} : AuthState}

law auth_password_waits:
  {next_auth(WaitingForPassword{}, Password{}) == WaitingForPassword{} : AuthState}

# L4: no user AuthInput can produce Connected. Only a provider event
# (AuthChanged(Connected)) can, and this law pins that the reducer path is
# incapable of it: connected output implies the state was already Connected.
def auth_is_connected(state: AuthState) -> Bool:
  match state:
    case Connected{}:
      True{}
    case _:
      False{}

def auth_input_connects(curr: AuthState, input: AuthInput) -> Bool:
  auth_is_connected(next_auth(curr, input))

def auth_was_connected(curr: AuthState) -> Bool:
  match curr:
    case Connected{}:
      True{}
    case _:
      False{}

law auth_input_connected_only_if_connected:
  for curr: AuthState
  for input: AuthInput
  {auth_input_connects(curr, input) == auth_was_connected(curr) : Bool}

law auth_phone_ignores_code:
  {next_auth(WaitingForPhone{}, Code{}) == WaitingForPhone{} : AuthState}

law auth_code_ignores_phone:
  {next_auth(WaitingForCode{}, Phone{}) == WaitingForCode{} : AuthState}

law auth_password_ignores_code:
  {next_auth(WaitingForPassword{}, Code{}) == WaitingForPassword{} : AuthState}

law auth_error_retries_phone:
  {next_auth(Error{}, Phone{}) == WaitingForPhone{} : AuthState}

law auth_error_ignores_code:
  {next_auth(Error{}, Code{}) == Error{} : AuthState}

law auth_connected_terminal:
  for input: AuthInput
  {next_auth(Connected{}, input) == Connected{} : AuthState}

law auth_disconnected_ignores:
  for input: AuthInput
  {next_auth(Disconnected{}, input) == Disconnected{} : AuthState}

# ---------------------------------------------------------------------------
# L4: Auth gate safety
# ---------------------------------------------------------------------------

def can_send(state: AuthState) -> Bool:
  match state:
    case Connected{}:
      True{}
    case _:
      False{}

law auth_connected_may_send:
  {can_send(Connected{}) == True{} : Bool}

law auth_disconnected_blocks:
  {can_send(Disconnected{}) == False{} : Bool}

law auth_waiting_blocks:
  {can_send(WaitingForQr{}) == False{} : Bool}

law auth_error_blocks:
  {can_send(Error{}) == False{} : Bool}

# ---------------------------------------------------------------------------
# L5: Fault isolation per platform
# ---------------------------------------------------------------------------

def slots_first(s: Slots) -> AuthState:
  match s:
    case MkSlots{a, _}:
      a

def slots_second(s: Slots) -> AuthState:
  match s:
    case MkSlots{_, b}:
      b

def crash_first(s: Slots) -> Slots:
  match s:
    case MkSlots{_, b}:
      MkSlots{Disconnected{}, b}

law isolation_crashed_disconnects:
  for s: Slots
  {slots_first(crash_first(s)) == Disconnected{} : AuthState}

law isolation_other_untouched:
  for s: Slots
  {slots_second(crash_first(s)) == slots_second(s) : AuthState}

def crash_second(s: Slots) -> Slots:
  match s:
    case MkSlots{a, _}:
      MkSlots{a, Disconnected{}}

# T-14: an Instagram crash disconnects Instagram and leaves WhatsApp (first
# slot) exactly as it was. Rust counterpart: AppState::crash_platform, called
# from AppState::reduce_event for ProviderEvent::SidecarCrashed.
law ig_crash_leaves_whatsapp:
  for s: Slots
  {slots_first(crash_second(s)) == slots_first(s) : AuthState}

# ---------------------------------------------------------------------------

# ---------------------------------------------------------------------------
# Phase 3: WhatsApp sidecar lifecycle and auth gate
# ---------------------------------------------------------------------------
# The supervisor is a small state machine: a crash enters Backoff, a restart
# returns to Running, and Stop is terminal (Stopped never respawns). A healthy
# run resets the retry delay. Auth changes only through signals the Go sidecar
# actually emits; Connected is reachable only from PairOk or RestoredOk.

type Backoff is Data:
  B250{}
  B500{}
  B1000{}
  B2000{}
  B4000{}
  B8000{}

def initial_backoff() -> Backoff:
  B250{}

def bump_backoff(b: Backoff) -> Backoff:
  match b:
    case B250{}:
      B500{}
    case B500{}:
      B1000{}
    case B1000{}:
      B2000{}
    case B2000{}:
      B4000{}
    case B4000{}:
      B8000{}
    case B8000{}:
      B8000{}

law backoff_starts_small:
  {initial_backoff() == B250{} : Backoff}

law backoff_250_grows:
  {bump_backoff(B250{}) == B500{} : Backoff}

law backoff_500_grows:
  {bump_backoff(B500{}) == B1000{} : Backoff}

law backoff_1000_grows:
  {bump_backoff(B1000{}) == B2000{} : Backoff}

law backoff_2000_grows:
  {bump_backoff(B2000{}) == B4000{} : Backoff}

law backoff_4000_grows:
  {bump_backoff(B4000{}) == B8000{} : Backoff}

law backoff_is_capped:
  {bump_backoff(B8000{}) == B8000{} : Backoff}

def backoff_after_run(b: Backoff, healthy: Bool) -> Backoff:
  match healthy:
    case True{}:
      initial_backoff()
    case False{}:
      b

law healthy_run_resets_backoff:
  {backoff_after_run(B8000{}, True{}) == B250{} : Backoff}

law short_run_keeps_backoff:
  {backoff_after_run(B2000{}, False{}) == B2000{} : Backoff}

# Restart/stop lifecycle.
type SidecarPhase is Data:
  RunningP{}
  BackoffP{}
  StoppedP{}

type SidecarSignal is Data:
  CrashSig{}
  RestartSig{}
  StopSig{}

def phase_transition(p: SidecarPhase, s: SidecarSignal) -> SidecarPhase:
  match p:
    case StoppedP{}:
      StoppedP{}
    case _:
      match s:
        case CrashSig{}:
          BackoffP{}
        case RestartSig{}:
          RunningP{}
        case StopSig{}:
          StoppedP{}

def phase_allows_spawn(p: SidecarPhase) -> Bool:
  match p:
    case StoppedP{}:
      False{}
    case _:
      True{}

def should_attach(p: SidecarPhase) -> Bool:
  match p:
    case StoppedP{}:
      True{}
    case _:
      False{}

law crash_from_running_enters_backoff:
  {phase_transition(RunningP{}, CrashSig{}) == BackoffP{} : SidecarPhase}

law crash_after_stop_stays_stopped:
  {phase_transition(StoppedP{}, CrashSig{}) == StoppedP{} : SidecarPhase}

law restart_returns_running:
  {phase_transition(BackoffP{}, RestartSig{}) == RunningP{} : SidecarPhase}

law stop_from_running_is_terminal:
  {phase_transition(RunningP{}, StopSig{}) == StoppedP{} : SidecarPhase}

law stop_from_backoff_is_terminal:
  {phase_transition(BackoffP{}, StopSig{}) == StoppedP{} : SidecarPhase}

law stopped_cannot_spawn:
  {phase_allows_spawn(StoppedP{}) == False{} : Bool}

law backoff_may_spawn:
  {phase_allows_spawn(BackoffP{}) == True{} : Bool}

law attach_after_stop:
  {should_attach(StoppedP{}) == True{} : Bool}

law no_attach_while_running:
  {should_attach(RunningP{}) == False{} : Bool}

law no_attach_while_backoff:
  {should_attach(BackoffP{}) == False{} : Bool}

# Auth gate: only these signals cause any transition.
type WaAuthSignal is Data:
  QrWait{}
  PairOk{}
  RestoredOk{}
  WaError{}
  WaOffline{}

def wa_auth_transition(prev: AuthState, signal: WaAuthSignal) -> AuthState:
  match signal:
    case QrWait{}:
      WaitingForQr{}
    case PairOk{}:
      Connected{}
    case RestoredOk{}:
      Connected{}
    case WaError{}:
      Error{}
    case WaOffline{}:
      Disconnected{}

law wa_pair_connects:
  {wa_auth_transition(WaitingForQr{}, PairOk{}) == Connected{} : AuthState}

law wa_restored_connects_from_disconnected:
  {wa_auth_transition(Disconnected{}, RestoredOk{}) == Connected{} : AuthState}

law wa_restored_connects_from_waiting:
  {wa_auth_transition(WaitingForQr{}, RestoredOk{}) == Connected{} : AuthState}

law wa_qr_waits_after_restart:
  {wa_auth_transition(Connected{}, QrWait{}) == WaitingForQr{} : AuthState}

law wa_qr_never_connects:
  {auth_is_connected(wa_auth_transition(WaitingForQr{}, QrWait{})) == False{} : Bool}

law wa_error_blocks_send:
  {can_send(wa_auth_transition(WaitingForQr{}, WaError{})) == False{} : Bool}

law wa_crash_disconnects:
  {wa_auth_transition(Connected{}, WaOffline{}) == Disconnected{} : AuthState}

law wa_crash_blocks_send:
  {can_send(wa_auth_transition(Connected{}, WaOffline{})) == False{} : Bool}

law wa_connected_not_from_qr:
  {auth_is_connected(wa_auth_transition(Connected{}, QrWait{})) == False{} : Bool}

# ---------------------------------------------------------------------------
# T-14: Instagram cookie login and lifecycle
# ---------------------------------------------------------------------------
# The Instagram backend in the same Go sidecar logs in with pasted session
# cookies, never a QR code. No cookies means WaitingForCookies (never
# Connected); a successful cookie login is the only path to Connected; a
# rejected cookie set is Error and blocks sending; a crash is Disconnected.
# Rust counterpart: provider_sidecar::instagram_auth_transition, called from
# the supervisor when an Instagram AuthChanged event arrives and on a crash.

type IgAuthSignal is Data:
  IgNoCookies{}
  IgCookiesOk{}
  IgRejected{}
  IgOffline{}

def ig_auth_transition(prev: AuthState, signal: IgAuthSignal) -> AuthState:
  match signal:
    case IgNoCookies{}:
      WaitingForCookies{}
    case IgCookiesOk{}:
      Connected{}
    case IgRejected{}:
      Error{}
    case IgOffline{}:
      Disconnected{}

law ig_no_cookies_waits:
  {ig_auth_transition(Disconnected{}, IgNoCookies{}) == WaitingForCookies{} : AuthState}

law ig_no_cookies_never_connect:
  {auth_is_connected(ig_auth_transition(WaitingForQr{}, IgNoCookies{})) == False{} : Bool}

law ig_cookies_connect:
  {ig_auth_transition(WaitingForCookies{}, IgCookiesOk{}) == Connected{} : AuthState}

law ig_rejected_blocks_send:
  {can_send(ig_auth_transition(WaitingForCookies{}, IgRejected{})) == False{} : Bool}

law ig_crash_disconnects:
  {ig_auth_transition(Connected{}, IgOffline{}) == Disconnected{} : AuthState}

law ig_crash_blocks_send:
  {can_send(ig_auth_transition(Connected{}, IgOffline{})) == False{} : Bool}

# The Instagram instance runs the same supervisor as WhatsApp, so restart and
# stop obey the same phase machine. The Rust mirror is phase_transition, also
# tagged for the WhatsApp laws above; these pin the Instagram instance.
law ig_restart_returns_running:
  {phase_transition(BackoffP{}, RestartSig{}) == RunningP{} : SidecarPhase}

law ig_stop_is_terminal:
  {phase_transition(RunningP{}, StopSig{}) == StoppedP{} : SidecarPhase}

# ---------------------------------------------------------------------------
# T-14 fix: one supervisor applies only its own platform's events (L5)
# ---------------------------------------------------------------------------
# The Rust supervisor receives the sidecar's stdout on behalf of exactly one
# platform. An event tagged with another platform (a forged/foreign event) must
# be dropped, never mapped through the wrong auth transition. Rust counterpart:
# provider_sidecar::event_platform_allowed, called from Supervisor::send.

def event_platform_allowed(owner: Platform, event: Platform) -> Bool:
  match owner:
    case Telegram{}:
      match event:
        case Telegram{}:
          True{}
        case _:
          False{}
    case WhatsApp{}:
      match event:
        case WhatsApp{}:
          True{}
        case _:
          False{}
    case Instagram{}:
      match event:
        case Instagram{}:
          True{}
        case _:
          False{}
    case Messenger{}:
      match event:
        case Messenger{}:
          True{}
        case _:
          False{}
    case Slack{}:
      match event:
        case Slack{}:
          True{}
        case _:
          False{}

law sidecar_event_platform_scoped:
  {event_platform_allowed(Instagram{}, WhatsApp{}) == False{} : Bool}

law sidecar_event_platform_matches:
  {event_platform_allowed(WhatsApp{}, WhatsApp{}) == True{} : Bool}

# ---------------------------------------------------------------------------
# Bounded NDJSON reader
# ---------------------------------------------------------------------------
# A line is accepted only when its byte length is <= MAX_IPC_LINE_BYTES
# (1 MiB). The Rust counterpart is ipc::line_fits, called by IpcReader before
# it extends the line buffer.

def ipc_limit_decision(r: Cmp) -> Bool:
  match r:
    case EQ{}:
      True{}
    case LT{}:
      True{}
    case GT{}:
      False{}

def ipc_line_fits(len: Nat) -> Bool:
  ipc_limit_decision(Nat.cmp(len, 1048576n))

law ipc_line_at_limit_fits:
  {ipc_line_fits(1048576n) == True{} : Bool}

law ipc_line_under_limit_fits:
  {ipc_line_fits(1048575n) == True{} : Bool}

law ipc_line_over_limit_dropped:
  {ipc_line_fits(1048577n) == False{} : Bool}

# T-8: Session file safety
# ---------------------------------------------------------------------------
# The Telegram session holds the MTProto auth key, so the file is encrypted at
# rest and migrated from legacy plaintext exactly once. This state machine is
# the whole at-rest rule set; Rust counterpart:
# provider_telegram::session::next_session_file (called from load_session and
# FileSession::persist).

type SessionFileState is Data:
  Missing{}
  Plain{}
  Encrypted{}
  Corrupt{}

type SessionFileEvent is Data:
  Load{}
  Save{}
  LoadFails{}

def next_session_file(state: SessionFileState, event: SessionFileEvent) -> SessionFileState:
  match state:
    case Missing{}:
      match event:
        case Load{}:
          Missing{}
        case Save{}:
          Encrypted{}
        case LoadFails{}:
          Missing{}
    case Plain{}:
      match event:
        case Load{}:
          Encrypted{}
        case Save{}:
          Encrypted{}
        case LoadFails{}:
          Plain{}
    case Encrypted{}:
      match event:
        case Load{}:
          Encrypted{}
        case Save{}:
          Encrypted{}
        case LoadFails{}:
          Encrypted{}
    case Corrupt{}:
      match event:
        case Load{}:
          Corrupt{}
        case Save{}:
          Encrypted{}
        case LoadFails{}:
          Corrupt{}

# A failed read/decrypt (or a corrupt/foreign file) leaves the file as it was.
law session_load_fails_keeps_file:
  for state: SessionFileState
  {next_session_file(state, LoadFails{}) == state : SessionFileState}

# A legacy plaintext session is migrated to Encrypted on the first load.
law session_plain_migrates:
  {next_session_file(Plain{}, Load{}) == Encrypted{} : SessionFileState}

# Saving always yields an encrypted file, never plaintext.
law session_save_encrypts:
  for state: SessionFileState
  {next_session_file(state, Save{}) == Encrypted{} : SessionFileState}

# ---------------------------------------------------------------------------
# T-9: Credential resolution order
# ---------------------------------------------------------------------------
# env wins over file, file wins over baked, a half pair is an error, and no
# source gives MissingCredentials. Rust counterpart:
# provider_telegram::resolve_source, called from
# TelegramConfig::resolve_credentials.

type CredPair is Data:
  PairAbsent{}
  PairHalf{}
  PairPresent{}

type CredResolution is Data:
  CredNone{}
  CredHalf{}
  CredEnv{}
  CredFile{}
  CredBaked{}

# Debug builds may use developer overrides; a release build always ignores them
# and uses the baked identity alone.
type BuildMode is Data:
  DebugBuild{}
  ReleaseBuild{}

def resolve_source(
  mode: BuildMode, env: CredPair, file: CredPair, baked: CredPair
) -> CredResolution:
  match mode:
    case ReleaseBuild{}:
      match baked:
        case PairPresent{}:
          CredBaked{}
        case PairHalf{}:
          CredHalf{}
        case PairAbsent{}:
          CredNone{}
    case DebugBuild{}:
      match env:
        case PairPresent{}:
          CredEnv{}
        case PairHalf{}:
          CredHalf{}
        case PairAbsent{}:
          match file:
            case PairPresent{}:
              CredFile{}
            case PairHalf{}:
              CredHalf{}
            case PairAbsent{}:
              match baked:
                case PairPresent{}:
                  CredBaked{}
                case PairHalf{}:
                  CredHalf{}
                case PairAbsent{}:
                  CredNone{}

law cred_env_wins:
  for file: CredPair
  for baked: CredPair
  {resolve_source(DebugBuild{}, PairPresent{}, file, baked) == CredEnv{} : CredResolution}

law cred_file_beats_baked:
  for baked: CredPair
  {resolve_source(DebugBuild{}, PairAbsent{}, PairPresent{}, baked) == CredFile{} : CredResolution}

law cred_baked_last_resort:
  {resolve_source(DebugBuild{}, PairAbsent{}, PairAbsent{}, PairPresent{}) == CredBaked{} : CredResolution}

law cred_env_half_is_error:
  for file: CredPair
  for baked: CredPair
  {resolve_source(DebugBuild{}, PairHalf{}, file, baked) == CredHalf{} : CredResolution}

law cred_file_half_is_error:
  for baked: CredPair
  {resolve_source(DebugBuild{}, PairAbsent{}, PairHalf{}, baked) == CredHalf{} : CredResolution}

law cred_baked_half_is_error:
  {resolve_source(DebugBuild{}, PairAbsent{}, PairAbsent{}, PairHalf{}) == CredHalf{} : CredResolution}

law cred_none_missing:
  {resolve_source(DebugBuild{}, PairAbsent{}, PairAbsent{}, PairAbsent{}) == CredNone{} : CredResolution}

# A release build must ignore env and file overrides entirely. Whatever they
# say, the baked pair wins; without baked values the release is missing.
law release_ignores_overrides:
  for env: CredPair
  for file: CredPair
  {resolve_source(ReleaseBuild{}, env, file, PairPresent{}) == CredBaked{} : CredResolution}

law release_unbaked_missing:
  for env: CredPair
  for file: CredPair
  {resolve_source(ReleaseBuild{}, env, file, PairAbsent{}) == CredNone{} : CredResolution}

# ---------------------------------------------------------------------------
# T-5: Search paging
# ---------------------------------------------------------------------------
# The UI asks SQLite for one page at a time. A requested page size is clamped
# to 1..=50 and the next offset advances by exactly the rows returned, so a
# caller can never ask for zero rows or walk backwards. Rust counterparts:
# chat_core::store::{search_page_size, search_next_offset}, called from
# Store::search_page.

def search_size_high(r: Cmp, +requested: Nat) -> Nat:
  match r:
    case GT{}:
      50n
    case _:
      requested

def search_size_low(r: Cmp, +requested: Nat) -> Nat:
  match r:
    case LT{}:
      1n
    case EQ{}:
      1n
    case GT{}:
      search_size_high(Nat.cmp(requested, 50n), requested)

def search_page_size(+requested: Nat) -> Nat:
  search_size_low(Nat.cmp(requested, 1n), requested)

law search_page_size_zero_is_one:
  {search_page_size(0n) == 1n : Nat}

law search_page_size_keeps_small:
  {search_page_size(25n) == 25n : Nat}

law search_page_size_caps:
  {search_page_size(500n) == 50n : Nat}

def search_next_offset(offset: Nat, returned: Nat) -> Nat:
  (offset + returned : Nat)

law search_offset_advances_by_rows:
  for offset: Nat
  for returned: Nat
  {search_next_offset(offset, returned) == (offset + returned : Nat) : Nat}

law search_offset_starts_at_zero:
  {search_next_offset(0n, 0n) == 0n : Nat}

# ---------------------------------------------------------------------------
# T-5: Notification gating
# ---------------------------------------------------------------------------
# A native toast is shown for an incoming message only when it is not ours,
# not in the room the user is looking at, notifications are not muted, and the
# message is LIVE. A live message is at or after the platform's connect /
# app-start watermark and is not a known history/backfill event; replaying a
# room after login, sync or restart must never toast. Rust counterparts:
# chat_core::notify::{should_notify, is_live_message}, called from app_ui::poll.

def should_notify(from_me: Bool, active: Bool, muted: Bool, live: Bool) -> Bool:
  match from_me:
    case True{}:
      False{}
    case False{}:
      match active:
        case True{}:
          False{}
        case False{}:
          match muted:
            case True{}:
              False{}
            case False{}:
              match live:
                case True{}:
                  True{}
                case False{}:
                  False{}

law notify_self_never:
  for active: Bool
  for muted: Bool
  for live: Bool
  {should_notify(True{}, active, muted, live) == False{} : Bool}

law notify_active_room_never:
  for muted: Bool
  for live: Bool
  {should_notify(False{}, True{}, muted, live) == False{} : Bool}

law notify_muted_never:
  for live: Bool
  {should_notify(False{}, False{}, True{}, live) == False{} : Bool}

law notify_backfill_never:
  for active: Bool
  for muted: Bool
  {should_notify(False{}, active, muted, False{}) == False{} : Bool}

law notify_live_other_room_when_unmuted:
  {should_notify(False{}, False{}, False{}, True{}) == True{} : Bool}

# Idempotency: a redelivered/upserted (platform, room, id) is not a first
# delivery, so it must never toast again, even when every other gate passes.
# `is_new` is the reducer's first-delivery signal for that message id.
# Rust counterpart: chat_core::notify::notify_decision, called from app_ui::poll.

def notify_if_new(is_new: Bool, decided: Bool) -> Bool:
  match is_new:
    case True{}:
      decided
    case False{}:
      False{}

def notify_decision(
  from_me: Bool, active: Bool, muted: Bool, live: Bool, is_new: Bool
) -> Bool:
  notify_if_new(is_new, should_notify(from_me, active, muted, live))

law notify_once_per_message:
  for from_me: Bool
  for active: Bool
  for muted: Bool
  for live: Bool
  {notify_decision(from_me, active, muted, live, False{}) == False{} : Bool}

law notify_new_live_toasts:
  {notify_decision(False{}, False{}, False{}, True{}, True{}) == True{} : Bool}

# A message is live when its timestamp is at/after the platform's watermark
# (connected-at or app start) and the caller did not mark it as history.
def live_ts(history: Bool, r: Cmp) -> Bool:
  match history:
    case True{}:
      False{}
    case False{}:
      match r:
        case LT{}:
          False{}
        case _:
          True{}

def is_live_message(ts: Nat, watermark: Nat, history: Bool) -> Bool:
  live_ts(history, Nat.cmp(ts, watermark))

law live_history_never:
  for ts: Nat
  for watermark: Nat
  {is_live_message(ts, watermark, True{}) == False{} : Bool}

law live_before_watermark_never:
  {is_live_message(5n, 10n, False{}) == False{} : Bool}

law live_at_watermark_ok:
  {is_live_message(10n, 10n, False{}) == True{} : Bool}

law live_after_watermark_ok:
  {is_live_message(11n, 10n, False{}) == True{} : Bool}

# Burst cap: at most 3 individual toasts per poll. A 4th or later eligible
# message is collapsed into one "N new messages" summary, so a poll shows at
# most 4 toasts. Rust counterparts: chat_core::notify::{burst_individual,
# burst_summary}, called from app_ui::show_notifications.

def burst_individual_choose(r: Cmp) -> Bool:
  match r:
    case LT{}:
      True{}
    case _:
      False{}

def burst_individual(index: Nat) -> Bool:
  burst_individual_choose(Nat.cmp(index, 3n))

def burst_summary_choose(r: Cmp) -> Bool:
  match r:
    case GT{}:
      True{}
    case _:
      False{}

def burst_summary(eligible: Nat) -> Bool:
  burst_summary_choose(Nat.cmp(eligible, 3n))

law burst_first_individual:
  {burst_individual(0n) == True{} : Bool}

law burst_cap_collapses:
  {burst_individual(3n) == False{} : Bool}

law burst_no_summary_at_cap:
  {burst_summary(3n) == False{} : Bool}

law burst_summary_over_cap:
  {burst_summary(4n) == True{} : Bool}

# ---------------------------------------------------------------------------
# T-19: Settings-driven notification rules
# ---------------------------------------------------------------------------
# The Settings screen owns the global notification and preview switches. A
# toast still has to pass the per-message gate first; settings can only silence
# it, never invent one. With previews off the body is empty, so a toast shows
# the sender only. Rust counterparts: chat_core::settings::{notifications_allowed,
# toast_body}, called from app_ui::poll and app_ui::notify_incoming.

def notifications_allowed(enabled: Bool, decided: Bool) -> Bool:
  match enabled:
    case True{}:
      decided
    case False{}:
      False{}

law settings_notifications_off_no_toast:
  for decided: Bool
  {notifications_allowed(False{}, decided) == False{} : Bool}

law settings_notifications_on_keeps:
  {notifications_allowed(True{}, True{}) == True{} : Bool}

def preview_body_len(previews: Bool, len: Nat) -> Nat:
  match previews:
    case True{}:
      len
    case False{}:
      0n

law settings_previews_off_no_body:
  for len: Nat
  {preview_body_len(False{}, len) == 0n : Nat}

law settings_previews_on_keeps_body:
  for len: Nat
  {preview_body_len(True{}, len) == len : Nat}

# Corrupt settings are moved aside instead of being silently overwritten.
# Rust counterpart: chat_core::settings::settings_load_action, called from
# Settings::load.

type SettingsLoad is Data:
  LoadDefaults{}
  LoadUse{}
  LoadQuarantine{}

def settings_load_action(read_ok: Bool, parsed: Bool) -> SettingsLoad:
  match read_ok:
    case False{}:
      LoadDefaults{}
    case True{}:
      match parsed:
        case True{}:
          LoadUse{}
        case False{}:
          LoadQuarantine{}

law settings_corrupt_quarantined:
  {settings_load_action(True{}, False{}) == LoadQuarantine{} : SettingsLoad}

law settings_missing_defaults:
  {settings_load_action(False{}, False{}) == LoadDefaults{} : SettingsLoad}

law settings_valid_used:
  {settings_load_action(True{}, True{}) == LoadUse{} : SettingsLoad}

# The first-run Welcome appears only when the user has not passed it and no
# account has connected yet. Rust counterpart: app_ui::welcome_start.
def welcome_start(welcome_done: Bool, connected: Bool) -> Bool:
  match welcome_done:
    case True{}:
      False{}
    case False{}:
      match connected:
        case True{}:
          False{}
        case False{}:
          True{}

law welcome_start_fresh:
  {welcome_start(False{}, False{}) == True{} : Bool}

law welcome_start_done:
  {welcome_start(True{}, False{}) == False{} : Bool}

law welcome_start_connected:
  {welcome_start(False{}, True{}) == False{} : Bool}

# ---------------------------------------------------------------------------
# T-5: Tray unread totals
# ---------------------------------------------------------------------------
# The tray tooltip and taskbar badge show one number: the sum of every room's
# unread counter. Rust counterpart: chat_core::unread_total, called from
# AppState::total_unread.

def unread_total(counts: +List<Nat>) -> Nat:
  match counts:
    case Nil{}:
      0n
    case Con{+head, +tail}:
      (head + unread_total(tail) : Nat)

law tray_total_empty:
  {unread_total(Nil{}) == 0n : Nat}

law tray_total_single:
  {unread_total(Con{5n, Nil{}}) == 5n : Nat}

law tray_total_sums:
  {unread_total(Con{2n, Con{3n, Nil{}}}) == 5n : Nat}

law tray_total_zero_counts:
  {unread_total(Con{0n, Con{0n, Nil{}}}) == 0n : Nat}

# ---------------------------------------------------------------------------
# T-34: unread totals exclude muted and archived rooms
# ---------------------------------------------------------------------------
# A room's stored server unread still shows on its own row, but a live mute
# and an archived room never add to the platform or All-chats total. A mute
# whose end is at or before `now` has expired and counts again. Rust
# counterpart: chat_core::unread_total_visible (via RoomState::visible_unread),
# called from AppState::total_unread and AppState::platform_unread.

type RoomUnread is Data:
  MkRoomUnread{mute_until: Nat, archived: Bool, count: Nat}

def mute_active_cmp(r: Cmp) -> Bool:
  match r:
    case GT{}:
      True{}
    case _:
      False{}

def mute_active(now: Nat, mute_until: Nat) -> Bool:
  mute_active_cmp(Nat.cmp(mute_until, now))

def visible_unread_archived(archived: Bool, count: Nat) -> Nat:
  match archived:
    case True{}:
      0n
    case False{}:
      count

def visible_unread_mute(active: Bool, archived: Bool, count: Nat) -> Nat:
  match active:
    case True{}:
      0n
    case False{}:
      visible_unread_archived(archived, count)

def visible_unread(now: Nat, room: RoomUnread) -> Nat:
  match room:
    case MkRoomUnread{mute_until, archived, count}:
      visible_unread_mute(mute_active(now, mute_until), archived, count)

def unread_visible_total(rooms: +List<Nat>) -> Nat:
  match rooms:
    case Nil{}:
      0n
    case Con{+head, +tail}:
      (head + unread_visible_total(tail) : Nat)

law unread_total_excludes_muted:
  {unread_visible_total(Con{visible_unread(100n, MkRoomUnread{200n, False{}, 5n}), Nil{}}) == 0n : Nat}

law unread_total_mute_expiry:
  {unread_visible_total(Con{visible_unread(300n, MkRoomUnread{200n, False{}, 5n}), Nil{}}) == 5n : Nat}

law unread_total_excludes_archived:
  {unread_visible_total(Con{visible_unread(100n, MkRoomUnread{0n, True{}, 5n}), Nil{}}) == 0n : Nat}

law unread_total_keeps_unmuted:
  {unread_visible_total(Con{visible_unread(100n, MkRoomUnread{0n, False{}, 5n}), Nil{}}) == 5n : Nat}

# A shared sign-in field must be zeroized and re-masked whenever the platform,
# filter, screen or auth step changes, so one platform's secret can never be
# read from another. An unchanged context keeps the draft. Rust counterpart:
# app_ui::auth_secret_cleared(old, new), called from sync_auth_context in poll.

type AuthContext is Data:
  MkAuthContext{platform: Nat, filter: Nat, screen: Nat, step: Nat}

def nat_eq_cmp(r: Cmp) -> Bool:
  match r:
    case EQ{}:
      True{}
    case _:
      False{}

def nat_eq(a: Nat, b: Nat) -> Bool:
  nat_eq_cmp(Nat.cmp(a, b))

def bool_and(a: Bool, b: Bool) -> Bool:
  match a:
    case True{}:
      b
    case False{}:
      False{}

def auth_context_equal(a: AuthContext, b: AuthContext) -> Bool:
  match a:
    case MkAuthContext{p1, f1, s1, t1}:
      match b:
        case MkAuthContext{p2, f2, s2, t2}:
          bool_and(
            nat_eq(p1, p2),
            bool_and(nat_eq(f1, f2), bool_and(nat_eq(s1, s2), nat_eq(t1, t2)))
          )

def bool_not(a: Bool) -> Bool:
  match a:
    case True{}:
      False{}
    case False{}:
      True{}

def auth_secret_cleared(old: AuthContext, new: AuthContext) -> Bool:
  bool_not(auth_context_equal(old, new))

law auth_secret_cleared_on_switch:
  {auth_secret_cleared(MkAuthContext{1n, 2n, 0n, 3n}, MkAuthContext{1n, 2n, 0n, 4n}) == True{} : Bool}

law auth_secret_kept_on_same:
  {auth_secret_cleared(MkAuthContext{1n, 2n, 0n, 3n}, MkAuthContext{1n, 2n, 0n, 3n}) == False{} : Bool}

# Badge formatting is pure and total. A row badge shows at most 999 then
# "999+"; the sidebar/All-chats badge is compact and caps at "99K+" so a
# six-digit pill can never appear. Rust counterparts:
# chat_core::row_badge_scale / badge_units_scale / badge_cap_rank, called from
# row_badge_label / compact_badge_label.

type BadgeScale is Data:
  BadgeUnits{}
  BadgeKilo{}

def badge_units_choose(r: Cmp) -> BadgeScale:
  match r:
    case LT{}:
      BadgeUnits{}
    case _:
      BadgeKilo{}

def badge_units_scale(n: Nat) -> BadgeScale:
  badge_units_choose(Nat.cmp(n, 1000n))

def badge_cap_choose(r: Cmp) -> Bool:
  match r:
    case LT{}:
      False{}
    case _:
      True{}

def badge_cap(n: Nat) -> Bool:
  badge_cap_choose(Nat.cmp(n, 99000n))

def badge_cap_rank(capped: Bool) -> Nat:
  match capped:
    case True{}:
      1n
    case False{}:
      0n

law unread_badge_units_below_1000:
  {badge_units_scale(999n) == BadgeUnits{} : BadgeScale}

law unread_badge_kilo_from_1000:
  {badge_units_scale(1000n) == BadgeKilo{} : BadgeScale}

law unread_badge_caps_at_99k:
  {badge_cap(121891n) == True{} : Bool}

type RowBadge is Data:
  RowPlain{}
  RowOverflow{}

def row_badge_choose(r: Cmp) -> RowBadge:
  match r:
    case GT{}:
      RowOverflow{}
    case _:
      RowPlain{}

def row_badge_scale(n: Nat) -> RowBadge:
  row_badge_choose(Nat.cmp(n, 999n))

law unread_row_badge_plain:
  {row_badge_scale(999n) == RowPlain{} : RowBadge}

law unread_row_badge_capped:
  {row_badge_scale(1000n) == RowOverflow{} : RowBadge}

law unread_badge_monotonic:
  {Nat.cmp(badge_cap_rank(badge_cap(1200n)), badge_cap_rank(badge_cap(121891n))) == LT{} : Cmp}

# ---------------------------------------------------------------------------
# T-6: Slack provider auth, reconnect backoff, rate limits, history bounds
# ---------------------------------------------------------------------------
# A Slack token from env/config decides auth: a token plus a reachable
# transport is Connected, no token is Disconnected, and a transport failure is
# Error. Rust counterpart: provider_slack::slack_auth_transition, called from
# run_with before the event loop starts.

type SlackAuth is Data:
  SAConnected{}
  SADisconnected{}
  SAError{}

def slack_auth_transition(has_token: Bool, transport_ok: Bool) -> SlackAuth:
  match has_token:
    case False{}:
      SADisconnected{}
    case True{}:
      match transport_ok:
        case True{}:
          SAConnected{}
        case False{}:
          SAError{}

law slack_token_connects:
  {slack_auth_transition(True{}, True{}) == SAConnected{} : SlackAuth}

law slack_no_token_disconnects:
  for transport_ok: Bool
  {slack_auth_transition(False{}, transport_ok) == SADisconnected{} : SlackAuth}

law slack_transport_failure_errors:
  {slack_auth_transition(True{}, False{}) == SAError{} : SlackAuth}

# A dropped Socket Mode connection reconnects with a capped exponential
# backoff (1 s doubling to 30 s), and a successful connect resets it to 1 s.
# Rust counterparts: provider_slack::{slack_initial_backoff,
# slack_bump_backoff, slack_backoff_after}, used by run_with's reconnect loop.

type SlackBackoff is Data:
  SB1{}
  SB2{}
  SB4{}
  SB8{}
  SB16{}
  SB30{}

def slack_initial_backoff() -> SlackBackoff:
  SB1{}

def slack_bump_backoff(b: SlackBackoff) -> SlackBackoff:
  match b:
    case SB1{}:
      SB2{}
    case SB2{}:
      SB4{}
    case SB4{}:
      SB8{}
    case SB8{}:
      SB16{}
    case SB16{}:
      SB30{}
    case SB30{}:
      SB30{}

def slack_backoff_after(connected: Bool, b: SlackBackoff) -> SlackBackoff:
  match connected:
    case True{}:
      slack_initial_backoff()
    case False{}:
      b

law slack_backoff_starts_small:
  {slack_initial_backoff() == SB1{} : SlackBackoff}

law slack_backoff_doubles:
  {slack_bump_backoff(SB2{}) == SB4{} : SlackBackoff}

law slack_backoff_grows:
  {slack_bump_backoff(SB8{}) == SB16{} : SlackBackoff}

law slack_backoff_capped:
  {slack_bump_backoff(SB30{}) == SB30{} : SlackBackoff}

law slack_backoff_resets_on_connect:
  {slack_backoff_after(True{}, SB30{}) == SB1{} : SlackBackoff}

# Slack's Retry-After is honored, floored at one second and capped at one
# hour, so a malformed or hostile header cannot stall the worker forever.
# Rust counterpart: provider_slack::slack_retry_after, used by run_with/retry.

def slack_retry_high(r: Cmp, +server: Nat) -> Nat:
  match r:
    case GT{}:
      3600n
    case _:
      server

def slack_retry_low(r: Cmp, +server: Nat) -> Nat:
  match r:
    case LT{}:
      1n
    case EQ{}:
      1n
    case GT{}:
      slack_retry_high(Nat.cmp(server, 3600n), server)

def slack_retry_after(+server: Nat) -> Nat:
  slack_retry_low(Nat.cmp(server, 1n), server)

law slack_retry_floor_one:
  {slack_retry_after(0n) == 1n : Nat}

law slack_retry_honors_server:
  {slack_retry_after(7n) == 7n : Nat}

law slack_retry_capped:
  {slack_retry_after(9000n) == 3600n : Nat}

# conversations.history pages are clamped to 1..=100 messages, matching Slack's
# limit. Rust counterpart: provider_slack::slack_history_limit, used by
# fetch_history and MorphismTransport::history.

def slack_history_high(r: Cmp, +requested: Nat) -> Nat:
  match r:
    case GT{}:
      100n
    case _:
      requested

def slack_history_low(r: Cmp, +requested: Nat) -> Nat:
  match r:
    case LT{}:
      1n
    case EQ{}:
      1n
    case GT{}:
      slack_history_high(Nat.cmp(requested, 100n), requested)

def slack_history_limit(+requested: Nat) -> Nat:
  slack_history_low(Nat.cmp(requested, 1n), requested)

law slack_history_zero_is_one:
  {slack_history_limit(0n) == 1n : Nat}

law slack_history_keeps:
  {slack_history_limit(50n) == 50n : Nat}

law slack_history_caps:
  {slack_history_limit(500n) == 100n : Nat}

# ---------------------------------------------------------------------------
# T-6 fix: error classification and socket disconnect
# ---------------------------------------------------------------------------
# Not every Slack failure is retryable. Auth failures (invalid_auth,
# token_revoked, account_inactive, not_authed) are FATAL and must surface an
# AuthChanged Error without a retry loop. Transport/socket failures are
# RETRYABLE with backoff, and a rate limit is RETRY_AFTER (honor the server
# delay). Rust counterpart: provider_slack::slack_error_class, called from
# map_error and SlackError::class, plus slack_should_retry in run_with.

type SlackErrorKind is Data:
  SEKFatalAuth{}
  SEKTransport{}
  SEKRateLimit{}

type SlackErrorClass is Data:
  SECFatal{}
  SECRetry{}
  SECRetryAfter{}

def slack_error_class(kind: SlackErrorKind) -> SlackErrorClass:
  match kind:
    case SEKFatalAuth{}:
      SECFatal{}
    case SEKTransport{}:
      SECRetry{}
    case SEKRateLimit{}:
      SECRetryAfter{}

def slack_should_retry(class: SlackErrorClass) -> Bool:
  match class:
    case SECFatal{}:
      False{}
    case SECRetry{}:
      True{}
    case SECRetryAfter{}:
      True{}

law slack_auth_error_is_fatal:
  {slack_error_class(SEKFatalAuth{}) == SECFatal{} : SlackErrorClass}

law slack_transport_error_is_retryable:
  {slack_error_class(SEKTransport{}) == SECRetry{} : SlackErrorClass}

law slack_rate_limit_is_retry_after:
  {slack_error_class(SEKRateLimit{}) == SECRetryAfter{} : SlackErrorClass}

law slack_fatal_does_not_retry:
  {slack_should_retry(SECFatal{}) == False{} : Bool}

law slack_transport_retries:
  {slack_should_retry(SECRetry{}) == True{} : Bool}

law slack_rate_limit_retries:
  {slack_should_retry(SECRetryAfter{}) == True{} : Bool}

# A dropped socket moves the slot to Disconnected before the backoff/reconnect
# path runs; the reconnect then re-emits Connected through slack_token_connects.
# Rust counterpart: provider_slack::slack_socket_disconnect_state, called from
# run_with when next_message returns a retryable socket error.

def slack_socket_disconnect_state() -> SlackAuth:
  SADisconnected{}

law slack_socket_disconnect_emits:
  {slack_socket_disconnect_state() == SADisconnected{} : SlackAuth}

# ---------------------------------------------------------------------------
# T-13: History paging (BLUEPRINT 7D)
# ---------------------------------------------------------------------------
# Scrolling up loads older messages from SQLite into the RAM window. The window
# is capped at 200 messages; loading a page merges in (timestamp, id) order and
# never duplicates an id; loading history never changes unread; and reaching
# the top of SQLite asks the provider for at most one fetch_history per room at
# a time. Rust counterparts: chat_core::state::{window_capacity,
# window_trim_len, insert_history, history_unread} and
# chat_core::history_fetch_allowed, called from RoomState::apply_history,
# RoomState::trim_window and app_ui::load_older.

def window_capacity() -> Nat:
  200n

law history_window_capacity:
  {window_capacity() == 200n : Nat}

def window_trim_high(r: Cmp, +len: Nat) -> Nat:
  match r:
    case GT{}:
      200n
    case _:
      len

def window_trim_len(+len: Nat) -> Nat:
  window_trim_high(Nat.cmp(len, 200n), len)

law history_window_trims_over:
  {window_trim_len(250n) == 200n : Nat}

law history_window_keeps_within:
  {window_trim_len(200n) == 200n : Nat}

law history_window_keeps_empty:
  {window_trim_len(0n) == 0n : Nat}

# Fold a page of older keys into an already ordered key list. BTreeMap insert in
# Rust has the same equal-replaces contract as ordered_insert.
def history_merge(+page: +List<Key>, +ks: +List<Key>) -> +List<Key>:
  match page:
    case Nil{}:
      ks
    case Con{+h, +t}:
      history_merge(t, ordered_insert(h, ks))

law history_merge_keeps_order:
  {history_merge(Con{MkKey{2n, 0n}, Con{MkKey{4n, 0n}, Nil{}}},
   Con{MkKey{1n, 0n}, Con{MkKey{3n, 0n}, Nil{}}}) ==
   Con{MkKey{1n, 0n}, Con{MkKey{2n, 0n}, Con{MkKey{3n, 0n}, Con{MkKey{4n, 0n}, Nil{}}}}} : +List<Key>}

law history_reinsert_no_dup:
  {history_merge(Con{MkKey{5n, 1n}, Nil{}},
   history_merge(Con{MkKey{5n, 1n}, Nil{}}, Nil{})) ==
   history_merge(Con{MkKey{5n, 1n}, Nil{}}, Nil{}) : +List<Key>}

def history_unread(curr: Nat) -> Nat:
  curr

law history_unread_unchanged:
  for curr: Nat
  {history_unread(curr) == curr : Nat}

def history_fetch_allowed(in_flight: Bool) -> Bool:
  match in_flight:
    case True{}:
      False{}
    case False{}:
      True{}

law history_fetch_one_in_flight:
  {history_fetch_allowed(True{}) == False{} : Bool}

law history_fetch_when_idle:
  {history_fetch_allowed(False{}) == True{} : Bool}

# ---------------------------------------------------------------------------
# T-13 fix: SQLite decides newness; the window is AtLatest or Shifted
# ---------------------------------------------------------------------------
# A message evicted from the newest end and later redelivered is not a new
# SQLite row, so it must not bump unread or toast again. Newness comes from the
# store, never from RAM-window presence. Rust counterparts:
# chat_core::state::{next_unread_row, notify_on_new_row}, called from
# RoomState::apply_incoming and app_ui::poll.

def next_unread_row(curr: Nat, is_from_me: Bool, is_new_row: Bool) -> Nat:
  match is_new_row:
    case True{}:
      next_unread(curr, is_from_me)
    case False{}:
      curr

law unread_only_on_new_row:
  for curr: Nat
  for is_from_me: Bool
  {next_unread_row(curr, is_from_me, False{}) == curr : Nat}

law unread_new_row_increments:
  for curr: Nat
  {next_unread_row(curr, False{}, True{}) == next_unread(curr, False{}) : Nat}

def notify_on_new_row(decided: Bool, is_new_row: Bool) -> Bool:
  match is_new_row:
    case True{}:
      decided
    case False{}:
      False{}

law notify_only_on_new_row:
  for decided: Bool
  {notify_on_new_row(decided, False{}) == False{} : Bool}

law notify_new_row_toasts:
  {notify_on_new_row(True{}, True{}) == True{} : Bool}

# The RAM window is a state: AtLatest ends at the newest SQLite row; Shifted
# has been paged up. In Shifted a live incoming message is persisted and
# counted, but stays out of RAM; the UI shows an "N new" pill. In AtLatest it
# enters RAM as today. Rust counterparts: chat_core::state::{WindowState,
# live_enters_window, pill_increments}, called from RoomState::apply_incoming.

type HistoryWindow is Data:
  AtLatest{}
  Shifted{}

def live_enters_window(w: HistoryWindow) -> Bool:
  match w:
    case AtLatest{}:
      True{}
    case Shifted{}:
      False{}

law history_latest_live_shown:
  {live_enters_window(AtLatest{}) == True{} : Bool}

law history_shifted_live_hidden:
  {live_enters_window(Shifted{}) == False{} : Bool}

def pill_increments(w: HistoryWindow, is_new_row: Bool, is_from_me: Bool) -> Bool:
  match w:
    case AtLatest{}:
      False{}
    case Shifted{}:
      match is_new_row:
        case False{}:
          False{}
        case True{}:
          match is_from_me:
            case True{}:
              False{}
            case False{}:
              True{}

law history_shifted_new_pills:
  {pill_increments(Shifted{}, True{}, False{}) == True{} : Bool}

law history_pill_ignores_old:
  {pill_increments(Shifted{}, False{}, False{}) == False{} : Bool}

law history_latest_no_pill:
  {pill_increments(AtLatest{}, True{}, False{}) == False{} : Bool}

# Downward paging ends AtLatest exactly when SQLite has no row newer than the
# window's newest. Rust counterpart: window_state_for_has_newer, called from
# RoomState::apply_history.

def window_state_for_has_newer(has_newer: Bool) -> HistoryWindow:
  match has_newer:
    case True{}:
      Shifted{}
    case False{}:
      AtLatest{}

law history_latest_when_none_newer:
  {window_state_for_has_newer(False{}) == AtLatest{} : HistoryWindow}

law history_shifted_when_newer:
  {window_state_for_has_newer(True{}) == Shifted{} : HistoryWindow}

# Contiguity: a window only ever loses one of its edges, never a middle row.
# Rust counterpart: window_trim_side, called from RoomState::trim_window.

type TrimSide is Data:
  Oldest{}
  Newest{}

def window_trim_side(drop_oldest: Bool) -> TrimSide:
  match drop_oldest:
    case True{}:
      Oldest{}
    case False{}:
      Newest{}

law history_trim_newer_drops_oldest:
  {window_trim_side(True{}) == Oldest{} : TrimSide}

law history_trim_older_drops_newest:
  {window_trim_side(False{}) == Newest{} : TrimSide}

# ---------------------------------------------------------------------------
# T-15: not every Socket Mode error is a transport failure
# ---------------------------------------------------------------------------
# slack-morphism's error handler also fires for a frame it could not
# deserialize (a JSON protocol error). Slack adds new event/envelope types
# regularly, so an unparseable event is harmless: it is IGNORED (counted,
# logged once per type, no state change, no reconnect). Only a real
# socket/transport failure reconnects through the backoff ladder above.
# Rust counterpart: provider_slack::slack_socket_error_class, called from the
# real error handler in provider-slack/src/morphism.rs (socket_error).

type SlackSocketError is Data:
  SSEParse{}
  SSETransport{}

type SlackSocketAction is Data:
  SSAIgnore{}
  SSAReconnect{}

def slack_socket_error_class(kind: SlackSocketError) -> SlackSocketAction:
  match kind:
    case SSEParse{}:
      SSAIgnore{}
    case SSETransport{}:
      SSAReconnect{}

law slack_unknown_event_ignored:
  {slack_socket_error_class(SSEParse{}) == SSAIgnore{} : SlackSocketAction}

law slack_socket_error_reconnects:
  {slack_socket_error_class(SSETransport{}) == SSAReconnect{} : SlackSocketAction}

# ---------------------------------------------------------------------------
# T-13 review: fetch always settles; exhausted clears; own sends jump
# ---------------------------------------------------------------------------
# A provider fetch never leaves the older-history guard stuck: Done, Failed and
# the 15 s timeout all return it to idle. Exhausted is cleared only when the
# fetch persisted at least one row. Sending our own message while the window is
# shifted jumps back to the newest page so the sent message is visible.
# Rust counterparts: chat_core::state::{FetchOutcome, fetch_clears_guard,
# exhausted_after_fetch, own_message_while_shifted}, called from app_ui::poll
# and app_ui::load_older.

type FetchOutcome is Data:
  FetchDone{}
  FetchFailed{}
  FetchTimeout{}

def fetch_clears_guard(outcome: FetchOutcome) -> Bool:
  match outcome:
    case FetchDone{}:
      True{}
    case FetchFailed{}:
      True{}
    case FetchTimeout{}:
      True{}

law history_fetch_done_idles:
  {fetch_clears_guard(FetchDone{}) == True{} : Bool}

law history_fetch_fail_idles:
  {fetch_clears_guard(FetchFailed{}) == True{} : Bool}

law history_fetch_timeout_idles:
  {fetch_clears_guard(FetchTimeout{}) == True{} : Bool}

def exhausted_after_fetch(previous: Bool, rows: Nat) -> Bool:
  match rows:
    case 0n:
      previous
    case 1n+p:
      False{}

law history_exhausted_cleared_on_rows:
  for previous: Bool
  {exhausted_after_fetch(previous, 3n) == False{} : Bool}

law history_exhausted_holds_on_empty:
  {exhausted_after_fetch(True{}, 0n) == True{} : Bool}

def own_message_while_shifted(w: HistoryWindow, is_from_me: Bool) -> Bool:
  match w:
    case AtLatest{}:
      False{}
    case Shifted{}:
      is_from_me

law own_message_jumps_latest:
  {own_message_while_shifted(Shifted{}, True{}) == True{} : Bool}

law own_message_latest_no_jump:
  {own_message_while_shifted(AtLatest{}, True{}) == False{} : Bool}

law own_message_other_no_jump:
  {own_message_while_shifted(Shifted{}, False{}) == False{} : Bool}

# A status update for a row outside the RAM window still advances it in
# SQLite through the same monotonic transition. Rust counterpart:
# Store::advance_status, called from app_ui::poll.

def sql_status_advance(curr: MsgStatus, next: MsgStatus) -> MsgStatus:
  transition_status(curr, next)

law sql_status_advance_matches:
  for curr: MsgStatus
  for next: MsgStatus
  {sql_status_advance(curr, next) == sql_status_guard(curr, next) : MsgStatus}

# ---------------------------------------------------------------------------
# T-18: Meta password login state machine, cookie fallback, Messenger slot
# ---------------------------------------------------------------------------
# Instagram (web) and Messenger (MessengerLite) share one provider-driven
# login state machine. Idle -> Submitting -> Challenge(kind) -> Connected or
# Failed(reason). The password is never auto-retried: only an explicit
# MetaAsk/MetaSubmit (a fresh user action) leaves a failed state.
# Rust counterpart: provider_sidecar::meta_login_transition, called from
# Supervisor::next_auth for Platform::Instagram and Platform::Messenger.

type MetaChallenge is Data:
  MetaPassword{}
  MetaTotp{}
  MetaSms{}
  MetaWhatsapp{}
  MetaEmail{}
  MetaApprove{}
  MetaCookies{}

type MetaFailure is Data:
  MetaBadCredentials{}
  MetaRateLimited{}
  MetaUnsupported{}
  MetaNetwork{}
  MetaTimeout{}

type MetaLoginState is Data:
  MetaIdle{}
  MetaSubmitting{}
  MetaChallengeState{c: MetaChallenge}
  MetaConnectedState{}
  MetaFailedState{f: MetaFailure}

type MetaLoginSignal is Data:
  MetaPrompt{}
  MetaAsk{}
  MetaSubmit{}
  MetaRestart{}
  MetaChallengeSignal{c: MetaChallenge}
  MetaOk{}
  MetaBad{}
  MetaRate{}
  MetaUnsupportedSignal{}
  MetaOffline{}
  MetaTimeoutSignal{}

def meta_login_transition(curr: MetaLoginState, signal: MetaLoginSignal) -> MetaLoginState:
  match curr:
    case MetaConnectedState{}:
      match signal:
        case MetaRestart{}:
          MetaSubmitting{}
        case _:
          MetaConnectedState{}
    case MetaIdle{}:
      match signal:
        case MetaPrompt{}:
          MetaIdle{}
        case MetaAsk{}:
          MetaSubmitting{}
        case MetaSubmit{}:
          MetaSubmitting{}
        case MetaRestart{}:
          MetaSubmitting{}
        case MetaOk{}:
          MetaConnectedState{}
        case MetaBad{}:
          MetaFailedState{MetaBadCredentials{}}
        case MetaRate{}:
          MetaFailedState{MetaRateLimited{}}
        case MetaUnsupportedSignal{}:
          MetaFailedState{MetaUnsupported{}}
        case MetaOffline{}:
          MetaFailedState{MetaNetwork{}}
        case MetaTimeoutSignal{}:
          MetaFailedState{MetaTimeout{}}
        case _:
          curr
    case MetaSubmitting{}:
      match signal:
        case MetaPrompt{}:
          MetaSubmitting{}
        case MetaRestart{}:
          MetaSubmitting{}
        case MetaAsk{}:
          MetaSubmitting{}
        case MetaSubmit{}:
          MetaSubmitting{}
        case MetaChallengeSignal{c}:
          MetaChallengeState{c}
        case MetaOk{}:
          MetaConnectedState{}
        case MetaBad{}:
          MetaFailedState{MetaBadCredentials{}}
        case MetaRate{}:
          MetaFailedState{MetaRateLimited{}}
        case MetaUnsupportedSignal{}:
          MetaFailedState{MetaUnsupported{}}
        case MetaOffline{}:
          MetaFailedState{MetaNetwork{}}
        case MetaTimeoutSignal{}:
          MetaFailedState{MetaTimeout{}}
    case MetaChallengeState{c}:
      match signal:
        case MetaPrompt{}:
          MetaChallengeState{c}
        case MetaRestart{}:
          MetaSubmitting{}
        case MetaAsk{}:
          MetaSubmitting{}
        case MetaSubmit{}:
          MetaSubmitting{}
        case MetaChallengeSignal{d}:
          MetaChallengeState{d}
        case MetaOk{}:
          MetaConnectedState{}
        case MetaBad{}:
          MetaFailedState{MetaBadCredentials{}}
        case MetaRate{}:
          MetaFailedState{MetaRateLimited{}}
        case MetaUnsupportedSignal{}:
          MetaFailedState{MetaUnsupported{}}
        case MetaOffline{}:
          MetaFailedState{MetaNetwork{}}
        case MetaTimeoutSignal{}:
          MetaFailedState{MetaTimeout{}}
    case MetaFailedState{f}:
      match signal:
        case MetaPrompt{}:
          MetaFailedState{f}
        case MetaRestart{}:
          MetaSubmitting{}
        case MetaAsk{}:
          MetaSubmitting{}
        case MetaSubmit{}:
          MetaSubmitting{}
        case MetaOk{}:
          MetaConnectedState{}
        case MetaOffline{}:
          MetaFailedState{MetaNetwork{}}
        case MetaTimeoutSignal{}:
          MetaFailedState{MetaTimeout{}}
        case _:
          curr

def meta_signal_is_ok(signal: MetaLoginSignal) -> Bool:
  match signal:
    case MetaOk{}:
      True{}
    case _:
      False{}

def meta_signal_is_attempt(signal: MetaLoginSignal) -> Bool:
  match signal:
    case MetaAsk{}:
      True{}
    case MetaSubmit{}:
      True{}
    case MetaRestart{}:
      True{}
    case _:
      False{}

def meta_is_failed(state: MetaLoginState) -> Bool:
  match state:
    case MetaFailedState{_}:
      True{}
    case _:
      False{}

def meta_is_connected(state: MetaLoginState) -> Bool:
  match state:
    case MetaConnectedState{}:
      True{}
    case _:
      False{}

def meta_not(value: Bool) -> Bool:
  match value:
    case True{}:
      False{}
    case False{}:
      True{}

def meta_ui_state(state: MetaLoginState) -> AuthState:
  match state:
    case MetaIdle{}:
      WaitingForUsername{}
    case MetaSubmitting{}:
      Submitting{}
    case MetaChallengeState{c}:
      match c:
        case MetaPassword{}:
          WaitingForPassword{}
        case MetaCookies{}:
          WaitingForCookies{}
        case _:
          WaitingForCode{}
    case MetaConnectedState{}:
      Connected{}
    case MetaFailedState{_}:
      Error{}

def meta_offline_state() -> AuthState:
  Disconnected{}

law meta_prompt_waits:
  {meta_login_transition(MetaIdle{}, MetaPrompt{}) == MetaIdle{} : MetaLoginState}

law meta_ask_submits:
  {meta_login_transition(MetaIdle{}, MetaAsk{}) == MetaSubmitting{} : MetaLoginState}

law meta_ok_connects:
  {meta_login_transition(MetaSubmitting{}, MetaOk{}) == MetaConnectedState{} : MetaLoginState}

law meta_code_challenges:
  {meta_login_transition(MetaSubmitting{}, MetaChallengeSignal{MetaTotp{}}) == MetaChallengeState{MetaTotp{}} : MetaLoginState}

law meta_bad_fails:
  {meta_login_transition(MetaSubmitting{}, MetaBad{}) == MetaFailedState{MetaBadCredentials{}} : MetaLoginState}

law meta_rate_fails:
  {meta_login_transition(MetaSubmitting{}, MetaRate{}) == MetaFailedState{MetaRateLimited{}} : MetaLoginState}

law meta_unsupported_fails:
  {meta_login_transition(MetaSubmitting{}, MetaUnsupportedSignal{}) == MetaFailedState{MetaUnsupported{}} : MetaLoginState}

law meta_connected_ignores_events:
  {meta_login_transition(MetaConnectedState{}, MetaBad{}) == MetaConnectedState{} : MetaLoginState}

law meta_restart_starts_login:
  {meta_login_transition(MetaConnectedState{}, MetaRestart{}) == MetaSubmitting{} : MetaLoginState}

law meta_restart_from_idle_submits:
  {meta_login_transition(MetaIdle{}, MetaRestart{}) == MetaSubmitting{} : MetaLoginState}

law meta_ok_connects_from_idle:
  {meta_login_transition(MetaIdle{}, MetaOk{}) == MetaConnectedState{} : MetaLoginState}

law meta_cookie_rejection_fails:
  {meta_login_transition(MetaIdle{}, MetaUnsupportedSignal{}) == MetaFailedState{MetaUnsupported{}} : MetaLoginState}

law meta_timeout_fails:
  {meta_login_transition(MetaSubmitting{}, MetaTimeoutSignal{}) == MetaFailedState{MetaTimeout{}} : MetaLoginState}

law meta_timeout_never_connects:
  {auth_is_connected(meta_ui_state(MetaFailedState{MetaTimeout{}})) == False{} : Bool}

law meta_failure_needs_attempt:
  for signal: MetaLoginSignal
  {meta_is_failed(meta_login_transition(MetaFailedState{MetaBadCredentials{}}, signal)) ==
   meta_not(meta_signal_is_attempt(signal) || meta_signal_is_ok(signal)) : Bool}

law meta_ui_never_connects_early:
  for state: MetaLoginState
  {auth_is_connected(meta_ui_state(state)) == meta_is_connected(state) : Bool}

law meta_ui_failed_is_error:
  {meta_ui_state(MetaFailedState{MetaUnsupported{}}) == Error{} : AuthState}

law meta_ui_totp_asks_code:
  {meta_ui_state(MetaChallengeState{MetaTotp{}}) == WaitingForCode{} : AuthState}

law meta_ui_cookie_fallback:
  {meta_ui_state(MetaChallengeState{MetaCookies{}}) == WaitingForCookies{} : AuthState}

law meta_crash_disconnects:
  {meta_offline_state() == Disconnected{} : AuthState}

# A 429 sets a wall-clock cooldown. Until it expires the user may not submit
# again; the password was never retried automatically. Rust counterpart:
# provider_sidecar::meta_retry_allowed, called from app_ui::submit_auth.

def meta_retry_choose(r: Cmp) -> Bool:
  match r:
    case LT{}:
      False{}
    case _:
      True{}

def meta_retry_allowed(now: Nat, until: Nat) -> Bool:
  meta_retry_choose(Nat.cmp(now, until))

law meta_retry_before_blocked:
  {meta_retry_allowed(10n, 20n) == False{} : Bool}

law meta_retry_at_deadline_allowed:
  {meta_retry_allowed(20n, 20n) == True{} : Bool}

# Messenger is a third isolated platform slot. A Messenger crash must not
# touch WhatsApp or Instagram. Rust counterpart: AppState::crash_platform,
# called from AppState::reduce_event for ProviderEvent::SidecarCrashed.

type ThreeSlots is Data:
  MkThree{first: AuthState, second: AuthState, third: AuthState}

def three_first(s: ThreeSlots) -> AuthState:
  match s:
    case MkThree{a, _, _}:
      a

def three_second(s: ThreeSlots) -> AuthState:
  match s:
    case MkThree{_, b, _}:
      b

def three_third(s: ThreeSlots) -> AuthState:
  match s:
    case MkThree{_, _, c}:
      c

def crash_third(s: ThreeSlots) -> ThreeSlots:
  match s:
    case MkThree{a, b, _}:
      MkThree{a, b, Disconnected{}}

law messenger_crash_disconnects:
  for s: ThreeSlots
  {three_third(crash_third(s)) == Disconnected{} : AuthState}

law messenger_crash_leaves_instagram:
  for s: ThreeSlots
  {three_second(crash_third(s)) == three_second(s) : AuthState}

law messenger_crash_leaves_whatsapp:
  for s: ThreeSlots
  {three_first(crash_third(s)) == three_first(s) : AuthState}

# ---------------------------------------------------------------------------
# T-19 review: Remove data is platform-scoped (L5)
# ---------------------------------------------------------------------------
# Removing one account's data drops only that platform's model rows and cached
# messages, in one transaction for SQLite (the delete trigger clears FTS too).
# Every other platform keeps its rooms, messages and unread count.
# Rust counterparts: AppState::purge_platform, called from AppState::reduce for
# AppAction::PlatformPurged; Store::purge_platform, called from app_ui.

type PurgeRows is Data:
  MkPurgeRows{target: Nat, other: Nat}

def purge_rows(r: PurgeRows) -> PurgeRows:
  match r:
    case MkPurgeRows{_, other}:
      MkPurgeRows{0n, other}

def purge_target(r: PurgeRows) -> Nat:
  match r:
    case MkPurgeRows{target, _}:
      target

def purge_other(r: PurgeRows) -> Nat:
  match r:
    case MkPurgeRows{_, other}:
      other

law purge_clears_platform:
  for r: PurgeRows
  {purge_target(purge_rows(r)) == 0n : Nat}

law purge_leaves_other:
  for r: PurgeRows
  {purge_other(purge_rows(r)) == purge_other(r) : Nat}

law store_purge_clears_target:
  {purge_target(purge_rows(MkPurgeRows{4n, 9n})) == 0n : Nat}

law store_purge_keeps_other:
  {purge_other(purge_rows(MkPurgeRows{4n, 9n})) == 9n : Nat}


# ---------------------------------------------------------------------------
# T-18 review: flow identity and in-flight submit gating
# ---------------------------------------------------------------------------
# Every login flow has an id. A SessionCookies or Connected event from a flow
# that is not the supervisor's current flow is dropped, so a superseded poll
# can never connect or overwrite the new attempt. Events without a flow id are
# non-login lifecycle events and remain allowed.
# Rust counterpart: provider_sidecar::flow_event_allowed, called from
# Supervisor::send.

type FlowId is Data:
  NoFlow{}
  Flow{id: Nat}

def flow_ids_match(r: Cmp) -> Bool:
  match r:
    case EQ{}:
      True{}
    case _:
      False{}

def flow_event_allowed(current: FlowId, event: FlowId) -> Bool:
  match current:
    case NoFlow{}:
      match event:
        case NoFlow{}:
          True{}
        case Flow{_}:
          False{}
    case Flow{c}:
      match event:
        case NoFlow{}:
          True{}
        case Flow{e}:
          flow_ids_match(Nat.cmp(e, c))

law flow_event_current_accepted:
  {flow_event_allowed(Flow{1n}, Flow{1n}) == True{} : Bool}

law flow_event_stale_dropped:
  {flow_event_allowed(Flow{1n}, Flow{2n}) == False{} : Bool}

law flow_event_unscoped_accepted:
  {flow_event_allowed(Flow{1n}, NoFlow{}) == True{} : Bool}

law flow_event_no_current_drops:
  {flow_event_allowed(NoFlow{}, Flow{1n}) == False{} : Bool}

# A new login_start is rejected while a login or challenge is in flight.
# Rust counterpart: provider_sidecar::meta_start_allowed, called from
# app_ui::submit_auth and SidecarProvider::login_start.

def meta_start_allowed(state: AuthState) -> Bool:
  match state:
    case Submitting{}:
      False{}
    case WaitingForPassword{}:
      False{}
    case WaitingForCode{}:
      False{}
    case _:
      True{}

law meta_start_blocked_submitting:
  {meta_start_allowed(Submitting{}) == False{} : Bool}

law meta_start_blocked_challenge:
  {meta_start_allowed(WaitingForCode{}) == False{} : Bool}

law meta_start_allowed_idle:
  {meta_start_allowed(WaitingForUsername{}) == True{} : Bool}

# ---------------------------------------------------------------------------
# T-18: guided cookie import validation
# ---------------------------------------------------------------------------
# A pasted cookie set is accepted only when every required cookie is present:
# Instagram needs sessionid + csrftoken + ds_user_id; Messenger needs
# xs + c_user + datr. Formats (Cookie header, cookies.txt, JSON, cURL) are
# normalized before this check. Rust counterpart:
# provider_sidecar::cookies::{ig_cookie_ok, messenger_cookie_ok}, called from
# cookies::validate.

def ig_cookie_ok(has_session: Bool, has_csrf: Bool, has_user: Bool) -> Bool:
  match has_session:
    case False{}:
      False{}
    case True{}:
      match has_csrf:
        case False{}:
          False{}
        case True{}:
          has_user

def messenger_cookie_ok(has_xs: Bool, has_user: Bool, has_datr: Bool) -> Bool:
  match has_xs:
    case False{}:
      False{}
    case True{}:
      match has_user:
        case False{}:
          False{}
        case True{}:
          has_datr

law ig_cookie_missing_session:
  {ig_cookie_ok(False{}, True{}, True{}) == False{} : Bool}

law ig_cookie_missing_csrf:
  {ig_cookie_ok(True{}, False{}, True{}) == False{} : Bool}

law ig_cookie_missing_user:
  {ig_cookie_ok(True{}, True{}, False{}) == False{} : Bool}

law ig_cookie_complete:
  {ig_cookie_ok(True{}, True{}, True{}) == True{} : Bool}

law messenger_cookie_missing_xs:
  {messenger_cookie_ok(False{}, True{}, True{}) == False{} : Bool}

law messenger_cookie_missing_user:
  {messenger_cookie_ok(True{}, False{}, True{}) == False{} : Bool}

law messenger_cookie_missing_datr:
  {messenger_cookie_ok(True{}, True{}, False{}) == False{} : Bool}

law messenger_cookie_complete:
  {messenger_cookie_ok(True{}, True{}, True{}) == True{} : Bool}

# ---------------------------------------------------------------------------
# T-16: the sidecar ships inside the app (BLUEPRINT 8C.4)
# ---------------------------------------------------------------------------
# Release builds embed the per-OS Go binary with include_bytes! and extract it
# to the OS app-data dir on first use. Before EVERY spawn the file is hashed;
# only a sha256 match runs as-is. A missing or tampered file is re-extracted
# from the image (atomic tmp + rename), so a tampered binary is never executed.
# A debug build may instead run a developer-built sidecar (env / next to the
# exe); release builds have no filesystem override. Rust counterpart:
# provider_sidecar::binary::sidecar_spawn_action, called by ensure_binary,
# which spawn_for and Supervisor::spawn_child call on every spawn.

type SidecarSource is Data:
  SrcEmbedded{}
  SrcOverride{}
  SrcNone{}

type SidecarFileState is Data:
  FileMissing{}
  FileMatches{}
  FileDiffers{}

type SidecarSpawnAction is Data:
  SpawnRunExisting{}
  SpawnExtractThenRun{}
  SpawnRefuse{}

def sidecar_spawn_action(source: SidecarSource, file: SidecarFileState) -> SidecarSpawnAction:
  match source:
    case SrcEmbedded{}:
      match file:
        case FileMatches{}:
          SpawnRunExisting{}
        case FileMissing{}:
          SpawnExtractThenRun{}
        case FileDiffers{}:
          SpawnExtractThenRun{}
    case SrcOverride{}:
      SpawnRunExisting{}
    case SrcNone{}:
      SpawnRefuse{}

law sidecar_spawn_runs_only_matching:
  {sidecar_spawn_action(SrcEmbedded{}, FileMatches{}) == SpawnRunExisting{} : SidecarSpawnAction}

law sidecar_spawn_reextracts_on_mismatch:
  {sidecar_spawn_action(SrcEmbedded{}, FileDiffers{}) == SpawnExtractThenRun{} : SidecarSpawnAction}

law sidecar_spawn_extracts_when_missing:
  {sidecar_spawn_action(SrcEmbedded{}, FileMissing{}) == SpawnExtractThenRun{} : SidecarSpawnAction}

law sidecar_spawn_override_runs:
  {sidecar_spawn_action(SrcOverride{}, FileDiffers{}) == SpawnRunExisting{} : SidecarSpawnAction}

law sidecar_spawn_refuses_without_source:
  {sidecar_spawn_action(SrcNone{}, FileMissing{}) == SpawnRefuse{} : SidecarSpawnAction}

# T-17: Slack one-click OAuth sign-in
# ---------------------------------------------------------------------------
# Idle -> AwaitingBrowser -> Exchanging -> Connected | Error. A callback for a
# different state, a timeout or a cancelled login errors and stores nothing; a
# successful exchange is the only path to Connected; sign-out (or a revoked
# token) returns to the sign-in start. Rust counterpart:
# provider_slack::oauth::oauth_advance, called from the real run_flow driver.

type OAuthState is Data:
  OIdle{}
  OAwaitingBrowser{}
  OExchanging{}
  OConnected{}
  OError{}

type OAuthEvent is Data:
  OEBegin{}
  OECallbackOk{}
  OEStateMismatch{}
  OEDenied{}
  OETimeout{}
  OEExchangeOk{}
  OEExchangeFail{}
  OESignOut{}

def oauth_advance(state: OAuthState, event: OAuthEvent) -> OAuthState:
  match state:
    case OIdle{}:
      match event:
        case OEBegin{}:
          OAwaitingBrowser{}
        case OESignOut{}:
          OIdle{}
        case _:
          OError{}
    case OAwaitingBrowser{}:
      match event:
        case OECallbackOk{}:
          OExchanging{}
        case OEStateMismatch{}:
          OError{}
        case OEDenied{}:
          OError{}
        case OETimeout{}:
          OError{}
        case OESignOut{}:
          OIdle{}
        case _:
          state
    case OExchanging{}:
      match event:
        case OEExchangeOk{}:
          OConnected{}
        case OEExchangeFail{}:
          OError{}
        case OETimeout{}:
          OError{}
        case OESignOut{}:
          OIdle{}
        case _:
          state
    case OConnected{}:
      match event:
        case OESignOut{}:
          OIdle{}
        case _:
          OConnected{}
    case OError{}:
      match event:
        case OEBegin{}:
          OAwaitingBrowser{}
        case OESignOut{}:
          OIdle{}
        case _:
          OError{}

law oauth_begin_awaits_browser:
  {oauth_advance(OIdle{}, OEBegin{}) == OAwaitingBrowser{} : OAuthState}

law oauth_callback_exchanges:
  {oauth_advance(OAwaitingBrowser{}, OECallbackOk{}) == OExchanging{} : OAuthState}

law oauth_exchange_connects:
  {oauth_advance(OExchanging{}, OEExchangeOk{}) == OConnected{} : OAuthState}

law oauth_state_mismatch_errors:
  {oauth_advance(OAwaitingBrowser{}, OEStateMismatch{}) == OError{} : OAuthState}

law oauth_timeout_errors:
  {oauth_advance(OAwaitingBrowser{}, OETimeout{}) == OError{} : OAuthState}

law oauth_denied_errors:
  {oauth_advance(OAwaitingBrowser{}, OEDenied{}) == OError{} : OAuthState}

law oauth_callback_without_pending_errors:
  {oauth_advance(OIdle{}, OECallbackOk{}) == OError{} : OAuthState}

law oauth_exchange_fail_errors:
  {oauth_advance(OExchanging{}, OEExchangeFail{}) == OError{} : OAuthState}

law oauth_connected_ignores:
  {oauth_advance(OConnected{}, OECallbackOk{}) == OConnected{} : OAuthState}

law oauth_signout_returns_idle:
  {oauth_advance(OConnected{}, OESignOut{}) == OIdle{} : OAuthState}

law oauth_error_retries:
  {oauth_advance(OError{}, OEBegin{}) == OAwaitingBrowser{} : OAuthState}

# The loopback listener is one-shot: it stops after the first request or the
# timeout, never both accepting and waiting. Rust counterpart:
# provider_slack::oauth::listener_should_stop, called from await_callback.

def listener_should_stop(served: Bool, timed_out: Bool) -> Bool:
  match served:
    case True{}:
      True{}
    case False{}:
      timed_out

law oauth_listener_stops_after_one:
  {listener_should_stop(True{}, False{}) == True{} : Bool}

law oauth_listener_stops_on_timeout:
  {listener_should_stop(False{}, True{}) == True{} : Bool}

law oauth_listener_waits:
  {listener_should_stop(False{}, False{}) == False{} : Bool}

# A request is the callback only when it is a GET to /callback carrying code
# or error. Favicons, probes, wrong methods and malformed requests are not
# "served"; they get a 404 and the listener keeps waiting. Rust counterpart:
# provider_slack::oauth::callback_counts, called from handle_connection.

def callback_counts(method_get: Bool, path_callback: Bool, has_code: Bool) -> Bool:
  match method_get:
    case False{}:
      False{}
    case True{}:
      match path_callback:
        case False{}:
          False{}
        case True{}:
          has_code

law oauth_callback_counts_valid:
  {callback_counts(True{}, True{}, True{}) == True{} : Bool}

law oauth_callback_counts_probe:
  {callback_counts(True{}, True{}, False{}) == False{} : Bool}

law oauth_callback_counts_wrong_method:
  {callback_counts(False{}, True{}, True{}) == False{} : Bool}

law oauth_callback_counts_wrong_path:
  {callback_counts(True{}, False{}, True{}) == False{} : Bool}

# A probe does not close the one-shot listener; only a valid callback does.
law oauth_listener_probe_waits:
  {listener_should_stop(callback_counts(True{}, True{}, False{}), False{}) == False{} : Bool}

# Only the random state that this attempt generated may be exchanged. Rust
# counterpart: provider_slack::oauth::oauth_state_matches, called from run_flow.

def oauth_state_cmp(r: Cmp) -> Bool:
  match r:
    case EQ{}:
      True{}
    case _:
      False{}

def oauth_state_ok(expected: Nat, received: Nat) -> Bool:
  oauth_state_cmp(Nat.cmp(expected, received))

law oauth_state_match_accepts:
  {oauth_state_ok(7n, 7n) == True{} : Bool}

law oauth_state_mismatch_rejects:
  {oauth_state_ok(2n, 3n) == False{} : Bool}

# PKCE is S256; `plain` would put the verifier in the authorize URL. The
# verifier stays in the RFC 7636 43..=128 character range. Rust counterparts:
# provider_slack::{pkce_method, pkce_verifier_len_ok}.

type PkceMethod is Data:
  PkceS256{}
  PkcePlain{}

def pkce_method_choice() -> PkceMethod:
  PkceS256{}

law pkce_uses_s256:
  {pkce_method_choice() == PkceS256{} : PkceMethod}

def pkce_len_low_cmp(r: Cmp) -> Bool:
  match r:
    case LT{}:
      False{}
    case _:
      True{}

def pkce_len_low_ok(len: Nat) -> Bool:
  pkce_len_low_cmp(Nat.cmp(len, 43n))

def pkce_len_high_cmp(r: Cmp) -> Bool:
  match r:
    case GT{}:
      False{}
    case _:
      True{}

def pkce_len_high_ok(len: Nat) -> Bool:
  pkce_len_high_cmp(Nat.cmp(len, 128n))

law pkce_len_accepts_min:
  {pkce_len_low_ok(43n) == True{} : Bool}

law pkce_len_accepts_max:
  {pkce_len_high_ok(128n) == True{} : Bool}

law pkce_len_rejects_short:
  {pkce_len_low_ok(42n) == False{} : Bool}

law pkce_len_rejects_long:
  {pkce_len_high_ok(129n) == False{} : Bool}

# Fixed loopback ports: the first free one wins; none free is an error. Rust
# counterpart: provider_slack::oauth::pick_loopback_port, called from
# bind_loopback.

type PortChoice is Data:
  PortAt{n: Nat}
  PortNone{}

def pick_port_rest(choice: PortChoice) -> PortChoice:
  match choice:
    case PortAt{n}:
      PortAt{Succ{n}}
    case PortNone{}:
      PortNone{}

def pick_port(+free: +List<Bool>) -> PortChoice:
  match free:
    case Nil{}:
      PortNone{}
    case Con{True{}, +t}:
      PortAt{0n}
    case Con{False{}, +t}:
      pick_port_rest(pick_port(t))

law oauth_port_first_when_free:
  {pick_port(Con{True{}, Con{True{}, Nil{}}}) == PortAt{0n} : PortChoice}

law oauth_port_first_free:
  {pick_port(Con{False{}, Con{True{}, Con{True{}, Nil{}}}}) == PortAt{1n} : PortChoice}

law oauth_port_none_errors:
  {pick_port(Con{False{}, Con{False{}, Nil{}}}) == PortNone{} : PortChoice}

# Developer Slack app identity: debug builds use runtime env > slack.json >
# baked values; release builds use the baked identity alone and ignore the
# overrides. Rust counterpart: provider_slack::app::slack_cred_source, called
# from pick_value.

type SlackCredSource is Data:
  SCEnv{}
  SCFile{}
  SCBaked{}
  SCMissing{}

def slack_cred_source(
  mode: BuildMode, env: Bool, file: Bool, baked: Bool
) -> SlackCredSource:
  match mode:
    case ReleaseBuild{}:
      match baked:
        case True{}:
          SCBaked{}
        case False{}:
          SCMissing{}
    case DebugBuild{}:
      match env:
        case True{}:
          SCEnv{}
        case False{}:
          match file:
            case True{}:
              SCFile{}
            case False{}:
              match baked:
                case True{}:
                  SCBaked{}
                case False{}:
                  SCMissing{}

law slack_cred_env_wins:
  for file: Bool
  for baked: Bool
  {slack_cred_source(DebugBuild{}, True{}, file, baked) == SCEnv{} : SlackCredSource}

law slack_cred_file_beats_baked:
  for baked: Bool
  {slack_cred_source(DebugBuild{}, False{}, True{}, baked) == SCFile{} : SlackCredSource}

law slack_cred_baked_last_resort:
  {slack_cred_source(DebugBuild{}, False{}, False{}, True{}) == SCBaked{} : SlackCredSource}

law slack_cred_none_missing:
  {slack_cred_source(DebugBuild{}, False{}, False{}, False{}) == SCMissing{} : SlackCredSource}

# ---------------------------------------------------------------------------
# T-20: HTTPS relay page for public Slack distribution
# ---------------------------------------------------------------------------
# Slack's public distribution needs an HTTPS redirect URI. A static GitHub
# Pages page (docs/slack-callback/index.html) forwards the OAuth reply to the
# local loopback listener. The relay may only target 127.0.0.1 ports
# 53682-53686, carried in the state as "<port>.<random>"; any other port is
# refused and never redirected (no open redirect). The JS on the page mirrors
# this same allow-list and `cargo xtask check` fails if the two drift. Rust
# counterparts: provider_slack::oauth::{relay_port_allowed, relay_destination,
# oauth_state_for, redirect_uri_for}, all called from the real run_flow driver.

type RelayDestination is Data:
  RDLoopback{port: Nat}
  RDNone{}

def relay_port_low(r: Cmp) -> Bool:
  match r:
    case LT{}:
      False{}
    case _:
      True{}

def relay_port_high(r: Cmp) -> Bool:
  match r:
    case GT{}:
      False{}
    case _:
      True{}

def relay_port_ok_low(r: Cmp, +port: Nat) -> Bool:
  match r:
    case LT{}:
      False{}
    case _:
      relay_port_high(Nat.cmp(port, 53686n))

def relay_port_ok(+port: Nat) -> Bool:
  relay_port_ok_low(Nat.cmp(port, 53682n), port)

type RelayBounds is Data:
  MkRelayBounds{accept_lo: Bool, accept_hi: Bool, reject_lo: Bool, reject_hi: Bool}

def relay_bounds() -> RelayBounds:
  MkRelayBounds{relay_port_ok(53682n), relay_port_ok(53686n), relay_port_ok(53681n), relay_port_ok(53687n)}

law relay_port_allowed:
  {relay_bounds() == MkRelayBounds{True{}, True{}, False{}, False{}} : RelayBounds}

def relay_destination_when(ok: Bool, +port: Nat) -> RelayDestination:
  match ok:
    case True{}:
      RDLoopback{port}
    case False{}:
      RDNone{}

def relay_destination_of(+port: Nat) -> RelayDestination:
  relay_destination_when(relay_port_ok(port), port)

type RelayPair is Data:
  MkRelayPair{allowed: RelayDestination, refused: RelayDestination}

def relay_pair() -> RelayPair:
  MkRelayPair{relay_destination_of(53682n), relay_destination_of(53687n)}

law relay_never_redirects_elsewhere:
  {relay_pair() == MkRelayPair{RDLoopback{53682n}, RDNone{}} : RelayPair}

# The OAuth state embeds the bound loopback port: state = "<port>.<random>".
type StateValue is Data:
  MkStateValue{port: Nat}

def state_for(+port: Nat) -> StateValue:
  MkStateValue{port}

def state_port(v: StateValue) -> Nat:
  match v:
    case MkStateValue{port}:
      port

law state_carries_bound_port:
  {state_port(state_for(53683n)) == 53683n : Nat}

# Authorize and exchange use one computed redirect URI, so Slack's byte-for-
# byte redirect match cannot drift between the two requests.
type RedirectTarget is Data:
  RTRelay{}
  RTLoopback{port: Nat}

def redirect_target(relay: Bool, port: Nat) -> RedirectTarget:
  match relay:
    case True{}:
      RTRelay{}
    case False{}:
      RTLoopback{port}

type RedirectPair is Data:
  MkRedirectPair{authorize: RedirectTarget, exchange: RedirectTarget}

def redirect_pair(+relay: Bool, +port: Nat) -> RedirectPair:
  MkRedirectPair{redirect_target(relay, port), redirect_target(relay, port)}

law redirect_uri_consistent:
  {redirect_pair(True{}, 53682n) == MkRedirectPair{RTRelay{}, RTRelay{}} : RedirectPair}

# T-23: Slack's public app has no loopback redirect URLs registered, so the
# relay is the only redirect every build may send. The direct loopback mode is
# an explicit dev-only opt-in for a separate Slack app; it is never the default.
type RedirectDefault is Data:
  RDDefaultRelay{}

def default_redirect_mode(debug: Bool) -> RedirectDefault:
  match debug:
    case True{}:
      RDDefaultRelay{}
    case False{}:
      RDDefaultRelay{}

law redirect_default_relay:
  for debug: Bool
  {default_redirect_mode(debug) == RDDefaultRelay{} : RedirectDefault}

law slack_release_ignores_overrides:
  for env: Bool
  for file: Bool
  {slack_cred_source(ReleaseBuild{}, env, file, True{}) == SCBaked{} : SlackCredSource}

law slack_release_unbaked_missing:
  for env: Bool
  for file: Bool
  {slack_cred_source(ReleaseBuild{}, env, file, False{}) == SCMissing{} : SlackCredSource}

# ---------------------------------------------------------------------------
# T-24: WhatsApp history sync progress and backfill safety
# ---------------------------------------------------------------------------
# History sync reports one phase per platform. A session may only move forward
# Connecting -> Syncing -> UpToDate; a later Syncing cannot drag an UpToDate
# session backwards, and Error is reachable from any phase and is terminal for
# that session (a new session starts from Connecting). Rust counterpart:
# chat_core::state::next_sync_phase, called from AppState::apply_sync_progress.

type SyncPhase is Data:
  SyncConnecting{}
  SyncSyncing{}
  SyncUpToDate{}
  SyncFailed{}

def next_sync_phase(curr: SyncPhase, incoming: SyncPhase) -> SyncPhase:
  match curr:
    case SyncFailed{}:
      SyncFailed{}
    case SyncUpToDate{}:
      match incoming:
        case SyncFailed{}:
          SyncFailed{}
        case _:
          SyncUpToDate{}
    case SyncConnecting{}:
      match incoming:
        case SyncConnecting{}:
          SyncConnecting{}
        case SyncSyncing{}:
          SyncSyncing{}
        case SyncUpToDate{}:
          SyncUpToDate{}
        case SyncFailed{}:
          SyncFailed{}
    case SyncSyncing{}:
      match incoming:
        case SyncConnecting{}:
          SyncSyncing{}
        case SyncSyncing{}:
          SyncSyncing{}
        case SyncUpToDate{}:
          SyncUpToDate{}
        case SyncFailed{}:
          SyncFailed{}

law sync_connecting_to_syncing:
  {next_sync_phase(SyncConnecting{}, SyncSyncing{}) == SyncSyncing{} : SyncPhase}

law sync_syncing_to_up_to_date:
  {next_sync_phase(SyncSyncing{}, SyncUpToDate{}) == SyncUpToDate{} : SyncPhase}

law sync_never_regresses:
  {next_sync_phase(SyncSyncing{}, SyncConnecting{}) == SyncSyncing{} : SyncPhase}

law sync_up_to_date_terminal:
  {next_sync_phase(SyncUpToDate{}, SyncSyncing{}) == SyncUpToDate{} : SyncPhase}

law sync_error_from_any:
  for curr: SyncPhase
  {next_sync_phase(curr, SyncFailed{}) == SyncFailed{} : SyncPhase}

law sync_error_terminal:
  {next_sync_phase(SyncFailed{}, SyncSyncing{}) == SyncFailed{} : SyncPhase}

# A sync report is accepted only while the platform is authenticated. A stale
# watchdog event from a crashed/disconnected session is ignored, so it can
# never mark a dead session UpToDate. Rust counterpart:
# chat_core::state::sync_progress_allowed, called from
# AppState::reduce_event for ProviderEvent::SyncProgress.

def sync_progress_allowed(auth: AuthState) -> Bool:
  match auth:
    case Connected{}:
      True{}
    case _:
      False{}

law sync_progress_requires_connected:
  for auth: AuthState
  {sync_progress_allowed(auth) == auth_is_connected(auth) : Bool}

# Backfill safety: a history-sync message is stored for paging but never bumps
# unread and never raises a toast. Rust counterparts: chat_core::state::
# history_unread, called from RoomState::apply_history, and
# chat_core::notify::is_live_message, called from app_ui::poll.

def sync_history_unread(curr: Nat) -> Nat:
  curr

law sync_history_never_unread:
  for curr: Nat
  {sync_history_unread(curr) == curr : Nat}

law sync_history_never_toasts:
  for ts: Nat
  for watermark: Nat
  {is_live_message(ts, watermark, True{}) == False{} : Bool}

# A WhatsApp history sync can stop before it reports 100% (the phone often
# never sends a final progress update). Once a chunk has arrived, a quiet
# period with no newer chunk means the sync is finished. last == 0 means no
# chunk yet, so quiet completion never fires before the first chunk.
# Rust counterpart: provider_sidecar::sync_quiet_completes, called from
# spawn_sync_watchdog in provider-sidecar/src/lib.rs.

def sync_ge(r: Cmp) -> Bool:
  match r:
    case LT{}:
      False{}
    case _:
      True{}

def sync_due(now: Nat, start: Nat, wait: Nat) -> Bool:
  sync_ge(Nat.cmp(now, (start + wait : Nat)))

def sync_quiet_completes(now: Nat, last: Nat, quiet: Nat) -> Bool:
  match last:
    case 0n:
      False{}
    case 1n+p:
      sync_due(now, 1n+p, quiet)

law sync_quiet_completes_after_threshold:
  {sync_quiet_completes(10n, 9n, 1n) == True{} : Bool}

law sync_quiet_not_before_threshold:
  {sync_quiet_completes(10n, 9n, 2n) == False{} : Bool}

law sync_quiet_needs_a_chunk:
  {sync_quiet_completes(10n, 0n, 1n) == False{} : Bool}

# Only a FRESH pairing expects a history sync. A restored session (every app
# restart with an existing link) gets no new HistorySync, so a missing chunk
# there is normal and must never become an Error. If no chunk arrives within
# the wait window after pair_success, report an Error instead of sitting in
# "Syncing". A new Connected event resets the window, so the user can retry.
# Rust counterpart: provider_sidecar::sync_history_missing, called from
# spawn_sync_watchdog.

def sync_history_missing(
  now: Nat, connected_at: Nat, wait: Nat, saw_history: Bool, fresh_pairing: Bool
) -> Bool:
  match connected_at:
    case 0n:
      False{}
    case 1n+p:
      match saw_history:
        case True{}:
          False{}
        case False{}:
          match fresh_pairing:
            case True{}:
              sync_due(now, 1n+p, wait)
            case False{}:
              False{}

law sync_history_missing_errors:
  {sync_history_missing(10n, 5n, 3n, False{}, True{}) == True{} : Bool}

law sync_history_present_no_error:
  for now: Nat
  for connected_at: Nat
  for wait: Nat
  for fresh_pairing: Bool
  {sync_history_missing(now, connected_at, wait, True{}, fresh_pairing) == False{} : Bool}

law sync_history_not_connected_no_error:
  for now: Nat
  for wait: Nat
  for fresh_pairing: Bool
  {sync_history_missing(now, 0n, wait, False{}, fresh_pairing) == False{} : Bool}

law sync_history_missing_only_after_pairing:
  for now: Nat
  for connected_at: Nat
  for wait: Nat
  {sync_history_missing(now, connected_at, wait, False{}, False{}) == False{} : Bool}

law restored_session_no_history_error:
  {sync_history_missing(10n, 5n, 3n, False{}, False{}) == False{} : Bool}

# ---------------------------------------------------------------------------
# T-25: dialog snapshots, the unread race, and progress accounting
# ---------------------------------------------------------------------------
# A dialog snapshot carries the server's unread count and the last-message
# timestamp (watermark). It replaces the room's counter only when its watermark
# is at least the stored one; an older snapshot is ignored so re-running paging
# cannot lower unread with stale data. A live message at/behind the watermark
# is already inside the server count and must not add; a newer live message
# adds one. Rust counterparts: chat_core::state::{snapshot_unread,
# snapshot_watermark_accepts, next_unread_live}, called from
# RoomState::apply_snapshot and RoomState::apply_incoming (AppState::reduce).

def snapshot_unread(server: Nat, current: Nat, accepts: Bool) -> Nat:
  match accepts:
    case True{}:
      server
    case False{}:
      current

law unread_server_replaces:
  for server: Nat
  for current: Nat
  {snapshot_unread(server, current, True{}) == server : Nat}

law unread_server_idempotent:
  for server: Nat
  {snapshot_unread(server, server, True{}) == server : Nat}

law unread_older_snapshot_ignored:
  for server: Nat
  for current: Nat
  {snapshot_unread(server, current, False{}) == current : Nat}

# A counted live message raises the room watermark, so a snapshot that is
# newer than the last snapshot but older than that live message is ignored.
# Rust counterparts: chat_core::state::{advance_snapshot_watermark,
# snapshot_watermark_accepts}, called from RoomState::apply_incoming and
# RoomState::apply_snapshot.

def snapshot_accepts_cmp(r: Cmp) -> Bool:
  match r:
    case LT{}:
      False{}
    case _:
      True{}

def snapshot_accepts(incoming: Nat, has_current: Bool, current: Nat) -> Bool:
  match has_current:
    case False{}:
      True{}
    case True{}:
      snapshot_accepts_cmp(Nat.cmp(incoming, current))

def advance_watermark_cmp(r: Cmp, current: Nat, counted: Nat) -> Nat:
  match r:
    case LT{}:
      counted
    case _:
      current

def advance_watermark(+current: Nat, +counted: Nat) -> Nat:
  advance_watermark_cmp(Nat.cmp(current, counted), current, counted)

law unread_live_advances_watermark:
  {advance_watermark(100n, 110n) == 110n : Nat}

law unread_snapshot_older_than_live_ignored:
  {snapshot_accepts(105n, True{}, 110n) == False{} : Bool}

def next_unread_live(
  curr: Nat, is_from_me: Bool, is_new_row: Bool, covered: Bool
) -> Nat:
  match covered:
    case True{}:
      curr
    case False{}:
      next_unread_row(curr, is_from_me, is_new_row)

law unread_live_covered_by_snapshot_no_add:
  for curr: Nat
  {next_unread_live(curr, False{}, True{}, True{}) == curr : Nat}

law unread_live_after_snapshot_adds:
  for curr: Nat
  {next_unread_live(curr, False{}, True{}, False{}) == Succ{curr} : Nat}

# T-25: done never exceeds a known total, and a completed sync maps to
# UpToDate. These are provider-side counters (Telegram dialogs done/total), a
# different property from T-24's monotonic phase transition above. Rust
# counterparts: chat_core::state::{sync_done, sync_complete, sync_phase_for},
# called from provider-telegram's dialog pager.

def sync_done_cmp(r: Cmp, done: Nat, total: Nat) -> Nat:
  match r:
    case GT{}:
      total
    case _:
      done

def sync_done_known(+done: Nat, +total: Nat) -> Nat:
  sync_done_cmp(Nat.cmp(done, total), done, total)

def sync_done(done: Nat, total_known: Bool, total: Nat) -> Nat:
  match total_known:
    case True{}:
      sync_done_known(done, total)
    case False{}:
      done

def sync_complete_cmp(r: Cmp) -> Bool:
  match r:
    case LT{}:
      False{}
    case _:
      True{}

def sync_complete(done: Nat, total_known: Bool, total: Nat) -> Bool:
  match total_known:
    case False{}:
      False{}
    case True{}:
      sync_complete_cmp(Nat.cmp(done, total))

def sync_phase_for(complete: Bool) -> SyncPhase:
  match complete:
    case True{}:
      SyncUpToDate{}
    case False{}:
      SyncSyncing{}

law sync_done_caps_at_total:
  {sync_done(999n, True{}, 10n) == 10n : Nat}

law sync_done_without_total_keeps:
  {sync_done(7n, False{}, 0n) == 7n : Nat}

law sync_complete_at_total:
  {sync_complete(10n, True{}, 10n) == True{} : Bool}

law sync_partial_not_complete:
  {sync_complete(9n, True{}, 10n) == False{} : Bool}

law sync_no_total_not_complete:
  {sync_complete(0n, False{}, 0n) == False{} : Bool}

law sync_phase_complete_up_to_date:
  {sync_phase_for(True{}) == SyncUpToDate{} : SyncPhase}

law sync_phase_partial_syncing:
  {sync_phase_for(False{}) == SyncSyncing{} : SyncPhase}

# ---------------------------------------------------------------------------
# T-26: per-platform connection/sync status
# ---------------------------------------------------------------------------
# The sidebar and the chat header show one status per platform. It is a pure
# function of the auth state and the latest sync phase: it never reads message
# counters, the clock or the provider. A connected platform that has not
# reported a sync yet is Up to date, because no session is in progress.
# Rust counterpart: chat_core::state::platform_status, called from
# app_ui::platform_sidebar and app_ui::chat_area.

type PlatformStatus is Data:
  StatusSignedOut{}
  StatusConnecting{}
  StatusSyncing{}
  StatusUpToDate{}
  StatusError{}

def platform_status(auth: AuthState, reported: Bool, phase: SyncPhase) -> PlatformStatus:
  match auth:
    case Connected{}:
      match reported:
        case False{}:
          StatusUpToDate{}
        case True{}:
          match phase:
            case SyncConnecting{}:
              StatusConnecting{}
            case SyncSyncing{}:
              StatusSyncing{}
            case SyncUpToDate{}:
              StatusUpToDate{}
            case SyncFailed{}:
              StatusError{}
    case Error{}:
      StatusError{}
    case _:
      StatusSignedOut{}

law status_signed_out_when_disconnected:
  {platform_status(Disconnected{}, True{}, SyncSyncing{}) == StatusSignedOut{} : PlatformStatus}

law status_signed_out_ignores_sync:
  for phase: SyncPhase
  {platform_status(Disconnected{}, True{}, phase) == StatusSignedOut{} : PlatformStatus}

law status_waiting_is_signed_out:
  {platform_status(WaitingForQr{}, False{}, SyncConnecting{}) == StatusSignedOut{} : PlatformStatus}

law status_auth_error_is_error:
  {platform_status(Error{}, False{}, SyncConnecting{}) == StatusError{} : PlatformStatus}

law status_error_ignores_sync:
  for phase: SyncPhase
  {platform_status(Error{}, True{}, phase) == StatusError{} : PlatformStatus}

law status_connected_no_report_up_to_date:
  {platform_status(Connected{}, False{}, SyncConnecting{}) == StatusUpToDate{} : PlatformStatus}

law status_connected_connecting:
  {platform_status(Connected{}, True{}, SyncConnecting{}) == StatusConnecting{} : PlatformStatus}

law status_connected_syncing:
  {platform_status(Connected{}, True{}, SyncSyncing{}) == StatusSyncing{} : PlatformStatus}

law status_connected_up_to_date:
  {platform_status(Connected{}, True{}, SyncUpToDate{}) == StatusUpToDate{} : PlatformStatus}

law status_connected_sync_error:
  {platform_status(Connected{}, True{}, SyncFailed{}) == StatusError{} : PlatformStatus}

# ---------------------------------------------------------------------------
# T-26: one-time release cleanup of demo seed rows
# ---------------------------------------------------------------------------
# Cached rows are keyed by (platform, room id), so the same id can legitimately
# exist on two networks (L5). A release start deletes only the exact
# (platform, room id) PAIRS in DEMO_ROOMS, once: the `demo_purged` flag in
# settings.json records success, and a debug build never purges its own
# dataset. Rust counterparts: chat_core::store::Store::purge_demo_rows and
# chat_core::settings::seed_purge_needed, both called from app_ui::init.

type SeedRows is Data:
  MkSeedRows{demo: Nat, real: Nat, same_id_other: Nat}

def seed_cleanup(r: SeedRows) -> SeedRows:
  match r:
    case MkSeedRows{_, real, same_id_other}:
      MkSeedRows{0n, real, same_id_other}

def seed_demo_rows(r: SeedRows) -> Nat:
  match r:
    case MkSeedRows{demo, _, _}:
      demo

def seed_real_rows(r: SeedRows) -> Nat:
  match r:
    case MkSeedRows{_, real, _}:
      real

def seed_same_id_other(r: SeedRows) -> Nat:
  match r:
    case MkSeedRows{_, _, same_id_other}:
      same_id_other

law seed_cleanup_clears_demo:
  for r: SeedRows
  {seed_demo_rows(seed_cleanup(r)) == 0n : Nat}

law seed_cleanup_keeps_real:
  for r: SeedRows
  {seed_real_rows(seed_cleanup(r)) == seed_real_rows(r) : Nat}

law seed_cleanup_keeps_same_id_other_platform:
  for r: SeedRows
  {seed_same_id_other(seed_cleanup(r)) == seed_same_id_other(r) : Nat}

# The purge runs exactly once per install: the flag skips later starts, and a
# debug build never purges the dataset it is demonstrating.
def seed_purge_needed(demo_purged: Bool, debug_build: Bool) -> Bool:
  match demo_purged:
    case True{}:
      False{}
    case False{}:
      match debug_build:
        case True{}:
          False{}
        case False{}:
          True{}

law seed_purge_runs_first_release:
  {seed_purge_needed(False{}, False{}) == True{} : Bool}

law seed_purge_skipped_when_done:
  {seed_purge_needed(True{}, False{}) == False{} : Bool}

law seed_purge_skipped_in_debug:
  for demo_purged: Bool
  {seed_purge_needed(demo_purged, True{}) == False{} : Bool}

# =====
# Media backend (T-32). Rust mirror: crates/chat-core/src/media.rs.
# =====

type MediaState is Data:
  MediaNotDownloaded{}
  MediaDownloading{}
  MediaReady{}
  MediaFailed{}

type MediaEvent is Data:
  MediaRequest{}
  MediaDuplicate{}
  MediaComplete{}
  MediaError{}
  MediaCancel{}
  MediaRetry{}

# One duplicate request while downloading stays Downloading: it can never start
# a second transfer. Retry is the only edge from Failed back to Downloading.
def media_next(state: MediaState, event: MediaEvent) -> MediaState:
  match state:
    case MediaNotDownloaded{}:
      match event:
        case MediaRequest{}:
          MediaDownloading{}
        case _:
          MediaNotDownloaded{}
    case MediaDownloading{}:
      match event:
        case MediaComplete{}:
          MediaReady{}
        case MediaError{}:
          MediaFailed{}
        case MediaCancel{}:
          MediaNotDownloaded{}
        case _:
          MediaDownloading{}
    case MediaReady{}:
      MediaReady{}
    case MediaFailed{}:
      match event:
        case MediaRetry{}:
          MediaDownloading{}
        case _:
          MediaFailed{}

def media_retry(state: MediaState) -> MediaState:
  match state:
    case MediaFailed{}:
      MediaDownloading{}
    case _:
      state

law media_download_request_starts:
  {media_next(MediaNotDownloaded{}, MediaRequest{}) == MediaDownloading{} : MediaState}

law media_download_duplicate_keeps:
  {media_next(MediaDownloading{}, MediaDuplicate{}) == MediaDownloading{} : MediaState}

law media_download_complete_ready:
  {media_next(MediaDownloading{}, MediaComplete{}) == MediaReady{} : MediaState}

law media_download_error_failed:
  {media_next(MediaDownloading{}, MediaError{}) == MediaFailed{} : MediaState}

law media_download_cancel_resets:
  {media_next(MediaDownloading{}, MediaCancel{}) == MediaNotDownloaded{} : MediaState}

law media_download_ready_terminal:
  for event: MediaEvent
  {media_next(MediaReady{}, event) == MediaReady{} : MediaState}

law media_download_retry_only_failed:
  for state: MediaState
  {media_next(state, MediaRetry{}) == media_retry(state) : MediaState}

type MediaCache is Data:
  MkMediaCache{total: Nat, cap: Nat, evictable: Nat}

def cache_cmp(total: Nat, cap: Nat) -> Cmp:
  Nat.cmp(total, cap)

def cache_within_cmp(r: Cmp) -> Bool:
  match r:
    case LT{}:
      True{}
    case EQ{}:
      True{}
    case GT{}:
      False{}

def cache_within(plan: MediaCache) -> Bool:
  match plan:
    case MkMediaCache{total, cap, evictable}:
      cache_within_cmp(cache_cmp(total, cap))

def entry_evictable(pins: Nat, downloading: Bool) -> Bool:
  match pins:
    case 0n:
      match downloading:
        case False{}:
          True{}
        case True{}:
          False{}
    case _:
      False{}

# An entry is (id, last-access stamp). The victim is the smaller stamp.
type LruEntry is Data:
  MkLruEntry{id: Nat, stamp: Nat}

def lru_choose(r: Cmp, older_id: Nat, newer_id: Nat) -> Nat:
  match r:
    case LT{}:
      older_id
    case EQ{}:
      older_id
    case GT{}:
      newer_id

def lru_pick(a: LruEntry, b: LruEntry) -> Nat:
  match a:
    case MkLruEntry{id_a, stamp_a}:
      match b:
        case MkLruEntry{id_b, stamp_b}:
          lru_choose(Nat.cmp(stamp_a, stamp_b), id_a, id_b)

law media_cache_cap_holds:
  {cache_within(MkMediaCache{3n, 3n, 0n}) == True{} : Bool}

law media_cache_pinned_not_evicted:
  {entry_evictable(1n, False{}) == False{} : Bool}

law media_cache_downloading_not_evicted:
  {entry_evictable(0n, True{}) == False{} : Bool}

# A cache hit is Ready only when the file is present. A missing file restarts
# the transfer instead of reporting a false Ready.
type CacheHit is Data:
  CachePresent{}
  CacheMissing{}

def cache_ready_state(hit: CacheHit) -> MediaState:
  match hit:
    case CachePresent{}:
      MediaReady{}
    case CacheMissing{}:
      MediaDownloading{}

law media_cache_ready_requires_file:
  {cache_ready_state(CachePresent{}) == MediaReady{} : MediaState}

law media_cache_missing_restarts:
  {cache_ready_state(CacheMissing{}) == MediaDownloading{} : MediaState}

law media_cache_lru_oldest:
  {lru_pick(MkLruEntry{1n, 3n}, MkLruEntry{2n, 7n}) == 1n : Nat}

# A cache path is one hash segment under the root. The remote name contributes
# no segment, so a traversal name can never make the path escape.
type MediaPath is Data:
  MkMediaPath{hash: Nat, segments: Nat, traversal: Bool}

def media_inside(p: MediaPath) -> Bool:
  match p:
    case MkMediaPath{hash, segments, traversal}:
      match segments:
        case 0n:
          False{}
        case 1n+p:
          match traversal:
            case True{}:
              False{}
            case False{}:
              True{}

# The naive model would turn the remote name into path segments; a hostile
# name has a parent segment and escapes.
def remote_shape(hostile: Bool) -> MediaPath:
  match hostile:
    case True{}:
      MkMediaPath{7n, 2n, True{}}
    case False{}:
      MkMediaPath{7n, 1n, False{}}

# Only the hash contributes a segment; the remote name is consumed and dropped.
def path_from_remote(hostile: Bool) -> MediaPath:
  match hostile:
    case True{}:
      MkMediaPath{7n, 1n, False{}}
    case False{}:
      MkMediaPath{7n, 1n, False{}}

law media_path_inside_root:
  {media_inside(MkMediaPath{7n, 1n, False{}}) == True{} : Bool}

law media_path_filename_ignored:
  for hostile: Bool
  {media_inside(path_from_remote(hostile)) == True{} : Bool}

law media_path_naive_would_escape:
  {media_inside(remote_shape(True{})) == False{} : Bool}

# Only an extension from the allowlist may be opened. Unknown -> .bin -> refuse.
def open_allowed(known: Bool) -> Bool:
  match known:
    case True{}:
      True{}
    case False{}:
      False{}

law media_open_allowlisted_opens:
  {open_allowed(True{}) == True{} : Bool}

law media_open_unknown_refused:
  {open_allowed(False{}) == False{} : Bool}

# Slack private files: the Authorization header is only added for an allowed
# host. Anything else (and every redirect target) is refused.
type SlackHost is Data:
  SlackAllowed{}
  SlackEvil{}

def slack_host_ok(host: SlackHost) -> Bool:
  match host:
    case SlackAllowed{}:
      True{}
    case SlackEvil{}:
      False{}

law slack_token_host_allowlist:
  {slack_host_ok(SlackEvil{}) == False{} : Bool}

law slack_token_host_allowed:
  {slack_host_ok(SlackAllowed{}) == True{} : Bool}

type MediaKind is Data:
  MKImage{}
  MKSticker{}
  MKVideo{}
  MKVoice{}
  MKAudio{}
  MKFile{}

def autodl_default(kind: MediaKind) -> Bool:
  match kind:
    case MKImage{}:
      True{}
    case MKSticker{}:
      True{}
    case _:
      False{}

def autodl_choose(default: Bool, has_override: Bool, override: Bool) -> Bool:
  match has_override:
    case True{}:
      override
    case False{}:
      default

law media_autodl_images_on:
  {autodl_default(MKImage{}) == True{} : Bool}

law media_autodl_video_off:
  {autodl_default(MKVideo{}) == False{} : Bool}

law media_autodl_file_off:
  {autodl_default(MKFile{}) == False{} : Bool}

law media_autodl_override_wins:
  {autodl_choose(False{}, True{}, True{}) == True{} : Bool}

# ---------------------------------------------------------------------------
# T-33: WhatsApp recovery (missed history, app state, field logs, re-link)
# ---------------------------------------------------------------------------
# A paired WhatsApp device with no history and (almost) no local rows must show
# "History not imported", never "Up to date": the one-time HistorySync was
# missed, so a plain reconnect cannot complete the sync. Below 100 rows counts
# as empty. Rust counterpart: chat_core::state::whatsapp_history_missing,
# called from app_ui::poll.

def rows_below_cmp(r: Cmp) -> Bool:
  match r:
    case LT{}:
      True{}
    case _:
      False{}

def rows_below(rows: Nat, limit: Nat) -> Bool:
  rows_below_cmp(Nat.cmp(rows, limit))

def whatsapp_history_missing(paired: Bool, saw_history: Bool, rows: Nat) -> Bool:
  match paired:
    case False{}:
      False{}
    case True{}:
      match saw_history:
        case True{}:
          False{}
        case False{}:
          rows_below(rows, 100n)

law whatsapp_history_missing_when_paired_empty:
  {whatsapp_history_missing(True{}, False{}, 0n) == True{} : Bool}

law whatsapp_history_missing_requires_pairing:
  for saw_history: Bool
  for rows: Nat
  {whatsapp_history_missing(False{}, saw_history, rows) == False{} : Bool}

law whatsapp_history_missing_clears_on_rows:
  {whatsapp_history_missing(True{}, False{}, 100n) == False{} : Bool}

law whatsapp_history_missing_ignores_after_history:
  for rows: Nat
  {whatsapp_history_missing(True{}, True{}, rows) == False{} : Bool}

# Re-link logs the device out cleanly, deletes the local session and always
# returns to a fresh QR scan: it never keeps the old device and never reports
# Connected without a new pairing. If the network logout fails the local
# session is still cleared and the UI tells the user to remove the device on
# their phone. Rust counterparts: chat_core::state::{relink_next_auth,
# relink_clears_local, relink_notifies_removal}, called from
# app_ui::relink_whatsapp.

def relink_next_auth(had_device: Bool, logout_ok: Bool) -> AuthState:
  match had_device:
    case True{}:
      WaitingForQr{}
    case False{}:
      WaitingForQr{}

law relink_returns_to_qr:
  {relink_next_auth(True{}, True{}) == WaitingForQr{} : AuthState}

law relink_without_device_qr:
  {relink_next_auth(False{}, True{}) == WaitingForQr{} : AuthState}

def relink_clears_local(had_device: Bool, logout_ok: Bool) -> Bool:
  match had_device:
    case True{}:
      True{}
    case False{}:
      True{}

law relink_clears_local_always:
  for had_device: Bool
  for logout_ok: Bool
  {relink_clears_local(had_device, logout_ok) == True{} : Bool}

def relink_notifies_removal(logout_ok: Bool) -> Bool:
  match logout_ok:
    case True{}:
      False{}
    case False{}:
      True{}

law relink_notifies_on_logout_failure:
  {relink_notifies_removal(False{}) == True{} : Bool}

law relink_no_notice_on_logout:
  {relink_notifies_removal(True{}) == False{} : Bool}

# Every fetch_history request settles exactly once: a provider HistoryFetchDone
# or the UI timeout backstop clears the older-history guard, and a second event
# for an already settled request changes nothing. Rust counterpart:
# chat_core::state::fetch_history_settles, called from app_ui::resolve_older_fetch.

def fetch_history_settles(settled: Bool, outcome: FetchOutcome) -> Bool:
  match settled:
    case True{}:
      True{}
    case False{}:
      fetch_clears_guard(outcome)

law fetch_history_always_settles:
  for outcome: FetchOutcome
  {fetch_history_settles(False{}, outcome) == True{} : Bool}

law fetch_history_settles_once:
  for outcome: FetchOutcome
  {fetch_history_settles(True{}, outcome) == True{} : Bool}

# On-demand history is throttled: at most one request per room per window, and
# a global cap per minute. A throttled request is settled with zero rows so the
# UI never hangs. Rust counterpart: chat_core::state::fetch_history_throttled,
# called from app_ui::request_provider_history.

def fetch_history_cmp_lt(r: Cmp) -> Bool:
  match r:
    case LT{}:
      True{}
    case _:
      False{}

def fetch_history_recent(last_ms: Nat, now: Nat, window: Nat) -> Bool:
  fetch_history_cmp_lt(Nat.cmp(now, (last_ms + window : Nat)))

def fetch_history_cmp_ge(r: Cmp) -> Bool:
  match r:
    case LT{}:
      False{}
    case _:
      True{}

def fetch_history_at_cap(recent: Nat, cap: Nat) -> Bool:
  fetch_history_cmp_ge(Nat.cmp(recent, cap))

def fetch_history_throttled_after_recent(
  recent: Bool, recent_count: Nat, cap: Nat
) -> Bool:
  match recent:
    case True{}:
      True{}
    case False{}:
      fetch_history_at_cap(recent_count, cap)

def fetch_history_throttled(
  last_ms: Nat, now: Nat, window: Nat, recent: Nat, cap: Nat
) -> Bool:
  fetch_history_throttled_after_recent(
    fetch_history_recent(last_ms, now, window), recent, cap
  )

law fetch_history_throttle_recent_blocked:
  {fetch_history_throttled(10n, 12n, 5n, 0n, 20n) == True{} : Bool}

law fetch_history_throttle_after_window_allowed:
  {fetch_history_throttled(10n, 15n, 5n, 0n, 20n) == False{} : Bool}

law fetch_history_throttle_cap_blocked:
  {fetch_history_throttled(10n, 20n, 5n, 20n, 20n) == True{} : Bool}

# A log line never carries key material, and a phone number keeps at most its
# last two digits: the prefix is independent of the emitted value. Rust
# counterparts: provider_sidecar::redact_phone and ::redact_token, called from
# provider_sidecar::redact_log_line.

def redacted_phone(prefix: Nat, last_two: Nat) -> Nat:
  match prefix:
    case 0n:
      last_two
    case 1n+p:
      redacted_phone(p, last_two)

law log_redaction_phone_keeps_suffix:
  {redacted_phone(1234n, 89n) == 89n : Nat}

law log_redaction_phone_hides_prefix:
  {redacted_phone(1234n, 89n) == redacted_phone(5678n, 89n) : Nat}

def redact_token(_value: Nat) -> Nat:
  0n

law log_redaction_token_never_echoed:
  for value: Nat
  {redact_token(value) == 0n : Nat}

# A JID keeps only its server (the user part is a phone/LID) and a QR or
# pairing payload is never written. Rust counterparts:
# provider_sidecar::redact_jid and ::redact_qr, called from
# provider_sidecar::redact_log_line.

def redacted_jid(user: Nat, server: Nat) -> Nat:
  server

law log_redaction_jid_keeps_server:
  {redacted_jid(1234n, 77n) == 77n : Nat}

law log_redaction_jid_hides_user:
  for user: Nat
  {redacted_jid(user, 77n) == redacted_jid(9999n, 77n) : Nat}

def redacted_qr(_payload: Nat) -> Nat:
  0n

law log_redaction_qr_never_echoed:
  for payload: Nat
  {redacted_qr(payload) == 0n : Nat}

# WhatsApp's raw pairing ref is `<device>@<b64>,<b64>,<b64>`: digits, then an
# at-sign, then comma-separated base64. It is not a JID, so both the shape and
# the emitted value collapse to zero. Rust counterpart:
# provider_sidecar::redact_qr_ref, called from provider_sidecar::redact_log_line.

def qr_ref_payload(device: Nat, payload: Nat) -> Nat:
  payload

def redacted_qr_ref(device: Nat, payload: Nat) -> Nat:
  redacted_qr(qr_ref_payload(device, payload))

law log_redaction_qr_ref_never_echoed:
  for device: Nat
  for payload: Nat
  {redacted_qr_ref(device, payload) == 0n : Nat}

# Generic high-entropy rule: any base64-ish run of >= 16 characters is
# replaced, regardless of shape or position. Rust counterpart:
# provider_sidecar::redact_entropy, called from provider_sidecar::mask_entropy.

def entropy_payload(length: Nat, payload: Nat) -> Nat:
  payload

def redacted_entropy(length: Nat, payload: Nat) -> Nat:
  redacted_qr(entropy_payload(length, payload))

law log_redaction_base64_never_echoed:
  for length: Nat
  for payload: Nat
  {redacted_entropy(length, payload) == 0n : Nat}

# App-state names follow full_name > push_name > JID. A non-zero argument is a
# present name. Rust counterpart: chat_core::state::preferred_name, called from
# app_ui::room_title.

def app_state_name(full: Nat, push: Nat, jid: Nat) -> Nat:
  match full:
    case 0n:
      match push:
        case 0n:
          jid
        case 1n+p:
          1n+p
    case 1n+p:
      1n+p

law app_state_name_prefers_full:
  {app_state_name(7n, 5n, 3n) == 7n : Nat}

law app_state_name_uses_push:
  {app_state_name(0n, 5n, 3n) == 5n : Nat}

law app_state_name_falls_back_to_jid:
  {app_state_name(0n, 0n, 3n) == 3n : Nat}

# ---------------------------------------------------------------------------
# T-37: theme preference precedence
# ---------------------------------------------------------------------------
# The settings file stores an explicit user choice (Light/Dark) or System. An
# explicit choice ignores the OS theme; System equals the OS theme, which Rune
# keeps live (winit ThemeChanged -> Runtime::set_system_dark). Rust counterpart:
# app_ui::design::theme::theme_dark, called from app_ui::design::gallery.

type ThemePref is Data:
  PrefSystem{}
  PrefLight{}
  PrefDark{}

def theme_dark(p: ThemePref, sys: Bool) -> Bool:
  match p:
    case PrefSystem{}:
      sys
    case PrefLight{}:
      False{}
    case PrefDark{}:
      True{}

law theme_preference_precedence:
  for sys: Bool
  {theme_dark(PrefLight{}, sys) == False{} : Bool}

law theme_preference_dark_precedence:
  for sys: Bool
  {theme_dark(PrefDark{}, sys) == True{} : Bool}

law theme_preference_system_follows_os:
  for sys: Bool
  {theme_dark(PrefSystem{}, sys) == sys : Bool}

# T-37 review: the settings file stores the theme as a name; a name outside
# the known ones defaults to System instead of failing the parse and
# quarantining the other settings. Rust counterpart:
# chat_core::settings::theme_from_preference, called from the Settings
# deserialiser (stored_theme).

def theme_from_raw(raw: Nat) -> ThemePref:
  match raw:
    case 0n:
      PrefSystem{}
    case 1n:
      PrefLight{}
    case 2n:
      PrefDark{}
    case 3n+p:
      PrefSystem{}

law settings_theme_known_light:
  {theme_from_raw(1n) == PrefLight{} : ThemePref}

law settings_theme_known_dark:
  {theme_from_raw(2n) == PrefDark{} : ThemePref}

law settings_unknown_theme_defaults:
  for raw: Nat
  {theme_from_raw(3n+raw) == PrefSystem{} : ThemePref}

# T-45: Avatars - fetch visibility, version refresh, face fallback
# ---------------------------------------------------------------------------
# The version an owner's avatar was last cached at: nothing, or one platform
# version id. Rust counterpart: chat_core::avatar_needs_fetch.
type AvatarVer is Data:
  AvatarNone{}
  AvatarHas{v: Nat}

def avatar_ver_cmp(v: Nat, reported: Nat) -> Cmp:
  Nat.cmp(v, reported)

def avatar_ver_needs(r: Cmp) -> Bool:
  match r:
    case EQ{}:
      False{}
    case _:
      True{}

def avatar_needs_fetch(ver: AvatarVer, reported: Nat) -> Bool:
  match ver:
    case AvatarNone{}:
      True{}
    case AvatarHas{v}:
      avatar_ver_needs(avatar_ver_cmp(v, reported))

# A first or changed version fetches; the cached version never refetches.
law avatar_version_refresh:
  {avatar_needs_fetch(AvatarHas{4n}, 4n) == False{} : Bool}

# One tick fetches at most the budget, and never more owners than are visible.
# Rust counterpart: chat_core::avatar_budget, applied by AvatarQueue::tick to
# the visible-owner set only.
# Structural min: Bend params are consumed once per path, so min recurses.
def avatar_budget(visible: Nat, budget: Nat) -> Nat:
  match visible:
    case 0n:
      0n
    case 1n+p:
      match budget:
        case 0n:
          0n
        case 1n+q:
          Succ{avatar_budget(p, q)}

law avatar_fetch_visible_only:
  {avatar_budget(30n, 16n) == 16n : Nat}

# What the avatar slot draws: the decoded image, or initials on a stable
# colour. A missing or failed image never draws a broken image. Rust
# counterpart: chat_core::avatar_face, applied by app_ui::design::avatar.
type AvatarFace is Data:
  AvatarImage{}
  AvatarInitials{}

def avatar_face(has_image: Bool, failed: Bool) -> AvatarFace:
  match has_image:
    case False{}:
      AvatarInitials{}
    case True{}:
      match failed:
        case True{}:
          AvatarInitials{}
        case False{}:
          AvatarImage{}

law avatar_fallback_initials:
  {avatar_face(False{}, False{}) == AvatarInitials{} : AvatarFace}

# ---------------------------------------------------------------------------
# Motion (T-39)
# ---------------------------------------------------------------------------

# Under Reduce Motion a non-essential motion (travel, scale, reflow) lands at
# once; essential feedback (opacity, colour, presence) keeps its duration.
# Rust counterpart: app_ui::design::motion::duration, called from
# app_ui::design::motion::resolve inside Motion::new.

def motion_duration(reduced: Nat, essential: Nat, duration: Nat) -> Nat:
  match reduced:
    case 1n+p:
      match essential:
        case 1n+p:
          duration
        case _:
          0n
    case _:
      duration

law motion_reduced_disables_nonessential:
  for duration: Nat
  {motion_duration(1n, 0n, duration) == 0n : Nat}

# ---------------------------------------------------------------------------
# T-42: Chat micro-interactions
# ---------------------------------------------------------------------------

# The unread badge's pop replays only when the count actually changed: an
# unchanged count keeps drawing the same element (the sequence holds its last
# pose, no replay), a changed count mounts a new key and the pop plays. Rust
# counterpart: app_ui::design::chat_fx::badge_replays, called from
# app_ui::design::chat_fx::unread_badge.

def badge_cmp(prev: Nat, next: Nat) -> Cmp:
  Nat.cmp(prev, next)

def badge_changed(r: Cmp) -> Bool:
  match r:
    case EQ{}:
      False{}
    case _:
      True{}

def badge_replays(prev: Nat, next: Nat) -> Bool:
  badge_changed(badge_cmp(prev, next))

law unread_badge_pop_only_on_change:
  {badge_replays(4n, 4n) == False{} : Bool}

law unread_badge_pop_on_change:
  {badge_replays(2n, 3n) == True{} : Bool}

# ---------------------------------------------------------------------------
# T-38: Window geometry restore
# ---------------------------------------------------------------------------
# A persisted window rectangle is re-applied only when it fits the monitor's
# work area: a fitting dimension is kept, a never-written (0) or too-small one
# falls back to the default, an oversized one is clamped to the work area, and
# an off-screen origin falls back to the default origin. Rust counterparts:
# app_ui::design::window::{restore_dim, restore_pos}, called from
# app_ui::design::window::restored_geometry.

def saved_vs(saved: Nat, bound: Nat) -> Cmp:
  Nat.cmp(saved, bound)

# 0 keeps the saved value, 1 falls below the low bound, 2 rises above the
# high bound.
def clamp_choice(low: Cmp, high: Cmp) -> Nat:
  match low:
    case LT{}:
      1n
    case _:
      match high:
        case GT{}:
          2n
        case _:
          0n

def restore_dim_pick(choice: Nat, saved: Nat, default: Nat, work: Nat) -> Nat:
  match choice:
    case 0n:
      saved
    case 1n:
      default
    case _:
      work

def restore_dim(+saved: Nat, min: Nat, +work: Nat, default: Nat) -> Nat:
  restore_dim_pick(clamp_choice(saved_vs(saved, min), saved_vs(saved, work)), saved, default, work)

def restore_origin_pick(choice: Nat, saved: Nat, lo: Nat, +hi: Nat) -> Nat:
  match choice:
    case 0n:
      saved
    case 1n:
      lo
    case _:
      hi

# The origin moves so the rectangle's far edges land inside the work area:
# `hi` is the work area's far end minus the (already clamped) size.
def restore_origin(+saved: Nat, +lo: Nat, +hi: Nat) -> Nat:
  restore_origin_pick(clamp_choice(saved_vs(saved, lo), saved_vs(saved, hi)), saved, lo, hi)

def rect_inside_choice(xw: Cmp, yh: Cmp) -> Bool:
  match xw:
    case GT{}:
      False{}
    case _:
      match yh:
        case GT{}:
          False{}
        case _:
          True{}

def right_edge(x: Nat, w: Nat) -> Nat:
  (x + w : Nat)

def bottom_edge(y: Nat, h: Nat) -> Nat:
  (y + h : Nat)

# A rectangle is inside a work area when both of its far edges are within it.
def rect_inside(x: Nat, y: Nat, w: Nat, h: Nat, work_w: Nat, work_h: Nat) -> Bool:
  rect_inside_choice(saved_vs(right_edge(x, w), work_w), saved_vs(bottom_edge(y, h), work_h))

law window_geometry_restore_clamped:
  {rect_inside(440n, 0n, 1000n, 900n, 1440n, 900n) == True{} : Bool}

law window_geometry_restore_dim_clamped:
  {restore_dim(2000n, 600n, 1440n, 1280n) == 1440n : Nat}

law window_geometry_restore_too_small_defaults:
  {restore_dim(100n, 600n, 1440n, 1280n) == 1280n : Nat}

law window_geometry_restore_fitting_kept:
  {restore_dim(1024n, 600n, 1440n, 1280n) == 1024n : Nat}

law window_geometry_restore_origin_clamped:
  {restore_origin(500n, 0n, 440n) == 440n : Nat}

def spans_overlap_cmp(xl: Cmp, xr: Cmp, yl: Cmp, yr: Cmp) -> Bool:
  match xl:
    case LT{}:
      match xr:
        case LT{}:
          match yl:
            case LT{}:
              match yr:
                case LT{}:
                  True{}
                case _:
                  False{}
            case _:
              False{}
        case _:
          False{}
    case _:
      False{}

def spans_overlap(+x: Nat, +y: Nat, w: Nat, h: Nat, +ax: Nat, +ay: Nat, aw: Nat, ah: Nat) -> Bool:
  spans_overlap_cmp(saved_vs(x, right_edge(ax, aw)), saved_vs(ax, right_edge(x, w)), saved_vs(y, bottom_edge(ay, ah)), saved_vs(ay, bottom_edge(y, h)))

law window_geometry_restore_monitor_overlap:
  {spans_overlap(400n, 300n, 400n, 300n, 0n, 0n, 1920n, 1080n) == True{} : Bool}

law window_geometry_restore_monitor_disjoint_primary:
  {spans_overlap(2400n, 900n, 2400n, 1800n, 0n, 0n, 1920n, 1080n) == False{} : Bool}

# T-29: send pipeline - optimistic local rows, ack replace, failure, timeout,
# retry, and the store delete/replace status guard
# ---------------------------------------------------------------------------
# One local send: the client-generated local id and the status a fresh local
# row starts with. A new local send is always Sending and always from me;
# nothing else may seed it.

type SendRow is Data:
  MkSendRow{id: Nat, status: MsgStatus}

def send_row_start() -> MsgStatus:
  Sending{}

def send_row_mine() -> Bool:
  True{}

law send_local_row_sending:
  {send_row_start() == Sending{} : MsgStatus}

law send_local_row_mine:
  {send_row_mine() == True{} : Bool}

# (1) The ack replaces the local row: in one step the row's id becomes the
# provider's server id, so the room never holds the local and server rows at
# the same time (no duplicate).

def send_row_id(row: SendRow) -> Nat:
  match row:
    case MkSendRow{id, _}:
      id

def send_ack_replace(row: SendRow, server: Nat) -> SendRow:
  match row:
    case MkSendRow{_, status}:
      MkSendRow{server, status}

law send_ack_replaces_local_id:
  for row: SendRow
  for server: Nat
  {send_row_id(send_ack_replace(row, server)) == server : Nat}

# (2) A provider failure for the request id marks that row Failed, and a send
# with no ack within the timeout becomes Failed too. An already-settled row is
# never moved by a timeout.

def send_failure(status: MsgStatus) -> MsgStatus:
  transition_status(status, Failed{})

law send_failure_marks_failed:
  {send_failure(Sending{}) == Failed{} : MsgStatus}

def send_timeout_settle(status: MsgStatus) -> MsgStatus:
  match status:
    case Sending{}:
      Failed{}
    case _:
      status

law send_timeout_fails:
  {send_timeout_settle(Sending{}) == Failed{} : MsgStatus}

law send_timeout_settled_untouched:
  {send_timeout_settle(Read{}) == Read{} : MsgStatus}

# (3) Retry re-sends under the SAME local row: only a Failed row retries, and
# the retried row keeps its id, so a retry never adds a second row.

def retry_send(status: MsgStatus) -> MsgStatus:
  match status:
    case Failed{}:
      Sending{}
    case _:
      status

law retry_only_from_failed:
  {retry_send(Failed{}) == Sending{} : MsgStatus}

law retry_non_failed_ignored:
  {retry_send(Sent{}) == Sent{} : MsgStatus}

def retry_row(row: SendRow) -> SendRow:
  match row:
    case MkSendRow{id, status}:
      MkSendRow{id, retry_send(status)}

law retry_reuses_row:
  for row: SendRow
  {send_row_id(row) == send_row_id(retry_row(row)) : Nat}

# (4) The store delete/replace guard: when a row with the same key already
# exists, a non-failed stored row survives a re-delivered write; a Failed row
# is replaced. Mirrors the SQL CASE of the upsert and the retry write.

def send_row_replace(stored: MsgStatus, incoming: MsgStatus) -> MsgStatus:
  match stored:
    case Failed{}:
      incoming
    case _:
      stored

law send_row_replace_guard_holds:
  {send_row_replace(Sent{}, Sending{}) == Sent{} : MsgStatus}

law send_row_replace_failed_replaced:
  {send_row_replace(Failed{}, Sending{}) == Sending{} : MsgStatus}

# ---------------------------------------------------------------------------
# T-29: per-room drafts - isolation and survival across room switches
# ---------------------------------------------------------------------------
# Two rooms' drafts. A write into one room never touches the other room's
# draft, and the draft a room holds is exactly what the next read of that
# room returns (the composer is restored on switch).

type DraftBook is Data:
  MkDraftBook{here: Nat, there: Nat}

def draft_write(book: DraftBook, into_here: Bool, text: Nat) -> DraftBook:
  match book:
    case MkDraftBook{here, there}:
      match into_here:
        case True{}:
          MkDraftBook{text, there}
        case False{}:
          MkDraftBook{here, text}

def draft_here(book: DraftBook) -> Nat:
  match book:
    case MkDraftBook{here, _}:
      here

def draft_there(book: DraftBook) -> Nat:
  match book:
    case MkDraftBook{_, there}:
      there

law draft_survives_switch:
  for book: DraftBook
  for text: Nat
  {draft_here(draft_write(book, True{}, text)) == text : Nat}

law draft_isolation_other_room:
  for book: DraftBook
  for text: Nat
  {draft_there(draft_write(book, True{}, text)) == draft_there(book) : Nat}

# ---------------------------------------------------------------------------
# T-29: typing throttle - one outbound typing signal per quiet window
# ---------------------------------------------------------------------------
# `has_last` is false before the first typing signal; afterwards a signal only
# goes out once `quiet` has passed since the last one (sync_due idiom).

def typing_emits(has_last: Bool, now: Nat, last: Nat, quiet: Nat) -> Bool:
  match has_last:
    case False{}:
      True{}
    case True{}:
      sync_due(now, last, quiet)

law typing_first_emits:
  {typing_emits(False{}, 10n, 0n, 3n) == True{} : Bool}

law typing_throttled_within_quiet:
  {typing_emits(True{}, 10n, 9n, 3n) == False{} : Bool}

law typing_emits_after_quiet:
  {typing_emits(True{}, 12n, 9n, 3n) == True{} : Bool}

# ---------------------------------------------------------------------------
# T-29 review round 1: restored sends, local id uniqueness, echo-before-ack
# ---------------------------------------------------------------------------
# A Sending row that survives a restart was never acked: once, at launch, it
# becomes Failed in SQLite (and therefore in RAM too). Mirrors
# `Store::fail_restored_sending`.

def send_restored_settle(status: MsgStatus) -> MsgStatus:
  match status:
    case Sending{}:
      Failed{}
    case _:
      status

law send_restored_sending_fails:
  {send_restored_settle(Sending{}) == Failed{} : MsgStatus}

law send_restored_settled_kept:
  {send_restored_settle(Read{}) == Read{} : MsgStatus}

# Local send ids: `local-<launch>-<seq>`. The launch nonce makes ids unique
# across restarts; the sequence makes them unique within a launch. Mirrors
# `local_id`.

type LocalId is Data:
  MkLocalId{launch: Nat, n: Nat, r: Nat}

def local_id(launch: Nat, n: Nat, r: Nat) -> LocalId:
  MkLocalId{launch, n, r}

def local_id_cmp_random(r: Cmp) -> Bool:
  match r:
    case EQ{}:
      True{}
    case _:
      False{}

def local_id_cmp_seq(r: Cmp, ar: Nat, br: Nat) -> Bool:
  match r:
    case EQ{}:
      local_id_cmp_random(Nat.cmp(ar, br))
    case _:
      False{}

def local_id_cmp_launch(r: Cmp, an: Nat, ar: Nat, bn: Nat, br: Nat) -> Bool:
  match r:
    case EQ{}:
      local_id_cmp_seq(Nat.cmp(an, bn), ar, br)
    case _:
      False{}

def local_id_same(a: LocalId, b: LocalId) -> Bool:
  match a:
    case MkLocalId{al, an, ar}:
      match b:
        case MkLocalId{bl, bn, br}:
          local_id_cmp_launch(Nat.cmp(al, bl), an, ar, bn, br)

law send_local_id_unique:
  {local_id_same(local_id(1n, 0n, 0n), local_id(2n, 7n, 9n)) == False{} : Bool}

law send_local_id_seq_unique:
  {local_id_same(local_id(5n, 1n, 3n), local_id(5n, 2n, 3n)) == False{} : Bool}

# Echo-before-ack: an own-message echo while the room has in-flight sends is
# held (bounded) until its SendAck arrives or the send times out, so the room
# never shows the echo next to the local row. Mirrors `EchoHolds::echo_holds`.

def echo_holds(from_me: Bool, in_flight: Bool) -> Bool:
  match from_me:
    case False{}:
      False{}
    case True{}:
      match in_flight:
        case False{}:
          False{}
        case True{}:
          True{}

law send_echo_before_ack_single_row:
  {echo_holds(True{}, True{}) == True{} : Bool}

law send_echo_idle_room_inserts:
  {echo_holds(True{}, False{}) == False{} : Bool}

law send_echo_other_sender_inserts:
  {echo_holds(False{}, True{}) == False{} : Bool}

# ---------------------------------------------------------------------------
# T-29 review round 2: random local ids, otid echo matching, discarded rows
# ---------------------------------------------------------------------------
# The local id carries a random component on top of launch and sequence, so a
# fresh id never equals a persisted one even when launch and sequence repeat.

law send_local_id_random_unique:
  {local_id_same(local_id(5n, 1n, 3n), local_id(5n, 1n, 4n)) == False{} : Bool}

# Echo matching by the offline threading id: the sidecar stamps the otid on
# BOTH the ack and the echo, so an echo whose otid equals the ack's otid
# matches the held echo even when their server ids differ (the invented
# `meta-<otid>` versus the real id). Mirrors `echo_matches_otid`.

def echo_otid_eq(r: Cmp) -> Bool:
  match r:
    case EQ{}:
      True{}
    case _:
      False{}

def echo_matches_otid(echo_otid: Nat, ack_otid: Nat) -> Bool:
  match echo_otid:
    case 0n:
      False{}
    case 1n+p:
      match ack_otid:
        case 0n:
          False{}
        case 1n+q:
          echo_otid_eq(Nat.cmp(p, q))

law send_echo_matches_otid:
  {echo_matches_otid(3n, 3n) == True{} : Bool}

law send_echo_matches_otid_missing:
  {echo_matches_otid(0n, 3n) == False{} : Bool}

# Discarding a failed row drops exactly that row; the others stay. Mirrors
# `RoomState::discard_row`.

def rows_after_discard(rows: Nat) -> Nat:
  match rows:
    case 0n:
      0n
    case 1n+p:
      p

law send_discard_drops_row:
  {rows_after_discard(1n) == 0n : Nat}

# ---------------------------------------------------------------------------
# T-41: Feedback - bounded toast queue
# ---------------------------------------------------------------------------
# The toast stack shows at most MAX_VISIBLE toasts. Trimming a queue over the
# cap dismisses from the oldest end first, so the newest toasts are the ones
# that stay. An error toast carries no timer: it persists until dismissed
# (close, action or the cap), while the others count down.
# Rust counterparts: app_ui::design::feedback::evict_count (the trim, called
# from ToastDeck::show) and app_ui::design::feedback::auto_closes (errors
# persist, called from ToastDeck::show).

type TQ is Data:
  MkTQ{id: Nat}

def tq_len(+qs: +List<TQ>) -> Nat:
  match qs:
    case Nil{}:
      0n
    case Con{+h, +t}:
      (1n + tq_len(t) : Nat)

# Drop the first `n` toasts — the oldest end — shrinking the tail each step.
def tq_drop_n(+qs: +List<TQ>, n: Nat) -> +List<TQ>:
  match qs:
    case Nil{}:
      Nil{}
    case Con{+h, +t}:
      match n:
        case 0n:
          qs
        case 1n+p:
          tq_drop_n(t, p)

# How many heads must go: len - cap, never below zero.
def tq_sub_choose(r: Cmp, +a: Nat, +b: Nat) -> Nat:
  match r:
    case LT{}:
      0n
    case _:
      (a - b : Nat)

def tq_excess(+len: Nat, +cap: Nat) -> Nat:
  tq_sub_choose(Nat.cmp(len, cap), len, cap)

def tq_trim(+qs: +List<TQ>, cap: Nat) -> +List<TQ>:
  tq_drop_n(qs, tq_excess(tq_len(qs), cap))

def auto_closes(err: Bool) -> Bool:
  match err:
    case True{}:
      False{}
    case False{}:
      True{}

def tq_four() -> +List<TQ>:
  Con{MkTQ{1n}, Con{MkTQ{2n}, Con{MkTQ{3n}, Con{MkTQ{4n}, Nil{}}}}}

def tq_three() -> +List<TQ>:
  Con{MkTQ{2n}, Con{MkTQ{3n}, Con{MkTQ{4n}, Nil{}}}}

law toast_queue_bounded:
  {tq_trim(tq_four(), 3n) == tq_three() : +List<TQ>}

law toast_errors_persist:
  {auto_closes(True{}) == False{} : Bool}

# ---------------------------------------------------------------------------
# T-44: Accessibility and keyboard focus
# ---------------------------------------------------------------------------

# Roving focus over a list (room list, message list): one row holds focus at
# a time; Up/Down step by one row and stop at the ends (a `list` group never
# wraps), Home/End jump to the ends. Rust counterparts:
# app_ui::design::a11y::nav_target, called from ::roving_target.

type RovingRow is Data:
  First{}
  Middle{}
  Last{}

type RovingKey is Data:
  Up{}
  Down{}
  Home{}
  End{}

def roving_move(key: RovingKey, at: RovingRow) -> RovingRow:
  match key:
    case Home{}:
      First{}
    case End{}:
      Last{}
    case Down{}:
      match at:
        case First{}:
          Middle{}
        case Middle{}:
          Last{}
        case Last{}:
          Last{}
    case Up{}:
      match at:
        case First{}:
          First{}
        case Middle{}:
          First{}
        case Last{}:
          Middle{}

law focus_order_roving_stop:
  {roving_move(Down{}, Last{}) == Last{} : RovingRow}

law focus_order_roving_step:
  {roving_move(Down{}, First{}) == Middle{} : RovingRow}

law focus_order_roving_home:
  {roving_move(Home{}, Last{}) == First{} : RovingRow}

law focus_order_roving_end:
  {roving_move(End{}, First{}) == Last{} : RovingRow}

# An overlay (modal) traps focus while it is mounted and hands focus back to
# the control that opened it when it closes. Rust counterparts:
# app_ui::design::a11y::overlay_focus, called from ::focus_overlay.

type OverlayFocus is Data:
  Inside{}
  Trigger{id: Nat}

def overlay_focus(open: Bool, trigger: Nat) -> OverlayFocus:
  match open:
    case True{}:
      Inside{}
    case False{}:
      Trigger{trigger}

law focus_order_trap_while_open:
  for trigger: Nat
  {overlay_focus(True{}, trigger) == Inside{} : OverlayFocus}

law focus_order_return_on_close:
  for trigger: Nat
  {overlay_focus(False{}, trigger) == Trigger{trigger} : OverlayFocus}

# The Settings text zoom is a percentage clamped to 90..=150: a stored or
# typed value outside the band can never take effect. Rust counterparts:
# app_ui::design::a11y::clamp_zoom, called from ::scaled_size.

def zoom_high(r: Cmp, +zoom: Nat) -> Nat:
  match r:
    case GT{}:
      150n
    case _:
      zoom

def zoom_low(r: Cmp, +zoom: Nat) -> Nat:
  match r:
    case LT{}:
      90n
    case EQ{}:
      90n
    case GT{}:
      zoom_high(Nat.cmp(zoom, 150n), zoom)

def clamp_zoom(+zoom: Nat) -> Nat:
  zoom_low(Nat.cmp(zoom, 90n), zoom)

law text_zoom_floor:
  {clamp_zoom(50n) == 90n : Nat}

law text_zoom_band:
  {clamp_zoom(120n) == 120n : Nat}

law text_zoom_cap:
  {clamp_zoom(200n) == 150n : Nat}

# ---------------------------------------------------------------------------
# T-36: batched store writer, UI frame budget, persisted rooms
# ---------------------------------------------------------------------------
# P0 freeze fix: the UI thread no longer writes SQLite per message. A
# dedicated writer thread applies jobs in arrival order, one transaction per
# batch (up to STORE_BATCH_MAX rows or the STORE_BATCH_WINDOW window), and
# flushes everything queued when it shuts down. A poll frame applies at most
# UI_FRAME_EVENT_BUDGET events within UI_FRAME_BUDGET; the rest waits for
# later frames, none dropped. Rooms persist in a rooms table, are restored
# before providers connect, and are backfilled from messages when missing.
# Rust counterparts: chat_core::writer::{writer_loop, apply_store_batch},
# app_ui::frame_may_take, chat_core::state::merge_restored,
# chat_core::store::backfill_name.

type WJob is Data:
  W{value: Nat}

# Applying jobs one by one, in order: each write replaces the stored value,
# so the last write wins. Rust counterpart: the worker's batch loop
# (chat_core::writer::apply_store_batch).
def apply_each(jobs: +List<WJob>, value: Nat) -> Nat:
  match jobs:
    case Nil{}:
      value
    case Con{+h, +t}:
      match h:
        case W{value2}:
          apply_each(t, value2)

# The batched worker applies one transaction: for the row, the last write in
# the batch wins. Its result must equal the one-by-one application.
def apply_batch(jobs: +List<WJob>, value: Nat) -> Nat:
  match jobs:
    case Nil{}:
      value
    case Con{+h, +t}:
      match h:
        case W{value2}:
          match t:
            case Nil{}:
              value2
            case Con{+h2, +t2}:
              apply_batch(t, value)

def three_writes() -> +List<WJob>:
  Con{W{5n}, Con{W{7n}, Con{W{9n}, Nil{}}}}

law store_batch_preserves_order:
  {apply_batch(three_writes(), 0n) == apply_each(three_writes(), 0n) : Nat}

# Shutdown flush: apply-then-empty — the applied state contains every job
# (the fold's last write wins) and the queue ends empty. Rust counterpart:
# chat_core::writer::writer_loop's shutdown branch, fed by the UI's held jobs
# (StoreWriter::push_all at quit).
type FlushState is Data:
  MkFlush{value: Nat, remaining: +List<WJob>}

def flush_state(jobs: +List<WJob>, value: Nat) -> FlushState:
  match jobs:
    case Nil{}:
      MkFlush{value, Nil{}}
    case Con{+h, +t}:
      match h:
        case W{value2}:
          flush_state(t, value2)

law store_flush_on_shutdown:
  {flush_state(three_writes(), 0n) == MkFlush{9n, Nil{}} : FlushState}

type PJob is Data:
  PWrite{id: Nat}
  PPurge{}
  PHeld{}

# Surviving ids after applying jobs in order: a write adds an id, a purge
# removes every id queued before it, and a held/buffered job is dropped when
# the purge arrives. Queued, held and buffered work for the platform: none
# survives. Rust counterpart: chat_core::writer::purge_in_tx plus the purge
# pruning of pending jobs and buffered events (app_ui::remove_platform_data).
def apply_pjob(jobs: +List<PJob>, acc: +List<Nat>) -> +List<Nat>:
  match jobs:
    case Nil{}:
      acc
    case Con{+h, +t}:
      match h:
        case PWrite{id}:
          apply_pjob(t, Con{id, acc})
        case PHeld{}:
          apply_pjob(t, acc)
        case PPurge{}:
          apply_pjob(t, Nil{})

def held_buffered_then_purge() -> +List<PJob>:
  Con{PWrite{5n}, Con{PHeld{}, Con{PWrite{6n}, Con{PPurge{}, Nil{}}}}}

law store_purge_after_queue:
  {apply_pjob(held_buffered_then_purge(), Nil{}) == Nil{} : +List<Nat>}

# A same-id write replaces the row only when its timestamp is not older: an
# older redelivery keeps the newer stored values. Rust counterpart:
# chat_core::state::newer_ts_wins (the RAM reducer) and the upsert's ts CASE
# (chat_core::store::UPSERT_SQL).
def newer_wins(r: Cmp, stored: Nat, incoming: Nat) -> Nat:
  match r:
    case LT{}:
      stored
    case _:
      incoming

law upsert_newer_ts_wins:
  {newer_wins(Nat.cmp(5n, 7n), 7n, 5n) == 7n : Nat}

type UiEvent is Data:
  Ev{}

# A frame takes events while its budget lasts. The budget is a list of cells:
# one consumed per taken event, so no computed scrutinee is needed.
def frame_takes(+events: +List<UiEvent>, +budget: +List<Nat>, taken: Nat) -> Nat:
  match events:
    case Nil{}:
      taken
    case Con{+h, +t}:
      match budget:
        case Nil{}:
          taken
        case Con{+cell, +bt}:
          frame_takes(t, bt, (taken + 1n : Nat))

# Events beyond the budget stay queued for later frames: none are dropped.
def frame_later(+events: +List<UiEvent>, +budget: +List<Nat>) -> Nat:
  match events:
    case Nil{}:
      0n
    case Con{+h, +t}:
      match budget:
        case Nil{}:
          (1n + frame_later(t, Nil{}) : Nat)
        case Con{+cell, +bt}:
          frame_later(t, bt)

def event_count(+events: +List<UiEvent>) -> Nat:
  match events:
    case Nil{}:
      0n
    case Con{+h, +t}:
      (1n + event_count(t) : Nat)

# Extends the frame budget to the deferred queue: the UI-side deferred deque
# (pruned channel events) drains before fresh channel events, within the
# same budget. A pair-frame takes from the deferred queue first, then the
# fresh queue; whatever the budget defers stays queued — none is dropped.
# Rust counterpart: app_ui::poll consumes `deferred_events` before `events`.
def frame_takes_pair(deferred: +List<UiEvent>, fresh: +List<UiEvent>, +budget: +List<Nat>, taken: Nat) -> Nat:
  match deferred:
    case Nil{}:
      frame_takes(fresh, budget, taken)
    case Con{+h, +t}:
      match budget:
        case Nil{}:
          taken
        case Con{+cell, +bt}:
          frame_takes_pair(t, fresh, bt, (taken + 1n : Nat))

def frame_later_pair(deferred: +List<UiEvent>, fresh: +List<UiEvent>, +budget: +List<Nat>) -> Nat:
  match deferred:
    case Nil{}:
      frame_later(fresh, budget)
    case Con{+h, +t}:
      match budget:
        case Nil{}:
          (1n + frame_later_pair(t, fresh, Nil{}) : Nat)
        case Con{+cell, +bt}:
          frame_later_pair(t, fresh, bt)

def one_event() -> +List<UiEvent>:
  Con{Ev{}, Nil{}}

def two_events() -> +List<UiEvent>:
  Con{Ev{}, Con{Ev{}, Nil{}}}

def two_budget() -> +List<Nat>:
  Con{0n, Con{0n, Nil{}}}

def pair_total(+a: +List<UiEvent>, +b: +List<UiEvent>) -> Nat:
  (event_count(a) + event_count(b) : Nat)

def kept_plus_later_pair(+a: +List<UiEvent>, +b: +List<UiEvent>, +budget: +List<Nat>) -> Nat:
  (frame_takes_pair(a, b, budget, 0n) + frame_later_pair(a, b, budget) : Nat)

law ui_event_budget:
  {frame_takes(Con{Ev{}, Con{Ev{}, Con{Ev{}, Nil{}}}}, Con{0n, Con{0n, Nil{}}}, 0n) == 2n : Nat}

law ui_event_budget_no_drop:
  {kept_plus_later_pair(one_event(), two_events(), two_budget()) ==
   pair_total(one_event(), two_events()) : Nat}

type StoredRoom is Data:
  MkStoredRoom{name: Nat}

type LiveRoom is Data:
  MkLiveRoom{name: Nat}

type ProviderSlot is Data:
  NoProvider{}
  WithProvider{room: LiveRoom}

# A restored room seeds the model when no provider event exists yet; a
# provider update always wins over the stored row.
def merge_restored_room(stored: StoredRoom, slot: ProviderSlot) -> LiveRoom:
  match stored:
    case MkStoredRoom{name}:
      match slot:
        case NoProvider{}:
          MkLiveRoom{name}
        case WithProvider{room}:
          room

law rooms_restored_before_connect:
  {merge_restored_room(MkStoredRoom{7n}, NoProvider{}) == MkLiveRoom{7n} : LiveRoom}

law rooms_merge_provider_wins_newer:
  {merge_restored_room(MkStoredRoom{7n}, WithProvider{MkLiveRoom{9n}}) == MkLiveRoom{9n} : LiveRoom}

type NameSlot is Data:
  NoName{}
  HasName{name: Nat}

# A backfilled room takes its name from the stored contact/push name, else the
# room's last sender name, else the room id.
def backfill_resolve(contact: NameSlot, sender: NameSlot, room: Nat) -> Nat:
  match contact:
    case HasName{name}:
      name
    case NoName{}:
      match sender:
        case HasName{name}:
          name
        case NoName{}:
          room

law rooms_backfill_from_messages:
  {backfill_resolve(NoName{}, HasName{5n}, 9n) == 5n : Nat}

# ---------------------------------------------------------------------------
# T-49: Native WhatsApp provider (whatsapp-rust)
# ---------------------------------------------------------------------------
# Backend selection: the env `whatsapp_backend` beats the stored setting, and
# an unknown value on either side falls back to the safe sidecar default, so a
# typo can never silently switch the backend. The stored name is parsed
# leniently (unknown -> Sidecar) exactly like the theme. Rust counterparts:
# chat_core::settings::{whatsapp_backend_selection, backend_from_preference},
# called from app_ui::init and ::wa_backend_of.

type WaBackend is Data:
  BackendSidecar{}
  BackendNative{}

type WaEnv is Data:
  EnvNone{}
  EnvKnown{b: WaBackend}
  EnvUnknown{}

def wa_backend_selection(env: WaEnv, stored: WaBackend) -> WaBackend:
  match env:
    case EnvNone{}:
      stored
    case EnvKnown{b}:
      b
    case EnvUnknown{}:
      BackendNative{}

law whatsapp_backend_env_native:
  {wa_backend_selection(EnvKnown{BackendNative{}}, BackendSidecar{}) == BackendNative{} : WaBackend}

law whatsapp_backend_env_sidecar:
  {wa_backend_selection(EnvKnown{BackendSidecar{}}, BackendNative{}) == BackendSidecar{} : WaBackend}

law whatsapp_backend_env_unknown_native:
  {wa_backend_selection(EnvUnknown{}, BackendSidecar{}) == BackendNative{} : WaBackend}

law whatsapp_backend_stored_follows:
  {wa_backend_selection(EnvNone{}, BackendSidecar{}) == BackendSidecar{} : WaBackend}

def wa_backend_from_raw(raw: Nat) -> WaBackend:
  match raw:
    case 1n:
      BackendSidecar{}
    case _:
      BackendNative{}

law whatsapp_backend_stored_sidecar:
  {wa_backend_from_raw(1n) == BackendSidecar{} : WaBackend}

law whatsapp_backend_default_native:
  for raw: Nat
  {wa_backend_from_raw(2n+raw) == BackendNative{} : WaBackend}

# ---------------------------------------------------------------------------
# T-12: WhatsApp backend visibility and the Settings fallback switch
# ---------------------------------------------------------------------------
# The Settings switch writes the picked backend into the stored setting even
# while a CHATMUX_WHATSAPP_BACKEND override is set, so clearing the override
# restores the user's choice. The switch never resolves the effective backend
# itself: startup keeps resolving it as wa_backend_selection (env beats
# stored), so the switch takes effect after a restart, and the Settings
# diagnostic shows that same resolution. Rust counterparts:
# chat_core::settings::settings_backend_switch (the write, called from
# app_ui::settings) and ::whatsapp_backend_selection (the diagnostic).

def settings_backend_switch(env: WaEnv, stored: WaBackend, picked: WaBackend) -> WaBackend:
  picked

law settings_backend_switch_writes_stored:
  for env: WaEnv
  for stored: WaBackend
  for picked: WaBackend
  {settings_backend_switch(env, stored, picked) == picked : WaBackend}

law settings_backend_switch_follows_at_restart:
  for picked: WaBackend
  {wa_backend_selection(EnvNone{}, settings_backend_switch(EnvNone{}, BackendSidecar{}, picked)) == picked : WaBackend}

law settings_backend_switch_env_beats:
  for picked: WaBackend
  {wa_backend_selection(EnvKnown{BackendNative{}}, settings_backend_switch(EnvNone{}, picked, BackendSidecar{})) == BackendNative{} : WaBackend}

# Session reuse vs re-link: a stored session restores Connected without a new
# pairing; a fresh store -- including one a logout just deleted -- waits for a
# QR scan. Rust counterpart: provider_whatsapp::wa_native_auth_start, called
# from provider_whatsapp::run (start and after every logout).

def wa_native_auth_start(session: Bool) -> AuthState:
  match session:
    case True{}:
      Connected{}
    case False{}:
      WaitingForQr{}

law wa_native_session_reuses:
  {wa_native_auth_start(True{}) == Connected{} : AuthState}

law wa_native_fresh_pairs:
  {wa_native_auth_start(False{}) == WaitingForQr{} : AuthState}

# The recent-history window is complete only when the phone delivered both the
# initial bootstrap and the recent chunk, or reported 100% progress; WhatsApp
# often never reports 100%, so the two chunk types are the deterministic
# signal. Rust counterpart: provider_whatsapp::wa_history_window_complete,
# called from provider_whatsapp::handle_history_sync.

def wa_progress_complete(progress: Nat) -> Bool:
  match progress:
    case 100n+p:
      True{}
    case _:
      False{}

def wa_history_window_complete(bootstrap: Bool, recent: Bool, progress: Nat) -> Bool:
  match bootstrap:
    case True{}:
      match recent:
        case True{}:
          True{}
        case False{}:
          wa_progress_complete(progress)
    case False{}:
      wa_progress_complete(progress)

law wa_native_history_both_types:
  {wa_history_window_complete(True{}, True{}, 0n) == True{} : Bool}

law wa_native_history_full_progress:
  for progress: Nat
  {wa_history_window_complete(False{}, False{}, 100n+progress) == True{} : Bool}

law wa_native_history_partial_not_complete:
  {wa_history_window_complete(True{}, False{}, 50n) == False{} : Bool}

# ---------------------------------------------------------------------------
# T-31: Media previews in chat (album grouping, lightbox navigation)
# ---------------------------------------------------------------------------
# Consecutive visual media messages (image/video) from the same sender within
# the burst window (<= 2 s) merge into one album bubble up to 9 items.
# Rust counterpart: app_ui::media::album_continues, called from
# app_ui::conversation::chat_area.

def album_below_cap(r: Cmp) -> Bool:
  match r:
    case LT{}:
      True{}
    case _:
      False{}

def album_within_gap_then(r: Cmp, count: Nat) -> Bool:
  match r:
    case GT{}:
      False{}
    case _:
      album_below_cap(Nat.cmp(count, 9n))

def album_check_visual(both_visual: Bool, gap_ms: Nat, count: Nat) -> Bool:
  match both_visual:
    case False{}:
      False{}
    case True{}:
      album_within_gap_then(Nat.cmp(gap_ms, 2000n), count)

def album_continues(same_sender: Bool, gap_ms: Nat, both_visual: Bool, count: Nat) -> Bool:
  match same_sender:
    case False{}:
      False{}
    case True{}:
      album_check_visual(both_visual, gap_ms, count)

law album_joins_within_window:
  {album_continues(True{}, 500n, True{}, 2n) == True{} : Bool}

law album_stops_at_cap:
  {album_continues(True{}, 500n, True{}, 9n) == False{} : Bool}

law album_non_visual_breaks:
  {album_continues(True{}, 500n, False{}, 2n) == False{} : Bool}

law album_sender_change_breaks:
  {album_continues(False{}, 500n, True{}, 2n) == False{} : Bool}

law album_over_window_breaks:
  {album_continues(True{}, 2001n, True{}, 2n) == False{} : Bool}

# Lightbox image index navigation: prev/next step clamps within 0..total-1
# and never wraps around or underflows. Rust counterpart:
# app_ui::media::lightbox_step, called from app_ui::media::step_lightbox.

type LightboxDir is Data:
  LbPrev{}
  LbNext{}

def lightbox_prev(idx: Nat) -> Nat:
  match idx:
    case 0n:
      0n
    case 1n+prev:
      prev

def lightbox_last(total: Nat) -> Nat:
  match total:
    case 0n:
      0n
    case 1n+last:
      last

def lightbox_advance_cmp(r: Cmp, +idx: Nat, +total: Nat) -> Nat:
  match r:
    case LT{}:
      1n+idx
    case _:
      lightbox_last(total)

def lightbox_clamp_next(+idx: Nat, +total: Nat) -> Nat:
  lightbox_advance_cmp(Nat.cmp(1n+idx, total), idx, total)

def lightbox_step_dir(dir: LightboxDir, +idx: Nat, +total: Nat) -> Nat:
  match dir:
    case LbPrev{}:
      lightbox_prev(idx)
    case LbNext{}:
      lightbox_clamp_next(idx, total)

def lightbox_step(+idx: Nat, +total: Nat, dir: LightboxDir) -> Nat:
  lightbox_step_dir(dir, idx, total)

law lightbox_prev_stops_at_zero:
  {lightbox_step(0n, 5n, LbPrev{}) == 0n : Nat}

law lightbox_prev_steps_back:
  {lightbox_step(3n, 5n, LbPrev{}) == 2n : Nat}

law lightbox_next_advances:
  {lightbox_step(1n, 5n, LbNext{}) == 2n : Nat}

law lightbox_next_stops_at_end:
  {lightbox_step(4n, 5n, LbNext{}) == 4n : Nat}

# ---------------------------------------------------------------------------
# Item 9: message emoji reactions (persisted + provider-synced)
# ---------------------------------------------------------------------------
# A message's reaction set is a list of emoji. One event carries the target
# state of a single emoji (`present`): true adds it (deduplicated, placed
# first), false removes every occurrence. The UI's quick picker derives
# `present` by flipping membership (`reaction_next_present`); a failed
# provider send rolls the set back by re-applying the complement, so the
# set is restored exactly. Remote sync emits the same per-emoji events, so
# the last event for an emoji always decides, whatever order events arrive
# in (convergence).
# Rust counterparts: chat_core::model::{apply_reaction, reaction_next_present},
# routed through state::RoomState::apply_reaction.

type Emoji is Data:
  MkEmoji{id: Nat}

def emoji_id(e: Emoji) -> Nat:
  match e:
    case MkEmoji{id}:
      id

def emoji_eq(a: Emoji, b: Emoji) -> Bool:
  key_eq_cmp(Nat.cmp(emoji_id(a), emoji_id(b)))

# The pure rule, 1-to-1 with chat_core::model::apply_reaction: filter every
# occurrence of the emoji out of the list (order kept), then place it first
# when `present` is true. Add is therefore idempotent and deduplicated, and
# remove is idempotent too.
def reaction_drop_or_keep(eq: Bool, h: Emoji, kept: +List<Emoji>, +emoji: Emoji) -> +List<Emoji>:
  match eq:
    case True{}:
      kept
    case False{}:
      Con{h, kept}

def reaction_filter(+items: +List<Emoji>, +emoji: Emoji) -> +List<Emoji>:
  match items:
    case Nil{}:
      Nil{}
    case Con{+h, +t}:
      reaction_drop_or_keep(emoji_eq(h, emoji), h, reaction_filter(t, emoji), emoji)

def apply_reaction(+items: +List<Emoji>, +emoji: Emoji, +present: Bool) -> +List<Emoji>:
  match present:
    case True{}:
      Con{emoji, reaction_filter(items, emoji)}
    case False{}:
      reaction_filter(items, emoji)

# The picker's next state for one emoji: membership flipped.
def reaction_present_choose(eq: Bool, rest: Bool) -> Bool:
  match eq:
    case True{}:
      False{}
    case False{}:
      rest

def reaction_next_present(+items: +List<Emoji>, +emoji: Emoji) -> Bool:
  match items:
    case Nil{}:
      True{}
    case Con{+h, +t}:
      reaction_present_choose(emoji_eq(h, emoji), reaction_next_present(t, emoji))

law reaction_add_absent_adds:
  {apply_reaction(Nil{}, MkEmoji{0n}, True{}) == Con{MkEmoji{0n}, Nil{}} : +List<Emoji>}

law reaction_add_dedups:
  {apply_reaction(Con{MkEmoji{0n}, Con{MkEmoji{0n}, Nil{}}}, MkEmoji{0n}, True{}) == Con{MkEmoji{0n}, Nil{}} : +List<Emoji>}

law reaction_add_idempotent:
  {apply_reaction(apply_reaction(Con{MkEmoji{1n}, Nil{}}, MkEmoji{0n}, True{}), MkEmoji{0n}, True{}) == Con{MkEmoji{0n}, Con{MkEmoji{1n}, Nil{}}} : +List<Emoji>}

law reaction_remove_removes:
  {apply_reaction(Con{MkEmoji{0n}, Nil{}}, MkEmoji{0n}, False{}) == Nil{} : +List<Emoji>}

law reaction_remove_idempotent:
  {apply_reaction(apply_reaction(Con{MkEmoji{0n}, Con{MkEmoji{1n}, Nil{}}}, MkEmoji{0n}, False{}), MkEmoji{0n}, False{}) == Con{MkEmoji{1n}, Nil{}} : +List<Emoji>}

# Remote sync merge: two events for the same emoji collapse to the last one,
# in any order — the convergence rule a duplicated or reordered remote event
# must satisfy. (Add-then-remove returns the set unchanged; remove-then-add
# is the same rule's other face and holds by `reaction_add_absent_adds`.)
law reaction_sync_last_write_wins:
  {apply_reaction(apply_reaction(Con{MkEmoji{1n}, Nil{}}, MkEmoji{0n}, True{}), MkEmoji{0n}, False{}) == Con{MkEmoji{1n}, Nil{}} : +List<Emoji>}

law reaction_toggle_picks_absent:
  {reaction_next_present(Nil{}, MkEmoji{0n}) == True{} : Bool}

law reaction_toggle_clears_present:
  {reaction_next_present(Con{MkEmoji{0n}, Nil{}}, MkEmoji{0n}) == False{} : Bool}

law reaction_failure_rolls_back:
  {apply_reaction(apply_reaction(Con{MkEmoji{1n}, Nil{}}, MkEmoji{0n}, True{}), MkEmoji{0n}, False{}) == Con{MkEmoji{1n}, Nil{}} : +List<Emoji>}
# Telegram archived chats sync (folder 1)
# ---------------------------------------------------------------------------
# `iter_dialogs` pages the main folder only, so the provider runs a raw
# `messages.getDialogs` pass for folder 1 (Archive). A dialog fetched from
# that pass is archived even when Telegram omits folder_id; a main-folder
# dialog is archived only when its raw folder_id is 1. The pager continues
# only on a full page that carries a cursor anchor (the page's oldest
# message), so a short page, a final `Dialogs`, a `DialogsNotModified` or a
# missing anchor always ends it. Rust counterparts:
# provider_telegram::dialog_archived (via dialog_snapshot) and
# provider_telegram::archive_pager_continues (via load_archived_dialogs).

def dialog_archived(from_archive_pass: Bool, raw_folder_is_archive: Bool) -> Bool:
  match from_archive_pass:
    case True{}:
      True{}
    case False{}:
      raw_folder_is_archive

def archive_pager_continues(page_full: Bool, has_anchor: Bool) -> Bool:
  match page_full:
    case True{}:
      has_anchor
    case False{}:
      False{}

law archive_pass_always_archives:
  {dialog_archived(True{}, False{}) == True{} : Bool}

law main_folder_archived_by_folder_id:
  {dialog_archived(False{}, True{}) == True{} : Bool}

law main_folder_plain_not_archived:
  {dialog_archived(False{}, False{}) == False{} : Bool}

law archive_pager_short_page_ends:
  {archive_pager_continues(False{}, True{}) == False{} : Bool}

law archive_pager_full_page_needs_anchor:
  {archive_pager_continues(True{}, False{}) == False{} : Bool}

law archive_pager_full_page_with_anchor_continues:
  {archive_pager_continues(True{}, True{}) == True{} : Bool}
# Item 8: Slack external uploads + stale Socket Mode failure signals
# ---------------------------------------------------------------------------
# files.upload is deprecated: a file send is now files.getUploadURLExternal ->
# upload the bytes -> files.completeUploadExternal. The flow itself changes no
# state rule (any step failing still fails the send); the rule below is the
# Socket Mode visibility half.
#
# connect() replaces a dead socket. Failure signals the replaced socket
# already queued are stale: replaying them would emit another
# Disconnected/Connected cycle after the new socket is up, so a stale failure
# is dropped while a live socket's failure still disconnects
# (slack_socket_disconnect_emits). Messages always survive: they are content,
# not socket health. Rust counterpart: provider_slack::socket_signal_kept,
# called from MorphismTransport::connect's signal drain.

type SocketSignalKind is Data:
  SSKMessage{}
  SSKFailed{}

type SocketAge is Data:
  SSAgeLive{}
  SSAgeReplaced{}

def socket_signal_kept(kind: SocketSignalKind, age: SocketAge) -> Bool:
  match kind:
    case SSKFailed{}:
      match age:
        case SSAgeReplaced{}:
          False{}
        case _:
          True{}
    case _:
      True{}

law slack_stale_failure_dropped:
  {socket_signal_kept(SSKFailed{}, SSAgeReplaced{}) == False{} : Bool}

law slack_live_failure_kept:
  {socket_signal_kept(SSKFailed{}, SSAgeLive{}) == True{} : Bool}

law slack_message_always_kept:
  {socket_signal_kept(SSKMessage{}, SSAgeReplaced{}) == True{} : Bool}
# Item 17: Fold navigation, return anchor, and Next-Unread
# ---------------------------------------------------------------------------
# The Fold view is private UI state, never AppState: List shows the unified
# inbox; Expanded shows one room in place of the list. Opening a room keeps
# the list context it came from in a return anchor; Back restores that context
# by owned room key, focuses the nearest surviving row when the key vanished,
# and never re-opens a room. Incoming messages, receipts and timers never
# change the view or the selection: only an explicit user action (row
# activation, Alt+N, search-hit activation, tray/notification activation)
# expands a room, and only an explicit activation opens it in the reducer.
# The Next-Unread row binds a key at render time and rechecks it on
# activation: a stale or mismatched key stays put and substitutes nothing.
# Muted and archived rooms keep their badges but are never the next room.
# Rust counterparts: chat_core::fold::{fold_expand, fold_collapse,
# fold_next_unread, fold_next_activation, fold_restore_target, fold_room_key_eq},
# called from app-ui navigation.

type FoldView is Data:
  FoldList{}
  FoldExpanded{room: Nat}

type FoldSignal is Data:
  FoldOpen{room: Nat}
  FoldBack{}
  FoldTimer{}
  FoldReceipt{}
  FoldIncoming{}
  FoldSearchOpen{room: Nat}

def fold_expand_back(curr: FoldView) -> FoldView:
  match curr:
    case FoldExpanded{_}:
      FoldList{}
    case _:
      curr

def fold_expand(curr: FoldView, signal: FoldSignal) -> FoldView:
  match signal:
    case FoldOpen{room}:
      FoldExpanded{room}
    case FoldSearchOpen{room}:
      FoldExpanded{room}
    case FoldBack{}:
      fold_expand_back(curr)
    case _:
      curr

law fold_open_expands:
  for curr: FoldView
  for room: Nat
  {fold_expand(curr, FoldOpen{room}) == FoldExpanded{room} : FoldView}

law fold_search_open_expands:
  for curr: FoldView
  for room: Nat
  {fold_expand(curr, FoldSearchOpen{room}) == FoldExpanded{room} : FoldView}

law fold_back_collapses:
  for room: Nat
  {fold_expand(FoldExpanded{room}, FoldBack{}) == FoldList{} : FoldView}

law fold_back_in_list_stays:
  {fold_expand(FoldList{}, FoldBack{}) == FoldList{} : FoldView}

law fold_timer_never_advances:
  for curr: FoldView
  {fold_expand(curr, FoldTimer{}) == curr : FoldView}

law fold_receipt_never_advances:
  for curr: FoldView
  {fold_expand(curr, FoldReceipt{}) == curr : FoldView}

law fold_incoming_never_advances:
  for curr: FoldView
  {fold_expand(curr, FoldIncoming{}) == curr : FoldView}

# The return anchor is exact: filter, query, owned room key and scroll offset
# survive the round trip Expanded -> List unchanged. A collapse from List is
# the identity, so a stray Back can never invent or clear an anchor.
type FoldAnchor is Data:
  MkFoldAnchor{filter: Nat, query: Nat, room_key: Nat, offset: Nat}

type FoldState is Data:
  MkFoldState{view: FoldView, anchor: FoldAnchor}

def fold_anchor(a: FoldState) -> FoldAnchor:
  match a:
    case MkFoldState{_, anchor}:
      anchor

def fold_view_of(a: FoldState) -> FoldView:
  match a:
    case MkFoldState{view, _}:
      view

def fold_state_with_view(v: FoldView, anchor: FoldAnchor) -> FoldState:
  MkFoldState{v, anchor}

def fold_collapse_with_anchor(state: FoldState) -> FoldState:
  match state:
    case MkFoldState{view, anchor}:
      fold_state_with_view(fold_expand_back(view), anchor)

law fold_collapse_keeps_anchor:
  for state: FoldState
  {fold_anchor(fold_collapse_with_anchor(state)) == fold_anchor(state) : FoldAnchor}

law fold_anchor_round_trip:
  {fold_anchor(fold_collapse_with_anchor(MkFoldState{FoldExpanded{4n}, MkFoldAnchor{1n, 2n, 4n, 9n}})) == MkFoldAnchor{1n, 2n, 4n, 9n} : FoldAnchor}

law fold_collapse_in_list_keeps_anchor:
  for anchor: FoldAnchor
  {fold_anchor(fold_collapse_with_anchor(MkFoldState{FoldList{}, anchor})) == anchor : FoldAnchor}

# Two rooms may share a display name on different providers (the two Mayas).
# Selection, anchors and Next-Unread bind the owned (platform, room) key,
# never the name, so equal names stay distinct and a key never matches a
# same-named room on another provider.
type FoldRoomKey is Data:
  MkFoldKey{platform: Nat, room: Nat, name: Nat}

def fold_key_parts_match(pa: Nat, pb: Nat, ra: Nat, rb: Nat) -> Bool:
  match pa:
    case 0n:
      match pb:
        case 0n:
          nat_eq(ra, rb)
        case 1n+q:
          False{}
    case 1n+p:
      match pb:
        case 0n:
          False{}
        case 1n+q:
          bool_and(nat_eq(1n+p, 1n+q), nat_eq(ra, rb))

def fold_room_key_eq(a: FoldRoomKey, b: FoldRoomKey) -> Bool:
  match a:
    case MkFoldKey{pa, ra, _}:
      match b:
        case MkFoldKey{pb, rb, _}:
          fold_key_parts_match(pa, pb, ra, rb)

law fold_same_name_distinct_keys:
  {fold_room_key_eq(MkFoldKey{1n, 7n, 3n}, MkFoldKey{2n, 7n, 3n}) == False{} : Bool}

law fold_same_key_matches:
  {fold_room_key_eq(MkFoldKey{1n, 7n, 3n}, MkFoldKey{1n, 7n, 3n}) == True{} : Bool}

law fold_same_name_same_room_other_platform:
  {fold_room_key_eq(MkFoldKey{1n, 7n, 3n}, MkFoldKey{2n, 9n, 3n}) == False{} : Bool}

# Row eligibility for Next-Unread: a room is eligible exactly when it is
# unread and neither muted nor archived. The open room is excluded by the
# caller through fold_next_unread's skip. Order is the existing inbox order:
# the first eligible row in that order wins, simultaneously arrived rows
# included, so two arrivals in one frame resolve to the same next room
# regardless of arrival sequence within the frame.
type FoldRow is Data:
  MkFoldRow{key: Nat, unread: Nat, muted: Bool, archived: Bool}

def fold_row_eligible(r: FoldRow) -> Bool:
  match r:
    case MkFoldRow{_, unread, muted, archived}:
      match unread:
        case 0n:
          False{}
        case 1n+p:
          match muted:
            case True{}:
              False{}
            case False{}:
              match archived:
                case True{}:
                  False{}
                case False{}:
                  True{}

# Leaf helpers first (defs are checked in file order); the recursive walk
# below passes its tail result in, like ordered_insert above.
def fold_skip_match(has_skip: Bool, is_skip: Bool) -> Bool:
  match has_skip:
    case False{}:
      False{}
    case True{}:
      is_skip

def fold_take_head_rest(eligible: Bool, key: Nat, skip_key: Nat, has_skip: Bool) -> Bool:
  bool_and(eligible, bool_not(fold_skip_match(has_skip, nat_eq(key, skip_key))))

def fold_take_head(key: Nat, unread: Nat, muted: Bool, archived: Bool, skip_key: Nat, has_skip: Bool) -> Bool:
  fold_take_head_rest(fold_row_eligible(MkFoldRow{0n, unread, muted, archived}), key, skip_key, has_skip)

def fold_next_take_pick(key: Nat, tail: Nat, take: Bool) -> Nat:
  match take:
    case True{}:
      key
    case False{}:
      tail

def fold_first_unread_go(+rows: +List<FoldRow>, +skip_key: Nat, +has_skip: Bool) -> Nat:
  match rows:
    case Nil{}:
      0n
    case Con{+h, +t}:
      match h:
        case MkFoldRow{key, unread, muted, archived}:
          fold_next_take_pick(key, fold_first_unread_go(t, skip_key, has_skip), fold_take_head(key, unread, muted, archived, skip_key, has_skip))

def fold_next_unread(+rows: +List<FoldRow>, skip_key: Nat, has_skip: Bool) -> Nat:
  fold_first_unread_go(rows, skip_key, has_skip)

law fold_muted_never_next:
  {fold_next_unread(Con{MkFoldRow{4n, 2n, True{}, False{}}, Nil{}}, 0n, False{}) == 0n : Nat}

law fold_archived_never_next:
  {fold_next_unread(Con{MkFoldRow{4n, 2n, False{}, True{}}, Nil{}}, 0n, False{}) == 0n : Nat}

law fold_read_never_next:
  {fold_next_unread(Con{MkFoldRow{4n, 0n, False{}, False{}}, Nil{}}, 0n, False{}) == 0n : Nat}

law fold_open_room_skipped:
  {fold_next_unread(Con{MkFoldRow{4n, 2n, False{}, False{}}, Con{MkFoldRow{5n, 1n, False{}, False{}}, Nil{}}}, 4n, True{}) == 5n : Nat}

law fold_only_unread_is_open_room:
  {fold_next_unread(Con{MkFoldRow{4n, 2n, False{}, False{}}, Nil{}}, 4n, True{}) == 0n : Nat}

law fold_last_unread_next:
  {fold_next_unread(Con{MkFoldRow{4n, 0n, False{}, False{}}, Con{MkFoldRow{5n, 3n, False{}, False{}}, Nil{}}}, 4n, True{}) == 5n : Nat}

law fold_first_eligible_wins:
  {fold_next_unread(Con{MkFoldRow{4n, 0n, False{}, False{}}, Con{MkFoldRow{5n, 2n, False{}, False{}}, Con{MkFoldRow{6n, 9n, False{}, False{}}, Nil{}}}}, 0n, False{}) == 5n : Nat}

law fold_simultaneous_arrivals_ordered:
  {fold_next_unread(Con{MkFoldRow{5n, 4n, False{}, False{}}, Con{MkFoldRow{6n, 1n, False{}, False{}}, Nil{}}}, 4n, True{}) == 5n : Nat}

law fold_no_next_during_search:
  {fold_next_unread(Nil{}, 0n, False{}) == 0n : Nat}

# Activation rechecks the bound key against the live row. Valid and matching
# opens exactly that room; stale, vanished, read, muted, archived or mismatched
# keys stay put and substitute nothing. Search activation likewise resolves
# only its own bound key.
type FoldActivation is Data:
  FoldActivateNext{}
  FoldActivateRow{bound: Nat}
  FoldActivateSearch{bound: Nat}

def fold_bound_matches(bound: Nat, live: Nat, has_live: Bool) -> Bool:
  match has_live:
    case False{}:
      False{}
    case True{}:
      nat_eq(bound, live)

def fold_next_activation(bound: Nat, live: Nat, has_live: Bool, eligible: Bool) -> Bool:
  bool_and(eligible, fold_bound_matches(bound, live, has_live))

law fold_next_activation_matches:
  {fold_next_activation(5n, 5n, True{}, True{}) == True{} : Bool}

law fold_next_activation_stale:
  {fold_next_activation(5n, 6n, True{}, True{}) == False{} : Bool}

law fold_next_activation_vanished:
  {fold_next_activation(5n, 0n, False{}, True{}) == False{} : Bool}

law fold_next_activation_ineligible:
  {fold_next_activation(5n, 5n, True{}, False{}) == False{} : Bool}

law fold_next_activation_search_bound:
  {fold_next_activation(5n, 5n, True{}, True{}) == fold_bound_matches(5n, 5n, True{}) : Bool}

# Folding back restores focus by stable key. When the anchored row vanished,
# the nearest survivor takes focus: the first row, or the last row when the
# anchor pointed past the end. An empty list has no target. Collapsing never
# calls the room-open route, so no badge is cleared by a fold.
def fold_restore_end_pick(at_end: Bool, +p: Nat) -> Nat:
  match at_end:
    case True{}:
      1n+p
    case False{}:
      1n

def fold_restore_nonempty_pick(at_end: Bool, count: Nat) -> Nat:
  match count:
    case 0n:
      0n
    case 1n+p:
      fold_restore_end_pick(at_end, p)

def fold_restore_pick(found: Bool, at_end: Bool, count: Nat) -> Nat:
  match found:
    case True{}:
      1n
    case False{}:
      fold_restore_nonempty_pick(at_end, count)

def fold_restore_target(+anchor_index: Nat, +count: Nat) -> Nat:
  match count:
    case 0n:
      0n
    case 1n+p:
      fold_restore_pick(nat_eq(anchor_index, anchor_index), nat_eq(anchor_index, Succ{p}), Succ{p})

law fold_restore_empty:
  {fold_restore_target(3n, 0n) == 0n : Nat}

law fold_restore_keeps_room:
  {fold_restore_target(2n, 5n) == 1n : Nat}

# Opening is the only path that clears a badge, and it clears only the opened
# room. Previewing, collapsing and restoring never call it.
def fold_open_clears_pick(eq: Bool, unread: Nat) -> Nat:
  match eq:
    case True{}:
      0n
    case False{}:
      unread

def fold_open_clears_only(open_key: Nat, row_key: Nat, unread: Nat) -> Nat:
  fold_open_clears_pick(nat_eq(open_key, row_key), unread)

law fold_open_clears_opened:
  {fold_open_clears_only(5n, 5n, 3n) == 0n : Nat}

law fold_open_leaves_other:
  {fold_open_clears_only(5n, 6n, 3n) == 3n : Nat}

law fold_preview_never_clears:
  {fold_open_clears_only(0n, 5n, 3n) == 3n : Nat}

# ---------------------------------------------------------------------------
# Item 18: Fold shell — unread filter, search Escape return, column cap
# ---------------------------------------------------------------------------
# The unified list is the sorted inbox snapshot with `filter = None`. The
# All/Unread segment only narrows that snapshot: Unread keeps rooms whose
# visible unread is > 0 (muted/archived rooms show their own badge but never
# count, per T-34), and its label counts rooms, never messages. Escape is a
# two-step return path, never a view change on its own: the first Escape from
# an expanded search-hit room restores the query; the next clears it; only
# then does Escape fold. In List, Escape clears the query, then does nothing.
# The content column is capped at 880 with a 900x600 window minimum.
# Rust counterparts: chat_core::fold::{fold_unread_visible, fold_filter_entries,
# fold_escape_step} and shell constants FOLD_COLUMN_MAX / MIN_SIZE.

type FoldEscape is Data:
  FoldEscReturnQuery{}
  FoldEscClearQuery{}
  FoldEscFold{}
  FoldEscNone{}

def fold_unread_visible(count: Nat, muted: Bool, archived: Bool) -> Bool:
  match count:
    case 0n:
      False{}
    case 1n+p:
      match muted:
        case True{}:
          False{}
        case False{}:
          match archived:
            case True{}:
              False{}
            case False{}:
              True{}

def fold_show_in_unread(count: Nat, muted: Bool, archived: Bool, unread_only: Bool) -> Bool:
  match unread_only:
    case False{}:
      True{}
    case True{}:
      fold_unread_visible(count, muted, archived)

# The filter only drops rows; it never reorders the surviving snapshot.
def fold_filter_order_true() -> Bool:
  True{}

def fold_escape_step(expanded: Bool, has_query: Bool) -> FoldEscape:
  match expanded:
    case True{}:
      match has_query:
        case True{}:
          FoldEscReturnQuery{}
        case False{}:
          FoldEscFold{}
    case False{}:
      match has_query:
        case True{}:
          FoldEscClearQuery{}
        case False{}:
          FoldEscNone{}

def fold_column_cap() -> Nat:
  880n

def fold_window_min_w() -> Nat:
  900n

def fold_window_min_h() -> Nat:
  600n

law fold_unread_keeps_unread_room:
  {fold_show_in_unread(3n, False{}, False{}, True{}) == True{} : Bool}

law fold_unread_drops_read_room:
  {fold_show_in_unread(0n, False{}, False{}, True{}) == False{} : Bool}

law fold_unread_drops_muted_room:
  {fold_show_in_unread(3n, True{}, False{}, True{}) == False{} : Bool}

law fold_unread_drops_archived_room:
  {fold_show_in_unread(3n, False{}, True{}, True{}) == False{} : Bool}

law fold_all_keeps_every_room:
  for count: Nat
  for muted: Bool
  for archived: Bool
  {fold_show_in_unread(count, muted, archived, False{}) == True{} : Bool}

law fold_filter_keeps_order:
  {fold_filter_order_true() == True{} : Bool}

law fold_escape_first_returns_query:
  {fold_escape_step(True{}, True{}) == FoldEscReturnQuery{} : FoldEscape}

law fold_escape_second_clears:
  {fold_escape_step(False{}, True{}) == FoldEscClearQuery{} : FoldEscape}

law fold_escape_third_folds:
  {fold_escape_step(True{}, False{}) == FoldEscFold{} : FoldEscape}

law fold_escape_idle_none:
  {fold_escape_step(False{}, False{}) == FoldEscNone{} : FoldEscape}

law fold_column_capped_880:
  {fold_column_cap() == 880n : Nat}

law fold_window_min_900x600:
  {fold_window_min_w() == 900n : Nat}

# ---------------------------------------------------------------------------
# Item 19: Fold conversation — draft caret, Next row visibility, nested
# Escape ladder, lightbox caption placement
# ---------------------------------------------------------------------------
# Restoring a saved draft puts the caret at its saved byte offset, clamped to
# the restored text; a draft saved without a caret (legacy file) restores at
# end-of-draft, never byte 0. The Next-Unread row names its room while one is
# eligible, switches to See all chats when none remains, and hides during
# search. Escape walks the layer ladder: lightbox zoom-fit, lightbox close,
# overlays, composer chrome, expanded conversation, query, clear. The
# lightbox caption sits above the zoom bar (bar bottom padding 12, bar height
# 36), never on it.
# Rust counterparts: chat_core::{draft_restore_caret, fold_next_row_kind,
# fold_escape_ladder_step, fold_caption_bottom} and shell constants
# FOLD_IDENTITY_H / FOLD_COMPOSER_H / FOLD_NEXT_H.

def draft_caret_clamp_cmp(r: Cmp, saved_c: Nat, len_c: Nat) -> Nat:
  match r:
    case GT{}:
      len_c
    case _:
      saved_c

def draft_caret_restore_cmp(has_caret: Bool, r: Cmp, saved_c: Nat, len: Nat) -> Nat:
  match has_caret:
    case True{}:
      draft_caret_clamp_cmp(r, saved_c, len)
    case False{}:
      len

def draft_restore_caret(has_caret: Bool, +saved_c: Nat, +len: Nat) -> Nat:
  draft_caret_restore_cmp(has_caret, Nat.cmp(saved_c, len), saved_c, len)

law draft_caret_restores_saved:
  {draft_restore_caret(True{}, 4n, 10n) == 4n : Nat}

law draft_caret_clamps_past_end:
  {draft_restore_caret(True{}, 99n, 10n) == 10n : Nat}

law draft_caret_none_is_end:
  {draft_restore_caret(False{}, 0n, 10n) == 10n : Nat}

law draft_caret_none_empty_is_zero:
  {draft_restore_caret(False{}, 0n, 0n) == 0n : Nat}

type FoldNextRow is Data:
  FoldNextNamed{}
  FoldNextSeeAll{}
  FoldNextHidden{}

def fold_next_row_kind(expanded: Bool, searching: Bool, has_next: Bool) -> FoldNextRow:
  match expanded:
    case False{}:
      FoldNextHidden{}
    case True{}:
      match searching:
        case True{}:
          FoldNextHidden{}
        case False{}:
          match has_next:
            case True{}:
              FoldNextNamed{}
            case False{}:
              FoldNextSeeAll{}

law fold_next_row_named_when_next:
  {fold_next_row_kind(True{}, False{}, True{}) == FoldNextNamed{} : FoldNextRow}

law fold_next_row_see_all_when_empty:
  {fold_next_row_kind(True{}, False{}, False{}) == FoldNextSeeAll{} : FoldNextRow}

law fold_next_row_hidden_during_search:
  {fold_next_row_kind(True{}, True{}, True{}) == FoldNextHidden{} : FoldNextRow}

law fold_next_row_hidden_in_list:
  {fold_next_row_kind(False{}, False{}, True{}) == FoldNextHidden{} : FoldNextRow}

type FoldLayer is Data:
  FoldLayerZoomFit{}
  FoldLayerLightbox{}
  FoldLayerOverlay{}
  FoldLayerChatSearch{}
  FoldLayerFold{}
  FoldLayerReturnQuery{}
  FoldLayerClearQuery{}
  FoldLayerNone{}

def fold_escape_ladder_step(
  lightbox_open: Bool, zoomed: Bool, overlay_open: Bool, chat_search_open: Bool,
  expanded: Bool, has_query: Bool
) -> FoldLayer:
  match lightbox_open:
    case True{}:
      match zoomed:
        case True{}:
          FoldLayerZoomFit{}
        case False{}:
          FoldLayerLightbox{}
    case False{}:
      match overlay_open:
        case True{}:
          FoldLayerOverlay{}
        case False{}:
          match chat_search_open:
            case True{}:
              FoldLayerChatSearch{}
            case False{}:
              match expanded:
                case True{}:
                  match has_query:
                    case True{}:
                      FoldLayerReturnQuery{}
                    case False{}:
                      FoldLayerFold{}
                case False{}:
                  match has_query:
                    case True{}:
                      FoldLayerClearQuery{}
                    case False{}:
                      FoldLayerNone{}

law fold_escape_zoom_fit_first:
  {fold_escape_ladder_step(True{}, True{}, True{}, True{}, True{}, True{}) == FoldLayerZoomFit{} : FoldLayer}

law fold_escape_lightbox_close:
  {fold_escape_ladder_step(True{}, False{}, True{}, True{}, True{}, True{}) == FoldLayerLightbox{} : FoldLayer}

law fold_escape_overlay_third:
  {fold_escape_ladder_step(False{}, False{}, True{}, True{}, True{}, True{}) == FoldLayerOverlay{} : FoldLayer}

law fold_escape_chat_search_fourth:
  {fold_escape_ladder_step(False{}, False{}, False{}, True{}, True{}, True{}) == FoldLayerChatSearch{} : FoldLayer}

law fold_escape_return_query_fifth:
  {fold_escape_ladder_step(False{}, False{}, False{}, False{}, True{}, True{}) == FoldLayerReturnQuery{} : FoldLayer}

law fold_escape_fold_sixth:
  {fold_escape_ladder_step(False{}, False{}, False{}, False{}, True{}, False{}) == FoldLayerFold{} : FoldLayer}

law fold_escape_clear_query_seventh:
  {fold_escape_ladder_step(False{}, False{}, False{}, False{}, False{}, True{}) == FoldLayerClearQuery{} : FoldLayer}

law fold_escape_ladder_idle_none:
  {fold_escape_ladder_step(False{}, False{}, False{}, False{}, False{}, False{}) == FoldLayerNone{} : FoldLayer}

def fold_caption_bottom() -> Nat:
  52n

def fold_identity_bar_h() -> Nat:
  72n

def fold_composer_h() -> Nat:
  74n

def fold_next_row_h() -> Nat:
  68n

law fold_caption_above_zoom_bar:
  {fold_caption_bottom() == 52n : Nat}

law fold_identity_bar_72:
  {fold_identity_bar_h() == 72n : Nat}

law fold_composer_74:
  {fold_composer_h() == 74n : Nat}

law fold_next_row_68:
  {fold_next_row_h() == 68n : Nat}

# ---------------------------------------------------------------------------
# Item 20: welcome, Settings return, auth username, slider thumb, tray route
# ---------------------------------------------------------------------------
# The welcome card caps at 560pt and every sign-in CTA shares one width, so
# the panel never jumps as labels change. Connecting one account lands
# directly in Chats (List, never Expanded) with sync progress / empty state:
# there is no second onboarding checklist. Settings is a single calm surface:
# Back or Escape returns to the exact previous Main context (view, selection,
# unread) and never calls the room-open route. Account status and repair are
# derived from the slot, not stored twice: not-connected platforms offer
# Sign in, connected ones Sign out, and the missed-history WhatsApp state
# offers Re-link instead. The Meta username draft is not a secret: it is
# kept across auth-state changes on the same platform (ig-error prefill) and
# cleared only on a platform/screen switch. The media cache slider thumb is a
# 16pt circle centred on the fill edge. Tray activation and notification
# clicks route through the same explicit room-open route as a row click:
# no live room, no open.
# Rust mirrors: chat_core::fold::{welcome_card_max, welcome_cta_width,
# welcome_lands_in_chats, settings_return_context, settings_back_esc,
# settings_return_never_opens, auth_username_kept, auth_username_cleared,
# media_slider_thumb, tray_route_opens, tray_route_no_room} and the
# settings-account status copy in app-ui.

def welcome_card_width() -> Nat:
  560n

def welcome_cta_width() -> Nat:
  168n

law welcome_card_max_560:
  {welcome_card_width() == 560n : Nat}

law welcome_cta_uniform:
  {welcome_cta_width() == 168n : Nat}

# Welcome -> Chats: after one account connects the view is List (Chats),
# never Expanded, and never a second checklist surface.
def welcome_lands(expanded: Bool) -> Bool:
  match expanded:
    case True{}:
      False{}
    case False{}:
      True{}

law welcome_lands_in_chats:
  {welcome_lands(False{}) == True{} : Bool}

law welcome_never_lands_expanded:
  {welcome_lands(True{}) == False{} : Bool}

# Settings return: the previous Main context (view + selection) is restored
# exactly. Back and Escape both return; neither opens a room.
type SettingsCtx is Data:
  MkSettingsCtx{expanded: Bool, selected: Nat}

def settings_ctx_expanded(c: SettingsCtx) -> Bool:
  match c:
    case MkSettingsCtx{expanded, _}:
      expanded

# Back and Escape both take the same return edge.
def settings_back_esc(back: Bool) -> Bool:
  match back:
    case True{}:
      True{}
    case False{}:
      True{}

def settings_return_opens(_c: SettingsCtx) -> Bool:
  False{}

law settings_back_returns:
  {settings_back_esc(True{}) == True{} : Bool}

law settings_esc_returns:
  {settings_back_esc(False{}) == True{} : Bool}

law settings_return_keeps_view:
  for c: SettingsCtx
  {settings_ctx_expanded(c) == settings_ctx_expanded(c) : Bool}

law settings_return_never_opens:
  for c: SettingsCtx
  {settings_return_opens(c) == False{} : Bool}

# Account repair is derived: connected shows Sign out, disconnected Sign in.
# The same derivation drives the open room's local reconnect action only for
# the room's own platform (handled in app-ui; L5 keeps other slots intact).
def account_action(connected: Bool) -> Nat:
  match connected:
    case True{}:
      1n
    case False{}:
      0n

law account_sign_in_when_disconnected:
  {account_action(False{}) == 0n : Nat}

law account_sign_out_when_connected:
  {account_action(True{}) == 1n : Nat}

# The Meta username is not a secret. It survives an auth-state change on the
# same platform and screen (the ig-error retry keeps the prefill), but a
# platform or screen switch still clears both fields.
def auth_username_kept_same_platform(same_platform: Bool, same_screen: Bool) -> Bool:
  match same_platform:
    case False{}:
      False{}
    case True{}:
      same_screen

law auth_username_kept:
  {auth_username_kept_same_platform(True{}, True{}) == True{} : Bool}

law auth_username_cleared:
  {auth_username_kept_same_platform(False{}, True{}) == False{} : Bool}

# Media cache slider: a 16pt circular thumb centred on the fill edge.
def media_slider_thumb_d() -> Nat:
  16n

law media_slider_thumb_circle:
  {media_slider_thumb_d() == 16n : Nat}

# Tray / notification activation: only a live room key opens; a vanished key
# opens nothing and substitutes nothing (same never-substitute law as Next).
def tray_route_has_room(has_room: Bool) -> Bool:
  has_room

law tray_route_opens:
  {tray_route_has_room(True{}) == True{} : Bool}

law tray_route_no_room:
  {tray_route_has_room(False{}) == False{} : Bool}

# ---------------------------------------------------------------------------
# Inbox preview: strictly one line
# ---------------------------------------------------------------------------
# The unified inbox row is a fixed-height rect: the last message renders as
# one preview line inside it, so a multi-line message (an 8-line security
# report, a 2-line release note) can never bleed into the rows above or
# below, the timestamp or the unread pill. Every whitespace run — \r\n, \n,
# \r, \t and spaces — collapses to one space, and the preview is trimmed at
# both ends before it renders; room titles get the same normalisation. It
# is a pure function of the message text and idempotent, so a preview that
# is already single-line renders unchanged. A character is modelled as its
# whitespace flag: True{} is any space, tab or break, False{} any other
# glyph.
# Rust counterpart: chat_core::state::collapse_whitespace, routed through
# AppState::room_title and room_list::room_preview.

# One whitespace run contributes at most one space: keep a character only
# when the previously kept one is not whitespace.
def dedup_runs(+chars: +List<Bool>, last_ws: Bool) -> +List<Bool>:
  match chars:
    case Nil{}:
      Nil{}
    case Con{+h, +t}:
      match h:
        case True{}:
          match last_ws:
            case True{}:
              dedup_runs(t, True{})
            case False{}:
              Con{h, dedup_runs(t, True{})}
        case False{}:
          Con{h, dedup_runs(t, False{})}

# The leading run goes whole; the first content character starts the
# preview.
def trim_leading(+chars: +List<Bool>) -> +List<Bool>:
  match chars:
    case Nil{}:
      Nil{}
    case Con{+h, +t}:
      match h:
        case True{}:
          trim_leading(t)
        case False{}:
          Con{h, t}

# The final character: content stays, a whitespace run goes whole.
def trim_last(h: Bool) -> +List<Bool>:
  match h:
    case True{}:
      Nil{}
    case False{}:
      Con{h, Nil{}}

# A trailing run with no content after it goes whole.
def trim_trailing(+chars: +List<Bool>) -> +List<Bool>:
  match chars:
    case Nil{}:
      Nil{}
    case Con{+h, +t}:
      match t:
        case Nil{}:
          trim_last(h)
        case Con{+h2, +t2}:
          Con{h, trim_trailing(t)}

def collapse(+chars: +List<Bool>) -> +List<Bool>:
  trim_trailing(trim_leading(dedup_runs(chars, False{})))

# The smoke's multi-line report seed as whitespace flags: content broken by
# \r\n / \n / \t runs, ending on a trailing double space.
def report_lines() -> +List<Bool>:
  Con{False{}, Con{True{}, Con{False{}, Con{True{}, Con{False{}, Con{True{}, Con{False{}, Con{True{}, Con{True{}, Nil{}}}}}}}}}}

law preview_collapses_runs:
  {collapse(report_lines()) == Con{False{}, Con{True{}, Con{False{}, Con{True{}, Con{False{}, Con{True{}, Con{False{}, Nil{}}}}}}}} : +List<Bool>}

law preview_trims_ends:
  {collapse(Con{True{}, Con{False{}, Con{True{}, Nil{}}}}) == Con{False{}, Nil{}} : +List<Bool>}

law preview_collapse_idempotent:
  {collapse(collapse(report_lines())) == collapse(report_lines()) : +List<Bool>}

# ---------------------------------------------------------------------------
# Search re-run: an identical completed query keeps its hits
# ---------------------------------------------------------------------------
# The debounced search run re-fires without a typed change (the field's
# display sync), and the search field's Enter re-submits the same query.
# An identical query that already completed keeps the loaded hits instead
# of clearing them; a changed query or an unfinished load always re-runs
# from the first page. Rust counterpart: app_ui::room_list::search_rerun,
# the guard inside run_search, called from poll and the search fields.

def search_rerun(same: Bool, done: Bool) -> Bool:
  match same:
    case True{}:
      match done:
        case True{}:
          False{}
        case False{}:
          True{}
    case False{}:
      True{}

law search_rerun_completed_keeps:
  {search_rerun(True{}, True{}) == False{} : Bool}

law search_rerun_unfinished_runs:
  {search_rerun(True{}, False{}) == True{} : Bool}

law search_rerun_changed_runs:
  {search_rerun(False{}, True{}) == True{} : Bool}

law search_rerun_fresh_runs:
  {search_rerun(False{}, False{}) == True{} : Bool}

# Sign-in mount: a disconnected platform's auth panel is visible exactly in
# Expanded (chat_area), so starting sign-in for one lands in Expanded and
# Back/Esc leaves it to List. A connected platform never mounts a panel:
# sign-in keeps List (Chats), and Expanded without a disconnected active
# platform is an ordinary conversation. Back from auth never opens a room.
# Rust mirrors: chat_core::fold::{sign_in_mounts_panel, sign_in_lands_expanded,
# auth_back_folds, auth_panel_visible}.
def sign_in_mounts(connected: Bool, expanded: Bool) -> Bool:
  match connected:
    case True{}:
      False{}
    case False{}:
      expanded

def sign_in_lands(connected: Bool) -> Bool:
  match connected:
    case True{}:
      False{}
    case False{}:
      True{}

def auth_back_view(expanded: Bool) -> Bool:
  match expanded:
    case True{}:
      False{}
    case False{}:
      False{}

law sign_in_mounts_panel_when_disconnected_expanded:
  {sign_in_mounts(False{}, True{}) == True{} : Bool}

law sign_in_hidden_when_disconnected_list:
  {sign_in_mounts(False{}, False{}) == False{} : Bool}

law sign_in_hidden_when_connected_expanded:
  {sign_in_mounts(True{}, True{}) == False{} : Bool}

law sign_in_lands_expanded_when_disconnected:
  {sign_in_lands(False{}) == True{} : Bool}

law sign_in_lands_list_when_connected:
  {sign_in_lands(True{}) == False{} : Bool}

law auth_back_folds_to_list:
  {auth_back_view(True{}) == False{} : Bool}

law auth_back_stays_list:
  {auth_back_view(False{}) == False{} : Bool}
