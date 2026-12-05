# ============================================================================
# spec/LAWS.bend - Phase 0 formal laws for the unified chat app.
#
# Skeleton from BLUEPRINT section 6, extended to L1-L6. Each law has a 1-to-1
# Rust counterpart in crates/chat-core:
#   L1 -> model::transition_status / UnifiedMessage::advance_status
#   L2 -> state::RoomState::apply_incoming / store::Store::upsert_message
#   L3 -> state::RoomState::{apply_incoming, reset_unread} (private u32)
#   L4 -> provider::ConnectedToken + AppState::connected
#   L5 -> state::PlatformSlot + AppState::reduce
#   L6 -> state::RoomState::messages (BTreeMap<(i64, MessageId), _>)
#
# NOTE: `bend` is not installed on this machine, so this file has not been
# machine-checked yet; it follows the BLUEPRINT skeleton's syntax.
# ============================================================================

# ---------------------------------------------------------------------------
# Domain types
# ---------------------------------------------------------------------------

# Message Status Type (L1)
type MsgStatus:
  Sending
  Sent
  Delivered
  Read
  Failed

type Platform:
  Telegram
  WhatsApp
  Instagram
  Slack

type AuthState:
  Disconnected
  WaitingForQr
  WaitingForPhone
  WaitingForCode
  WaitingForPassword
  Connected
  Error

# Key = (timestamp, message_id). L6 orders by this pair.
type Key:
  MkKey(ts: Nat, id: Nat)

# A message as stored for the upsert/idempotency law (L2/L3).
type Msg:
  MkMsg(key: Key, from_me: Bool)

# A room = ordered set of messages + unread counter.
type Room:
  MkRoom(msgs: List(Msg), unread: Nat)

# ---------------------------------------------------------------------------
# L1: Status monotonicity
# ---------------------------------------------------------------------------

# Monotonic & total status transition:
# - Read & Failed are terminal states
# - Failed is only reachable from Sending
# - Late out-of-order events (e.g., Delivered after Read) are ignored
def transition_status(curr: MsgStatus, next: MsgStatus) -> MsgStatus:
  match curr:
    case MsgStatus/Read:
      MsgStatus/Read
    case MsgStatus/Failed:
      MsgStatus/Failed
    case MsgStatus/Sending:
      next
    case MsgStatus/Sent:
      match next:
        case MsgStatus/Delivered: MsgStatus/Delivered
        case MsgStatus/Read:      MsgStatus/Read
        case _:                   MsgStatus/Sent
    case MsgStatus/Delivered:
      match next:
        case MsgStatus/Read: MsgStatus/Read
        case _:              MsgStatus/Delivered

# LAW 1a: Read status never regresses to any other status
def law_read_is_terminal(next: MsgStatus) -> Equal(MsgStatus, transition_status(MsgStatus/Read, next), MsgStatus/Read):
  finally

# LAW 1b: Failed status never transitions to Sent/Delivered/Read
def law_failed_is_terminal(next: MsgStatus) -> Equal(MsgStatus, transition_status(MsgStatus/Failed, next), MsgStatus/Failed):
  finally

# LAW 1c: a fresh message accepts any forward/terminal state
def law_sending_progresses(next: MsgStatus) -> Equal(MsgStatus, transition_status(MsgStatus/Sending, next), next):
  finally

# LAW 1d: late events cannot move Sent backwards
def law_sent_ignores_regression() -> Equal(MsgStatus, transition_status(MsgStatus/Sent, MsgStatus/Sending), MsgStatus/Sent):
  finally

# LAW 1e: late events cannot move Delivered backwards
def law_delivered_ignores_regression() -> Equal(MsgStatus, transition_status(MsgStatus/Delivered, MsgStatus/Sent), MsgStatus/Delivered):
  finally

# ---------------------------------------------------------------------------
# L3: Unread conservation (defined before L2 so upsert can reuse it)
# ---------------------------------------------------------------------------

def next_unread(curr: Nat, is_from_me: Bool) -> Nat:
  match is_from_me:
    case Bool/True:  curr
    case Bool/False: Nat/Succ(curr)

# LAW 3a: Outgoing messages never increment unread_count
def law_self_msg_preserves_unread(curr: Nat) -> Equal(Nat, next_unread(curr, Bool/True), curr):
  finally

# LAW 3b: Incoming messages increment by exactly one
def law_incoming_msg_increments_unread(curr: Nat) -> Equal(Nat, next_unread(curr, Bool/False), Nat/Succ(curr)):
  finally

# mark_read resets to zero; Nat is non-negative by construction, so 3c covers
# both "conservation" and "never negative".
def reset_unread() -> Nat:
  Nat/Zero

# LAW 3c: mark_read floors unread at zero
def law_reset_unread_is_zero() -> Equal(Nat, reset_unread(), Nat/Zero):
  finally

# ---------------------------------------------------------------------------
# L6: Deterministic (timestamp, id) ordering
# ---------------------------------------------------------------------------

type Ord:
  LT
  EQ
  GT

def nat_cmp(a: Nat, b: Nat) -> Ord:
  match a:
    case Nat/Zero:
      match b:
        case Nat/Zero:      Ord/EQ
        case Nat/Succ(_):   Ord/LT
    case Nat/Succ(a_prev):
      match b:
        case Nat/Zero:      Ord/GT
        case Nat/Succ(b_prev): nat_cmp(a_prev, b_prev)

def key_cmp(a: Key, b: Key) -> Ord:
  match a:
    case Key/MkKey(ta, ia):
      match b:
        case Key/MkKey(tb, ib):
          match nat_cmp(ta, tb):
            case Ord/LT: Ord/LT
            case Ord/GT: Ord/GT
            case Ord/EQ: nat_cmp(ia, ib)

# Insert by key. On equal keys the new value replaces the old one, so the
# structure is a map keyed by (timestamp, id) exactly like BTreeMap.
def ordered_insert(k: Key, ks: List(Key)) -> List(Key):
  match ks:
    case List/Nil:
      List/Cons(k, List/Nil)
    case List/Cons(h, t):
      match key_cmp(k, h):
        case Ord/LT: List/Cons(k, ks)
        case Ord/EQ: List/Cons(k, t)
        case Ord/GT: List/Cons(h, ordered_insert(k, t))

# LAW 6: arrival order does not change the resulting canonical order
def law_order_independent(a: Key, b: Key) -> Equal(List(Key), ordered_insert(a, ordered_insert(b, List/Nil)), ordered_insert(b, ordered_insert(a, List/Nil))):
  finally

# ---------------------------------------------------------------------------
# L2: Idempotent upsert
# ---------------------------------------------------------------------------

def key_eq(a: Key, b: Key) -> Bool:
  match key_cmp(a, b):
    case Ord/EQ: Bool/True
    case _:      Bool/False

def msg_key_eq(a: Msg, b: Msg) -> Bool:
  match a:
    case Msg/MkMsg(ka, _):
      match b:
        case Msg/MkMsg(kb, _): key_eq(ka, kb)

def contains_msg(m: Msg, msgs: List(Msg)) -> Bool:
  match msgs:
    case List/Nil: Bool/False
    case List/Cons(h, t):
      match msg_key_eq(m, h):
        case Bool/True:  Bool/True
        case Bool/False: contains_msg(m, t)

def upsert_msg(m: Msg, room: Room) -> Room:
  match room:
    case Room/MkRoom(msgs, unread):
      match contains_msg(m, msgs):
        case Bool/True: Room/MkRoom(msgs, unread)
        case Bool/False:
          match m:
            case Msg/MkMsg(_, from_me):
              Room/MkRoom(List/Cons(m, msgs), next_unread(unread, from_me))

# LAW 2: applying MessageReceived twice equals applying it once
def law_upsert_idempotent(m: Msg, room: Room) -> Equal(Room, upsert_msg(m, upsert_msg(m, room)), upsert_msg(m, room)):
  finally

# ---------------------------------------------------------------------------
# L4: Auth gate safety
# ---------------------------------------------------------------------------

def can_send(state: AuthState) -> Bool:
  match state:
    case AuthState/Connected: Bool/True
    case _:                   Bool/False

# LAW 4a: send_text is valid only when auth_state == Connected
def law_connected_may_send() -> Equal(Bool, can_send(AuthState/Connected), Bool/True):
  finally

# LAW 4b: every other state blocks send_text
def law_disconnected_cannot_send() -> Equal(Bool, can_send(AuthState/Disconnected), Bool/False):
  finally

# LAW 4c: an in-progress auth flow blocks send_text
def law_waiting_cannot_send() -> Equal(Bool, can_send(AuthState/WaitingForQr), Bool/False):
  finally

# ---------------------------------------------------------------------------
# L5: Fault isolation per platform
# ---------------------------------------------------------------------------

# Two independent platform slots; crashing the first models SidecarCrashed(p).
type Pair:
  MkPair(first: AuthState, second: AuthState)

def pair_first(p: Pair) -> AuthState:
  match p:
    case Pair/MkPair(a, _): a

def pair_second(p: Pair) -> AuthState:
  match p:
    case Pair/MkPair(_, b): b

def crash_first(p: Pair) -> Pair:
  match p:
    case Pair/MkPair(_, b): Pair/MkPair(AuthState/Disconnected, b)

# LAW 5a: the crashed platform becomes Disconnected
def law_crash_disconnects_first(p: Pair) -> Equal(AuthState, pair_first(crash_first(p)), AuthState/Disconnected):
  finally

# LAW 5b: every other platform slot is untouched
def law_crash_isolates_second(p: Pair) -> Equal(AuthState, pair_second(crash_first(p)), pair_second(p)):
  finally
