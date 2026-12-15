package main

// wa-sidecar is the thin Go process that speaks the NDJSON protocol in
// BLUEPRINT section 8B. It serves WhatsApp (whatsmeow) and Instagram DM /
// Messenger (messagix); the Start command's platform field selects the backend,
// and the Rust supervisor runs one process per platform. It reads one
// SidecarCommand per stdin line and writes one ProviderEvent per stdout line.
// Every log line goes to stderr so stdout stays a pure JSON channel. Session
// cookie values are never logged.
//
// Process lifecycle (BLUEPRINT 8C): this program exits as soon as stdin reaches
// EOF. That is the safety net on every OS for the case where the Rust parent
// died or closed the pipe. On Windows the parent also puts us in a Job Object
// with KILL_ON_JOB_CLOSE; on Linux the parent sets PR_SET_PDEATHSIG.

import (
	"bufio"
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/base64"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"github.com/rs/zerolog"
	"google.golang.org/protobuf/encoding/protojson"
	"google.golang.org/protobuf/proto"
	_ "modernc.org/sqlite"

	"go.mau.fi/mautrix-meta/pkg/instameow"
	"go.mau.fi/mautrix-meta/pkg/messagix"
	igcookies "go.mau.fi/mautrix-meta/pkg/messagix/cookies"
	"go.mau.fi/mautrix-meta/pkg/messagix/httpclient"
	igsocket "go.mau.fi/mautrix-meta/pkg/messagix/socket"
	"go.mau.fi/mautrix-meta/pkg/messagix/table"
	igtypes "go.mau.fi/mautrix-meta/pkg/messagix/types"
	"go.mau.fi/whatsmeow"
	waE2E "go.mau.fi/whatsmeow/proto/waE2E"
	waHistorySync "go.mau.fi/whatsmeow/proto/waHistorySync"
	waWeb "go.mau.fi/whatsmeow/proto/waWeb"
	"go.mau.fi/whatsmeow/store/sqlstore"
	"go.mau.fi/whatsmeow/types"
	"go.mau.fi/whatsmeow/types/events"
	waLog "go.mau.fi/whatsmeow/util/log"
	"maunium.net/go/mautrix/bridgev2"
)

// maxLineBytes mirrors MAX_IPC_LINE_BYTES on the Rust side (BLUEPRINT 7D).
const maxLineBytes = 1 * 1024 * 1024

const (
	platformWhatsApp  = "whats_app"
	platformInstagram = "instagram"
	platformMessenger = "messenger"
)

// SyncPhase values match chat_core::event::SyncPhase (serde snake_case).
const (
	syncConnecting = "connecting"
	syncSyncing    = "syncing"
	syncUpToDate   = "up_to_date"
	syncError      = "error"
)

// Longest text body sent for one history message. The IPC reader caps a whole
// line at 1 MiB; this leaves room for JSON and keeps a single huge body from
// being dropped as an oversized line.
const maxMessageTextBytes = 64 * 1024

// AuthState::Connected is gated on one of these detail markers, so a bare
// socket reconnect cannot grant a ConnectedToken before pairing or restore.
const (
	pairSignal     = "pair_success"
	restoredSignal = "restored_session"
)

// ---------------------------------------------------------------------------
// Wire types. These match the serde shapes in crates/chat-core/src/event.rs.
// ---------------------------------------------------------------------------

type sidecarCommand struct {
	Cmd           string  `json:"cmd"`
	Platform      string  `json:"platform,omitempty"`
	DataDir       string  `json:"data_dir,omitempty"`
	Cookies       string  `json:"cookies,omitempty"`
	FlowID        string  `json:"flow_id,omitempty"`
	Username      string  `json:"username,omitempty"`
	Password      string  `json:"password,omitempty"`
	Code          string  `json:"code,omitempty"`
	ReqID         string  `json:"req_id,omitempty"`
	RoomID        string  `json:"room_id,omitempty"`
	Text          string  `json:"text,omitempty"`
	ReplyTo       *string `json:"reply_to,omitempty"`
	Path          string  `json:"path,omitempty"`
	Typing        bool    `json:"typing"`
	MessageID     string  `json:"message_id,omitempty"`
	// Item 9: reaction fields. Sender is the target message's author JID
	// (empty = our own message); Present false clears the reaction.
	Sender  string `json:"sender,omitempty"`
	Emoji   string `json:"emoji,omitempty"`
	Present bool   `json:"present"`
	BeforeID      *string `json:"before_id,omitempty"`
	Limit         uint32  `json:"limit,omitempty"`
	Variant       string  `json:"variant,omitempty"`
	Dest          string  `json:"dest,omitempty"`
	Root          string  `json:"root,omitempty"`
	MaxBytes      uint64  `json:"max_bytes,omitempty"`
	DirectPath    string  `json:"direct_path,omitempty"`
	MediaKey      string  `json:"media_key,omitempty"`
	FileEncSHA256 string  `json:"file_enc_sha256,omitempty"`
	FileSHA256    string  `json:"file_sha256,omitempty"`
	FileLength    uint64  `json:"file_length,omitempty"`
	MediaType     string  `json:"media_type,omitempty"`
	Owner         string  `json:"owner,omitempty"`
	// T-33: seed the chat list from app-state contacts when the local store is
	// (almost) empty.
	SeedContacts bool `json:"seed_contacts,omitempty"`
}

type avatarRef struct {
	Platform string  `json:"platform"`
	Owner    string  `json:"owner"`
	Version  string  `json:"version"`
	URL      *string `json:"url,omitempty"`
}

type providerEvent struct {
	Type      string     `json:"type"`
	Platform  string     `json:"platform,omitempty"`
	State     string     `json:"state,omitempty"`
	Detail    *string    `json:"detail,omitempty"`
	Room      *room      `json:"room,omitempty"`
	Message   *message   `json:"message,omitempty"`
	RoomID    string     `json:"room_id,omitempty"`
	ReqID     string     `json:"req_id,omitempty"`
	Otid      string     `json:"otid,omitempty"`
	MessageID string     `json:"message_id,omitempty"`
	Status    string     `json:"status,omitempty"`
	// Item 9: reaction_changed carries the emoji and its target state.
	Emoji   string `json:"emoji,omitempty"`
	Present bool   `json:"present"`
	IsTyping  *bool      `json:"is_typing,omitempty"`
	Name      *string    `json:"name,omitempty"`
	Rows      uint32     `json:"rows,omitempty"`
	Cookies   string     `json:"cookies,omitempty"`
	FlowID    string     `json:"flow_id,omitempty"`
	Phase     string     `json:"phase,omitempty"`
	Done      uint32     `json:"done,omitempty"`
	Total     *uint32    `json:"total,omitempty"`
	Text      *string    `json:"text,omitempty"`
	FullName  *string    `json:"full_name,omitempty"`
	PushName  *string    `json:"push_name,omitempty"`
	Owner     string     `json:"owner,omitempty"`
	Avatar    *avatarRef `json:"avatar,omitempty"`
}

type room struct {
	ID       string `json:"id"`
	Platform string `json:"platform"`
	Name     string `json:"name"`
}

type message struct {
	Platform   string    `json:"platform"`
	RoomID     string    `json:"room_id"`
	ID         string    `json:"id"`
	Timestamp  int64     `json:"timestamp"`
	IsFromMe   bool      `json:"is_from_me"`
	SenderName string    `json:"sender_name,omitempty"`
	SenderID   string    `json:"sender_id,omitempty"`
	Content    any       `json:"content"`
	Status     string    `json:"status"`
	Media      *mediaRef `json:"media,omitempty"`
	// Otid is the offline threading id: messagix stamps it on the inserted
	// message, and the send ack carries the same value, so the app correlates
	// an own echo with its ack even when the ids differ.
	Otid string `json:"otid,omitempty"`
}

// mediaRef mirrors chat_core::MediaRef. Additive: an older Rust build ignores
// the `media` field; an older sidecar never sends it. Thumbnail is base64 so a
// JPEG preview rides inside one NDJSON line.
type mediaRef struct {
	Platform   string      `json:"platform"`
	RoomID     string      `json:"room_id"`
	MessageID  string      `json:"message_id"`
	Kind       string      `json:"kind"`
	Mime       string      `json:"mime,omitempty"`
	SizeBytes  uint64      `json:"size_bytes,omitempty"`
	Width      uint32      `json:"width,omitempty"`
	Height     uint32      `json:"height,omitempty"`
	DurationMS uint64      `json:"duration_ms,omitempty"`
	FileName   string      `json:"file_name,omitempty"`
	Thumbnail  string      `json:"thumbnail,omitempty"`
	Source     mediaSource `json:"source"`
}

type mediaSource struct {
	Kind          string `json:"kind"`
	Locator       string `json:"locator,omitempty"`
	URL           string `json:"url,omitempty"`
	DirectPath    string `json:"direct_path,omitempty"`
	MediaKey      string `json:"media_key,omitempty"`
	FileEncSHA256 string `json:"file_enc_sha256,omitempty"`
	FileSHA256    string `json:"file_sha256,omitempty"`
	FileLength    uint64 `json:"file_length,omitempty"`
	MediaType     string `json:"media_type,omitempty"`
}

// ---------------------------------------------------------------------------
// stderr-only logger
// ---------------------------------------------------------------------------

type stderrLogger struct {
	module string
	debug  bool
}

// personName keeps the two name sources apart.
type personName struct {
	full string
	push string
}

func (l stderrLogger) outputf(level, msg string, args ...any) {
	fmt.Fprintf(os.Stderr, "%s [%s] %s\n", level, l.module, fmt.Sprintf(msg, args...))
}

func (l stderrLogger) Errorf(msg string, args ...any) { l.outputf("ERROR", msg, args...) }
func (l stderrLogger) Warnf(msg string, args ...any)  { l.outputf("WARN", msg, args...) }
func (l stderrLogger) Infof(msg string, args ...any)  { l.outputf("INFO", msg, args...) }
func (l stderrLogger) Debugf(msg string, args ...any) {
	// Release builds are Info; debugging is explicit and opt-in.
	if l.debug {
		l.outputf("DEBUG", msg, args...)
	}
}
func (l stderrLogger) Sub(module string) waLog.Logger {
	return stderrLogger{module: l.module + "/" + module, debug: l.debug}
}

var logger = stderrLogger{
	module: "wa-sidecar",
	debug:  os.Getenv("CHATMUX_WA_DEBUG") == "1",
}

// messagix takes a zerolog logger. It writes to stderr only, so the app can
// never log cookie values or message bodies to the NDJSON stdout channel.
var igLogger = zerolog.New(os.Stderr).
	Level(zerolog.WarnLevel).
	With().
	Str("module", "ig-sidecar").
	Timestamp().
	Logger()

// ---------------------------------------------------------------------------
// stdout writer: one writer goroutine at a time, flushed per event
// ---------------------------------------------------------------------------

var (
	outMu     sync.Mutex
	outWriter = bufio.NewWriter(os.Stdout)
)

func emit(event providerEvent) {
	data, err := json.Marshal(event)
	if err != nil {
		logger.Errorf("encode event: %v", err)
		return
	}
	outMu.Lock()
	defer outMu.Unlock()
	if _, err := outWriter.Write(data); err != nil {
		logger.Errorf("write event: %v", err)
		return
	}
	if err := outWriter.WriteByte('\n'); err != nil {
		logger.Errorf("write event newline: %v", err)
		return
	}
	if err := outWriter.Flush(); err != nil {
		logger.Errorf("flush event: %v", err)
	}
}

func emitAuth(state string, detail *string) {
	emitAuthFor(platformWhatsApp, state, detail)
}

func emitAuthFor(platform, state string, detail *string) {
	emitAuthForFlow(platform, state, detail, "")
}

func emitAuthForFlow(platform, state string, detail *string, flowID string) {
	emit(providerEvent{
		Type:     "auth_changed",
		Platform: platform,
		State:    state,
		Detail:   detail,
		FlowID:   flowID,
	})
}

// emitSyncProgress reports one history-sync phase. WhatsApp reports a
// percentage (0..100), so total is 100 while syncing.
func emitSyncProgress(platform, phase string, done uint32, total *uint32) {
	if phase == "" {
		return
	}
	emit(providerEvent{
		Type:     "sync_progress",
		Platform: platform,
		Phase:    phase,
		Done:     done,
		Total:    total,
	})
}

// ---------------------------------------------------------------------------
// Sidecar state
// ---------------------------------------------------------------------------

type sidecarServer struct {
	mu        sync.Mutex
	client    *whatsmeow.Client
	container *sqlstore.Container
	cancel    context.CancelFunc
	started   bool

	// Meta backend (Instagram or Messenger): a separate client and process
	// from WhatsApp (L5).
	ig         *messagix.Client
	igCancel   context.CancelFunc
	igStarted  bool
	igUserID   int64
	igSequence atomic.Uint64
	platform   string
	// The in-progress password/2FA flow for this Meta process.
	meta *metaFlow

	// Human-readable names learned from app-state contacts, history pushes and
	// group metadata, keyed by JID. Full and push stay separate so a later push
	// never overwrites a full name; the UI resolves full > push > JID.
	names map[string]personName
	// History sync types already processed in this session. INITIAL_BOOTSTRAP
	// plus RECENT is the recent window; no later 100% progress is required.
	historyTypes map[waHistorySync.HistorySync_HistorySyncType]bool
	// True when this process started with an existing link. Only then is a
	// Connected a restore with no new history; a fresh pair still expects one.
	restoredAtStart bool
	// T-33: on-demand history requests, pending fetch settlements, rooms already
	// emitted and whether any HistorySync has ever been seen this session.
	lastInfo     map[string]types.MessageInfo
	pending      map[string]*historyFetch
	rooms        map[string]bool
	sawHistory   bool
	dataDir      string
	seedContacts bool
	appStateAt   time.Time
	lastFetch    map[string]time.Time
	fetchTimes   []time.Time
	fetchOnce    sync.Once
}

// metaFlow holds only the provider's own pending state. The username and
// password are used on the first request and never retained; codes are used
// once. Only the resulting cookies are emitted for encrypted persistence.
type metaFlow struct {
	mu           sync.Mutex
	id           string
	platform     string
	ctx          context.Context
	ig           *instameow.Client
	messenger    *messagix.Client
	challenge    string
	authPlatform bool
	cancel       context.CancelFunc
	stopped      bool
}

func (s *sidecarServer) start(cmd sidecarCommand) {
	switch cmd.Platform {
	case "", platformWhatsApp:
		s.startWhatsApp(cmd)
	case platformInstagram:
		s.startMeta(platformInstagram, cmd)
	case platformMessenger:
		s.startMeta(platformMessenger, cmd)
	default:
		logger.Warnf("ignoring start for unsupported platform %q", cmd.Platform)
	}
}

func (s *sidecarServer) startWhatsApp(cmd sidecarCommand) {
	s.mu.Lock()
	if s.started {
		s.mu.Unlock()
		return
	}
	s.platform = platformWhatsApp
	s.historyTypes = nil
	dataDir := cmd.DataDir
	if dataDir == "" {
		dataDir = filepath.Join(os.TempDir(), "chatmux-wa")
	}
	s.dataDir = dataDir
	s.seedContacts = cmd.SeedContacts
	if err := os.MkdirAll(dataDir, 0o700); err != nil {
		s.mu.Unlock()
		logger.Errorf("create data dir: %v", err)
		emitAuth("error", stringPtr("cannot create WhatsApp data dir: "+err.Error()))
		emitSyncProgress(platformWhatsApp, syncError, 0, nil)
		return
	}
	ctx, cancel := context.WithCancel(context.Background())
	dbPath := filepath.Join(dataDir, "whatsapp.db")
	container, err := sqlstore.New(ctx, "sqlite", "file:"+dbPath+"?_foreign_keys=on", logger.Sub("store"))
	if err != nil {
		cancel()
		s.mu.Unlock()
		logger.Errorf("open session store: %v", err)
		emitAuth("error", stringPtr("cannot open WhatsApp session store: "+err.Error()))
		emitSyncProgress(platformWhatsApp, syncError, 0, nil)
		return
	}
	device, err := container.GetFirstDevice(ctx)
	if err != nil {
		cancel()
		_ = container.Close()
		s.mu.Unlock()
		logger.Errorf("load device: %v", err)
		emitAuth("error", stringPtr("cannot load WhatsApp session: "+err.Error()))
		emitSyncProgress(platformWhatsApp, syncError, 0, nil)
		return
	}
	client := whatsmeow.NewClient(device, logger.Sub("client"))
	client.AddEventHandler(s.handleEvent)

	// Test-only switch used by sidecar_smoke: exercise Start/crash/restart and
	// the IPC bound without dialing WhatsApp. The app never sets this.
	if os.Getenv("CHATMUX_TEST_NO_NETWORK") == "1" {
		s.client = client
		s.container = container
		s.cancel = cancel
		s.started = true
		s.mu.Unlock()
		emitAuth("waiting_for_qr", nil)
		emitSyncProgress(platformWhatsApp, syncConnecting, 0, nil)
		switch os.Getenv("CHATMUX_TEST_FAKE_CONNECTED") {
		case "pair_success":
			emitAuth("connected", stringPtr(pairSignal))
		case "restored_session":
			emitAuth("connected", stringPtr(restoredSignal))
			total := uint32(100)
			emitSyncProgress(platformWhatsApp, syncUpToDate, total, &total)
		}
		s.runHistoryFixture()
		return
	}

	restored := client.Store.ID != nil
	if !restored {
		qrChannel, qrErr := client.GetQRChannel(ctx)
		if qrErr != nil {
			logger.Errorf("qr channel: %v", qrErr)
		} else {
			go s.handleQRChannel(qrChannel)
		}
		emitAuth("waiting_for_qr", nil)
	} else {
		emitAuth("connected", stringPtr(restoredSignal))
		total := uint32(100)
		emitSyncProgress(platformWhatsApp, syncUpToDate, total, &total)
	}

	s.restoredAtStart = restored
	s.client = client
	s.container = container
	s.cancel = cancel
	s.started = true
	s.startFetchWatchdog()
	s.mu.Unlock()

	emitSyncProgress(platformWhatsApp, syncConnecting, 0, nil)
	if err := client.Connect(); err != nil {
		logger.Errorf("connect: %v", err)
		emitAuth("error", stringPtr("WhatsApp connect failed: "+err.Error()))
		emitSyncProgress(platformWhatsApp, syncError, 0, nil)
	}
	if restored {
		go s.afterConnect()
	}
}

// ---------------------------------------------------------------------------
// Instagram backend (messagix), same process and NDJSON contract as WhatsApp
// ---------------------------------------------------------------------------

// parseCookieHeader accepts a pasted Cookie header (or newline-separated
// name=value pairs). Values are never logged.
func parseCookieHeader(raw string) map[igcookies.MetaCookieName]string {
	values := map[igcookies.MetaCookieName]string{}
	fields := strings.FieldsFunc(raw, func(r rune) bool {
		return r == ';' || r == '\n' || r == '\r'
	})
	for _, field := range fields {
		name, value, ok := strings.Cut(field, "=")
		if !ok {
			continue
		}
		name = strings.ToLower(strings.TrimSpace(name))
		value = strings.TrimSpace(value)
		if name == "" || value == "" {
			continue
		}
		values[igcookies.MetaCookieName(name)] = value
	}
	return values
}

func metaPlatformTypes(platform string) igtypes.Platform {
	if platform == platformMessenger {
		return igtypes.Messenger
	}
	return igtypes.Instagram
}

func (s *sidecarServer) startMeta(platform string, cmd sidecarCommand) {
	s.mu.Lock()
	stopFlow(s.meta)
	s.meta = nil
	if s.igStarted {
		// A live client owns the slot. A process that only emitted
		// WaitingForUsername/Error has no client yet, so a later Start with
		// pasted cookies may take over instead of being ignored.
		if s.ig != nil {
			s.mu.Unlock()
			return
		}
		s.igStarted = false
	}
	dataDir := cmd.DataDir
	if dataDir == "" {
		dataDir = filepath.Join(os.TempDir(), "chatmux-"+platform)
	}
	if err := os.MkdirAll(dataDir, 0o700); err != nil {
		s.mu.Unlock()
		logger.Errorf("create %s data dir: %v", platform, err)
		emitAuthFor(platform, "error", stringPtr("cannot create the data dir"))
		return
	}
	jar := &igcookies.Cookies{Platform: metaPlatformTypes(platform)}
	jar.UpdateValues(parseCookieHeader(cmd.Cookies))
	s.platform = platform
	s.igStarted = true
	s.mu.Unlock()
	if len(jar.GetMissingCookieNames()) > 0 {
		emitAuthFor(platform, "waiting_for_username", stringPtr("enter your username and password"))
		return
	}
	s.startMetaClient(platform, jar, "cookie_login", "")
}

// startMetaClient starts the real messagix socket after a cookie or password
// login. Test mode never dials Meta; with the fake-login env it still proves
// the Connected transition.
func (s *sidecarServer) startMetaClient(platform string, jar *igcookies.Cookies, detail, flowID string) {
	if os.Getenv("CHATMUX_TEST_NO_NETWORK") == "1" {
		if os.Getenv("CHATMUX_TEST_FAKE_LOGIN") == "1" {
			emitAuthForFlow(platform, "connected", stringPtr(detail), flowID)
			return
		}
		emitAuthForFlow(platform, "error", stringPtr("Meta network is disabled in tests"), flowID)
		return
	}
	ctx, cancel := context.WithCancel(context.Background())
	client := messagix.NewClient(jar, igLogger, &messagix.Config{})
	client.SetEventHandler(func(_ context.Context, evt any) {
		s.handleInstagramEvent(platform, evt)
	})
	s.mu.Lock()
	s.ig = client
	s.igCancel = cancel
	s.igUserID = jar.GetUserID()
	s.platform = platform
	s.igStarted = true
	s.mu.Unlock()

	go func() {
		if err := client.Connect(ctx); err != nil {
			logger.Errorf("%s connect: %v", platform, err)
			emitAuthForFlow(platform, "error", stringPtr("connect failed"), flowID)
			return
		}
		// L4: only a confirmed session may issue the ConnectedToken; a socket
		// that came up without valid cookies stays Error.
		if !client.IsAuthenticated() {
			emitAuthForFlow(platform, "error", stringPtr("the session cookies were rejected"), flowID)
			return
		}
		emitAuthForFlow(platform, "connected", stringPtr(detail), flowID)
		<-ctx.Done()
	}()
}

func (s *sidecarServer) handleInstagramEvent(platform string, raw any) {
	tbl, ok := raw.(*table.LSTable)
	if !ok || tbl == nil {
		return
	}
	for _, thread := range tbl.LSDeleteThenInsertThread {
		if thread == nil {
			continue
		}
		threadID := strconv.FormatInt(thread.ThreadKey, 10)
		name := thread.ThreadName
		if name == "" {
			name = threadID
		}
		emit(providerEvent{
			Type: "room_upserted",
			Room: &room{
				ID:       threadID,
				Platform: platform,
				Name:     name,
			},
		})
		if pic := firstNonEmpty(thread.ThreadPictureUrl, thread.ThreadPictureUrlFallback); pic != "" {
			emitAvatarURL(platform, threadID, pic)
		}
	}
	for _, thread := range tbl.LSUpdateOrInsertThread {
		if thread == nil {
			continue
		}
		threadID := strconv.FormatInt(thread.ThreadKey, 10)
		if pic := firstNonEmpty(thread.ThreadPictureUrl, thread.ThreadPictureUrlFallback); pic != "" {
			emitAvatarURL(platform, threadID, pic)
		}
	}
	for _, img := range tbl.LSSetThreadImageURL {
		if img == nil {
			continue
		}
		threadID := strconv.FormatInt(img.ThreadKey, 10)
		if pic := firstNonEmpty(img.ImageURL, img.ImageFallbackURL); pic != "" {
			emitAvatarURL(platform, threadID, pic)
		}
	}
	for _, cleared := range tbl.LSClearLocalThreadPictureUrl {
		if cleared == nil {
			continue
		}
		emit(providerEvent{
			Type:     "avatar_upserted",
			Platform: platform,
			Owner:    strconv.FormatInt(cleared.ThreadKey, 10),
			Avatar:   nil,
		})
	}
	for _, contact := range tbl.LSDeleteThenInsertContact {
		if contact == nil {
			continue
		}
		ownerID := strconv.FormatInt(contact.Id, 10)
		if pic := firstNonEmpty(contact.ProfilePictureUrl, contact.ProfilePictureFallbackUrl, contact.ProfilePictureLargeUrl); pic != "" {
			emitAvatarURL(platform, ownerID, pic)
		}
	}
	for _, contact := range tbl.LSVerifyContactRowExists {
		if contact == nil {
			continue
		}
		ownerID := strconv.FormatInt(contact.ContactId, 10)
		if pic := firstNonEmpty(contact.ProfilePictureUrl, contact.ProfilePictureFallbackUrl); pic != "" {
			emitAvatarURL(platform, ownerID, pic)
		}
	}
	// T-51: the echo join. A media message row carries no text; its attachment
	// is a separate LSInsertAttachment row keyed by the message id (the same
	// join mautrix/meta's WrappedMessage performs). Without it a sent file's
	// echo would degrade the ack row to "unsupported".
	attachments := attachmentsByMessage(tbl.LSInsertAttachment)
	for _, msg := range tbl.LSInsertMessage {
		if msg == nil {
			continue
		}
		s.emitInstagramMessage(platform, msg.ThreadKey, msg.TimestampMs, msg.MessageId, msg.SenderId, msg.Text, msg.OfflineThreadingId, attachments[msg.MessageId])
	}
	for _, msg := range tbl.LSDeleteThenInsertMessage {
		if msg == nil {
			continue
		}
		s.emitInstagramMessage(platform, msg.ThreadKey, msg.TimestampMs, msg.MessageId, msg.SenderId, msg.Text, msg.OfflineThreadingId, attachments[msg.MessageId])
	}
}

// attachmentsByMessage indexes attachment rows by their message id; the first
// row of a message wins (multi-attachment albums render one card today).
func attachmentsByMessage(rows []*table.LSInsertAttachment) map[string]*table.LSInsertAttachment {
	out := map[string]*table.LSInsertAttachment{}
	for _, att := range rows {
		if att == nil || att.MessageId == "" {
			continue
		}
		if _, exists := out[att.MessageId]; !exists {
			out[att.MessageId] = att
		}
	}
	return out
}

func (s *sidecarServer) emitInstagramMessage(
	platform string,
	threadKey, timestampMS int64,
	messageID string,
	senderID int64,
	text string,
	otid string,
	att *table.LSInsertAttachment,
) {
	if messageID == "" {
		return
	}
	s.mu.Lock()
	fromMe := s.igUserID != 0 && senderID == s.igUserID
	s.mu.Unlock()
	roomID := strconv.FormatInt(threadKey, 10)
	emit(providerEvent{
		Type: "room_upserted",
		Room: &room{ID: roomID, Platform: platform, Name: roomID},
	})
	content := metaMessageContent(text, att)
	status := "read"
	if fromMe {
		status = "sent"
	}
	var senderStr string
	if !fromMe && senderID != 0 {
		senderStr = strconv.FormatInt(senderID, 10)
	}
	emit(providerEvent{
		Type: "message_received",
		Message: &message{
			Platform:  platform,
			RoomID:    roomID,
			ID:        messageID,
			Timestamp: timestampMS,
			IsFromMe:  fromMe,
			SenderID:  senderStr,
			Content:   content,
			Status:    status,
			Otid:      otid,
		},
	})
}

func (s *sidecarServer) sendInstagramText(cmd sidecarCommand) {
	platform := s.activePlatform()
	s.mu.Lock()
	client := s.ig
	s.mu.Unlock()
	if client == nil {
		logger.Warnf("%s send_text before start", platform)
		return
	}
	threadID, err := strconv.ParseInt(cmd.RoomID, 10, 64)
	if err != nil {
		logger.Warnf("%s send_text bad room %q", platform, redactLog(cmd.RoomID))
		return
	}
	sequence := s.igSequence.Add(1)
	otid := time.Now().UnixMilli()*1000 + int64(sequence%1000)
	_, err = client.ExecuteTasks(context.Background(), &igsocket.SendMessageTask{
		ThreadId:         threadID,
		Otid:             otid,
		Source:           table.MESSENGER_INBOX_IN_THREAD,
		InitiatingSource: table.FACEBOOK_INBOX,
		SendType:         table.TEXT,
		SyncGroup:        1,
		Text:             cmd.Text,
	})
	if err != nil {
		logger.Errorf("%s send_text: %v", platform, err)
		// T-29: the failure carries the request id so the optimistic row is
		// marked Failed; the auth detail stays for the panel.
		emit(providerEvent{
			Type:      "message_status_updated",
			Platform:  platform,
			RoomID:    cmd.RoomID,
			MessageID: cmd.ReqID,
			Status:    "failed",
		})
		emitAuthFor(platform, "error", stringPtr("send failed"))
		return
	}
	emit(providerEvent{
		Type:     "send_ack",
		Platform: platform,
		RoomID:   cmd.RoomID,
		ReqID:    cmd.ReqID,
		// T-29 review round 2: the ack carries the otid so the echo (which
		// carries the REAL server id) can be correlated with it.
		Otid: strconv.FormatInt(otid, 10),
		Message: &message{
			Platform:  platform,
			RoomID:    cmd.RoomID,
			ID:        fmt.Sprintf("meta-%d", otid),
			Timestamp: time.Now().UnixMilli(),
			IsFromMe:  true,
			Content:   map[string]any{"text": cmd.Text},
			Status:    "sent",
		},
	})
}

// T-51: upload one file for Instagram DM / Messenger and send it as a media
// message. The pinned messagix has no document primitive: the Mercury upload
// endpoint returns an attachment FB id, and SendMessageTask with SendType
// MEDIA carries it (the same two-step path mautrix/meta's own bridge uses
// for image/video/audio/file on both platforms).
func (s *sidecarServer) sendInstagramFile(cmd sidecarCommand) {
	platform := s.activePlatform()
	s.mu.Lock()
	client := s.ig
	s.mu.Unlock()
	if client == nil {
		logger.Warnf("%s send_file before start", platform)
		return
	}
	threadID, err := strconv.ParseInt(cmd.RoomID, 10, 64)
	if err != nil {
		logger.Warnf("%s send_file bad room %q", platform, redactLog(cmd.RoomID))
		return
	}
	data, err := os.ReadFile(cmd.Path)
	if err != nil {
		logger.Errorf("send_file read %q: %v", cmd.Path, err)
		s.emitSendFailed(cmd)
		return
	}
	name := filepath.Base(cmd.Path)
	upload, err := client.GetHTTP().SendMercuryUploadRequest(context.Background(), threadID, &httpclient.MercuryUploadMedia{
		Filename:  name,
		MimeType:  http.DetectContentType(data),
		MediaData: data,
	})
	if err != nil || upload.Payload.RealMetadata == nil {
		logger.Errorf("%s send_file upload: %v", platform, err)
		s.emitSendFailed(cmd)
		return
	}
	attachmentID := upload.Payload.RealMetadata.GetFbId()
	if attachmentID == 0 {
		logger.Errorf("%s send_file upload: no attachment id", platform)
		s.emitSendFailed(cmd)
		return
	}
	sequence := s.igSequence.Add(1)
	otid := time.Now().UnixMilli()*1000 + int64(sequence%1000)
	_, err = client.ExecuteTasks(context.Background(), metaMediaTask(threadID, otid, attachmentID))
	if err != nil {
		logger.Errorf("%s send_file: %v", platform, err)
		s.emitSendFailed(cmd)
		emitAuthFor(platform, "error", stringPtr("send failed"))
		return
	}
	emit(providerEvent{
		Type:     "send_ack",
		Platform: platform,
		RoomID:   cmd.RoomID,
		ReqID:    cmd.ReqID,
		// Same correlation as sendInstagramText: the echo carries the otid.
		Otid: strconv.FormatInt(otid, 10),
		Message: &message{
			Platform:  platform,
			RoomID:    cmd.RoomID,
			ID:        fmt.Sprintf("meta-%d", otid),
			Timestamp: time.Now().UnixMilli(),
			IsFromMe:  true,
			Content:   map[string]any{"file": map[string]any{"name": name, "size": len(data), "path": cmd.Path}},
			Status:    "sent",
		},
	})
}

// metaMediaTask assembles the send task for one uploaded attachment: the
// pinned messagix sends media as a SendMessageTask with SendType MEDIA and
// the attachment's FB id, never as inline text.
func metaMediaTask(threadID, otid, attachmentID int64) *igsocket.SendMessageTask {
	return &igsocket.SendMessageTask{
		ThreadId:         threadID,
		Otid:             otid,
		Source:           table.MESSENGER_INBOX_IN_THREAD,
		InitiatingSource: table.FACEBOOK_INBOX,
		SendType:         table.MEDIA,
		SyncGroup:        1,
		AttachmentFBIds:  []int64{attachmentID},
	}
}

// metaMessageContent is the Instagram/Messenger echo content rule: text wins;
// with no text the attachment row decides (image, voice or file card); with
// neither, the message is unsupported.
func metaMessageContent(text string, att *table.LSInsertAttachment) any {
	if text != "" {
		return map[string]any{"text": text}
	}
	if att != nil {
		return metaAttachmentContent(att)
	}
	return "unsupported"
}

// metaAttachmentContent maps one attachment row to the Rust MessageContent
// shape. The model has no video variant, so a video rides as a file card
// (name + size); that is a model limit, not a messagix one.
func metaAttachmentContent(att *table.LSInsertAttachment) any {
	mime := firstNonEmpty(att.AttachmentMimeType, att.PlayableUrlMimeType)
	url := firstNonEmpty(att.PlayableUrl, att.PreviewUrl, att.ImageUrl)
	size := uint64(max(att.Filesize, 0))
	name := attachmentName(att, url)
	switch {
	case strings.HasPrefix(mime, "image/"):
		return map[string]any{"image": map[string]any{"url": url}}
	case strings.HasPrefix(mime, "audio/"):
		return map[string]any{"voice": map[string]any{"name": name, "size": size}}
	default:
		return map[string]any{"file": map[string]any{"name": name, "size": size}}
	}
}

// attachmentName is the display name of one attachment: its reported filename,
// else the URL's last path segment, else a generic label.
func attachmentName(att *table.LSInsertAttachment, url string) string {
	if name := strings.TrimSpace(att.Filename); name != "" {
		return name
	}
	if query := strings.IndexByte(url, '?'); query >= 0 {
		url = url[:query]
	}
	if idx := strings.LastIndexByte(url, '/'); idx >= 0 && idx+1 < len(url) {
		return url[idx+1:]
	}
	return "attachment"
}

func (s *sidecarServer) activePlatform() string {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.platform
}

func isMetaPlatform(platform string) bool {
	return platform == platformInstagram || platform == platformMessenger
}

func (s *sidecarServer) handleQRChannel(ch <-chan whatsmeow.QRChannelItem) {
	for item := range ch {
		switch item.Event {
		case whatsmeow.QRChannelEventCode:
			code := item.Code
			emitAuth("waiting_for_qr", &code)
		case whatsmeow.QRChannelSuccess.Event:
			emitAuth("connected", stringPtr(pairSignal))
		case whatsmeow.QRChannelTimeout.Event:
			emitAuth("disconnected", stringPtr("QR code timed out"))
		case whatsmeow.QRChannelEventError:
			text := "WhatsApp pairing failed"
			if item.Error != nil {
				text = item.Error.Error()
			}
			emitAuth("error", &text)
		case whatsmeow.QRChannelScannedWithoutMultidevice.Event:
			emitAuth("error", stringPtr("enable multi-device on the phone before scanning"))
		case whatsmeow.QRChannelClientOutdated.Event:
			emitAuth("error", stringPtr("WhatsApp client outdated"))
		}
	}
}

func (s *sidecarServer) handleEvent(raw any) {
	switch evt := raw.(type) {
	case *events.Connected:
		s.mu.Lock()
		paired := s.client != nil && s.client.Store.ID != nil
		restored := s.restoredAtStart
		s.mu.Unlock()
		emitSyncProgress(platformWhatsApp, syncConnecting, 0, nil)
		// Only a process that started with an existing link is a restore; a
		// Connected after a fresh pair still expects a history sync.
		if paired && restored {
			emitAuth("connected", stringPtr(restoredSignal))
			total := uint32(100)
			emitSyncProgress(platformWhatsApp, syncUpToDate, total, &total)
		}
		if paired {
			go s.afterConnect()
		}
	case *events.PairSuccess:
		emitAuth("connected", stringPtr(pairSignal))
		emitSyncProgress(platformWhatsApp, syncConnecting, 0, nil)
		go s.afterConnect()
	case *events.HistorySync:
		s.handleHistorySync(evt)
	case *events.AppStateSyncComplete:
		s.handleAppStateSyncComplete(evt)
	case *events.Contact:
		s.handleContact(evt)
	case *events.Pin:
		s.handlePin(evt)
	case *events.Mute:
		s.handleMute(evt)
	case *events.Archive:
		s.handleArchive(evt)
	case *events.PushName:
		s.rememberPushName(evt)
	case *events.GroupInfo:
		s.handleGroupInfo(evt)
	case *events.Picture:
		s.handlePictureUpdate(evt)
	case *events.Disconnected:
		emitAuth("disconnected", stringPtr("socket disconnected"))
	case *events.LoggedOut:
		emitAuth("disconnected", stringPtr("logged out"))
		emitSyncProgress(platformWhatsApp, syncError, 0, nil)
	case *events.Message:
		s.handleMessage(evt)
	case *events.Receipt:
		s.handleReceipt(evt)
	case *events.ChatPresence:
		typing := evt.State == types.ChatPresenceComposing
		emit(providerEvent{
			Type:     "typing",
			Platform: platformWhatsApp,
			RoomID:   evt.Chat.String(),
			IsTyping: &typing,
			Name:     stringPtr(s.senderName(evt.Sender, "", false)),
		})
	}
}

func (s *sidecarServer) handleMessage(evt *events.Message) {
	if evt.Message.GetProtocolMessage().GetAppStateSyncKeyShare() != nil {
		// T-33: new app-state keys arrived; retry a still-zero app state.
		go s.afterConnect()
	}
	chat := evt.Info.Chat.String()
	s.markRoom(chat)
	// Item 9: a reaction arrives as its own message event; decrypt it into a
	// reaction_changed event instead of an "unsupported" bubble.
	if evt.Message.GetEncReactionMessage() != nil || evt.Message.GetReactionMessage() != nil {
		go s.handleReaction(evt, chat)
		return
	}
	content := contentOf(evt.Message)
	// A room upsert is idempotent on the Rust side; send it so the first
	// message from a new chat creates the room.
	emit(providerEvent{
		Type: "room_upserted",
		Room: &room{
			ID:       chat,
			Platform: platformWhatsApp,
			Name:     s.roomName(evt.Info.Chat),
		},
	})
	status := "read"
	if evt.Info.IsFromMe {
		status = "delivered"
	}
	s.rememberInfo(evt.Info)
	emit(providerEvent{
		Type: "message_received",
		Message: &message{
			Platform:   platformWhatsApp,
			RoomID:     chat,
			ID:         string(evt.Info.ID),
			Timestamp:  evt.Info.Timestamp.UnixMilli(),
			IsFromMe:   evt.Info.IsFromMe,
			SenderName: s.senderName(evt.Info.Sender, evt.Info.PushName, evt.Info.IsFromMe),
			SenderID:   whatsappSenderID(evt.Info.Sender, evt.Info.IsFromMe),
			Content:    content,
			Status:     status,
			Media:      mediaOf(evt.Message, platformWhatsApp, chat, string(evt.Info.ID)),
		},
	})
}

// Item 9: a decrypted reaction event as a reaction_changed provider event.
// An empty reaction text removes the reaction (whatsmeow convention).
func (s *sidecarServer) handleReaction(evt *events.Message, chat string) {
	s.mu.Lock()
	client := s.client
	s.mu.Unlock()
	if client == nil {
		return
	}
	reaction := evt.Message.GetReactionMessage()
	if reaction == nil {
		ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
		defer cancel()
		decrypted, err := client.DecryptReaction(ctx, evt)
		if err != nil || decrypted == nil {
			logger.Debugf("reaction decrypt: %v", err)
			return
		}
		reaction = decrypted
	}
	if reaction.Key == nil {
		return
	}
	emoji := reaction.GetText()
	emit(providerEvent{
		Type:      "reaction_changed",
		Platform:  platformWhatsApp,
		RoomID:    chat,
		MessageID: reaction.Key.GetID(),
		Emoji:     emoji,
		Present:   emoji != "",
	})
}

// Item 9: set or clear one emoji reaction on a WhatsApp message. An empty
// reaction text removes the sender's reaction (whatsmeow convention).
func (s *sidecarServer) setReaction(cmd sidecarCommand) {
	s.mu.Lock()
	client := s.client
	s.mu.Unlock()
	if client == nil {
		logger.Warnf("set_reaction before start")
		return
	}
	chat, err := types.ParseJID(cmd.RoomID)
	if err != nil {
		logger.Warnf("set_reaction bad room %q: %v", redactLog(cmd.RoomID), err)
		return
	}
	sender := types.EmptyJID
	if cmd.Sender != "" {
		sender, err = types.ParseJID(cmd.Sender)
		if err != nil {
			logger.Warnf("set_reaction bad sender %q: %v", redactLog(cmd.Sender), err)
			return
		}
	}
	reaction := cmd.Emoji
	if !cmd.Present {
		reaction = ""
	}
	msg := client.BuildReaction(chat, sender, types.MessageID(cmd.MessageID), reaction)
	if _, err := client.SendMessage(context.Background(), chat, msg); err != nil {
		logger.Errorf("set_reaction: %v", err)
	}
}

func urlPathVersion(raw string) string {
	path := raw
	if idx := strings.IndexByte(raw, '?'); idx >= 0 {
		path = raw[:idx]
	}
	sum := sha256.Sum256([]byte(path))
	return hex.EncodeToString(sum[:8])
}

func emitAvatarURL(platform, owner, rawURL string) {
	if owner == "" || !strings.HasPrefix(rawURL, "https://") {
		return
	}
	urlCopy := rawURL
	emit(providerEvent{
		Type:     "avatar_upserted",
		Platform: platform,
		Owner:    owner,
		Avatar: &avatarRef{
			Platform: platform,
			Owner:    owner,
			Version:  urlPathVersion(rawURL),
			URL:      &urlCopy,
		},
	})
}

func whatsappSenderID(sender types.JID, isFromMe bool) string {
	if isFromMe || sender.IsEmpty() {
		return ""
	}
	return sender.ToNonAD().String()
}

func (s *sidecarServer) handlePictureUpdate(evt *events.Picture) {
	if evt == nil || evt.JID.IsEmpty() {
		return
	}
	jid := evt.JID.ToNonAD()
	if evt.Remove {
		emit(providerEvent{
			Type:     "avatar_upserted",
			Platform: platformWhatsApp,
			Owner:    jid.String(),
			Avatar:   nil,
		})
		return
	}
	go s.fetchWhatsAppAvatar(jid)
}

func (s *sidecarServer) fetchAvatar(cmd sidecarCommand) {
	if isMetaPlatform(s.activePlatform()) || cmd.Owner == "" {
		return
	}
	jid, err := types.ParseJID(cmd.Owner)
	if err != nil || jid.IsEmpty() {
		return
	}
	s.fetchWhatsAppAvatar(jid.ToNonAD())
}

func (s *sidecarServer) fetchWhatsAppAvatar(jid types.JID) {
	s.mu.Lock()
	client := s.client
	s.mu.Unlock()
	if client == nil || jid.IsEmpty() {
		return
	}
	ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
	defer cancel()
	info, err := client.GetProfilePictureInfo(ctx, jid, &whatsmeow.GetProfilePictureParams{
		Preview: true,
	})
	if errors.Is(err, whatsmeow.ErrProfilePictureNotSet) || errors.Is(err, whatsmeow.ErrProfilePictureUnauthorized) {
		emit(providerEvent{
			Type:     "avatar_upserted",
			Platform: platformWhatsApp,
			Owner:    jid.String(),
			Avatar:   nil,
		})
		return
	}
	if err != nil || info == nil || !strings.HasPrefix(info.URL, "https://") {
		return
	}
	version := info.ID
	if version == "" {
		version = urlPathVersion(info.URL)
	}
	urlCopy := info.URL
	emit(providerEvent{
		Type:     "avatar_upserted",
		Platform: platformWhatsApp,
		Owner:    jid.String(),
		Avatar: &avatarRef{
			Platform: platformWhatsApp,
			Owner:    jid.String(),
			Version:  version,
			URL:      &urlCopy,
		},
	})
}

var errMediaCap = errors.New("media exceeds the size cap")

// cappedFile wraps an *os.File without embedding it, so every write path
// (Write, WriteAt, and io.Copy's fallback to Write) is capped. Embedding
// *os.File would promote os.File.ReadFrom, which bypasses this counter.
type cappedFile struct {
	file     *os.File
	limit    int64
	written  int64
	exceeded bool
}

func (f *cappedFile) Read(p []byte) (int, error) {
	return f.file.Read(p)
}

func (f *cappedFile) Write(p []byte) (int, error) {
	pos, err := f.file.Seek(0, io.SeekCurrent)
	if err != nil {
		return 0, err
	}
	end := pos + int64(len(p))
	if end > f.limit {
		f.exceeded = true
		return 0, errMediaCap
	}
	n, err := f.file.Write(p)
	if end > f.written {
		f.written = end
	}
	return n, err
}

func (f *cappedFile) ReadAt(p []byte, off int64) (int, error) {
	return f.file.ReadAt(p, off)
}

func (f *cappedFile) WriteAt(p []byte, off int64) (int, error) {
	end := off + int64(len(p))
	if end > f.limit {
		f.exceeded = true
		return 0, errMediaCap
	}
	n, err := f.file.WriteAt(p, off)
	if end > f.written {
		f.written = end
	}
	return n, err
}

func (f *cappedFile) Seek(offset int64, whence int) (int64, error) {
	return f.file.Seek(offset, whence)
}

func (f *cappedFile) Truncate(size int64) error {
	if size > f.limit {
		f.exceeded = true
		return errMediaCap
	}
	return f.file.Truncate(size)
}

func (f *cappedFile) Stat() (os.FileInfo, error) {
	return f.file.Stat()
}

// mediaCapCheck exercises the real cappedFile through io.Copy (the path that
// bypassed the old embedded-file version) and asserts an over-cap body aborts
// with no destination file. Run with CHATMUX_TEST_MEDIA_CAP=1.
func mediaCapCheck() {
	dir, err := os.MkdirTemp("", "chatmux-media-cap-")
	if err != nil {
		fmt.Fprintln(os.Stderr, "MEDIA CAP FAIL:", err)
		os.Exit(1)
	}
	defer os.RemoveAll(dir)
	dest := filepath.Join(dir, "out.bin")
	file, err := os.OpenFile(dest, os.O_CREATE|os.O_EXCL|os.O_WRONLY, 0o600)
	if err != nil {
		fmt.Fprintln(os.Stderr, "MEDIA CAP FAIL:", err)
		os.Exit(1)
	}
	capped := &cappedFile{file: file, limit: 8}
	_, copyErr := io.Copy(capped, strings.NewReader("0123456789abcdef"))
	_ = file.Close()
	if copyErr == nil || !capped.exceeded {
		fmt.Fprintln(os.Stderr, "MEDIA CAP FAIL: over-cap body was not rejected")
		os.Exit(1)
	}
	_ = os.Remove(dest)
	if _, statErr := os.Stat(dest); !os.IsNotExist(statErr) {
		fmt.Fprintln(os.Stderr, "MEDIA CAP FAIL: destination survived")
		os.Exit(1)
	}
	fmt.Println("MEDIA CAP OK")
	os.Exit(0)
}

// metaUploadCheck exercises the Instagram/Messenger upload protocol without
// dialing Meta: the media send task must carry the uploaded attachment id
// with SendType MEDIA, and the echo join must map attachment rows to the
// Rust content shapes (image, voice, file; text wins; nothing is unsupported).
// Run with CHATMUX_TEST_META_UPLOAD=1.
func metaUploadCheck() {
	fail := func(format string, args ...any) {
		fmt.Fprintf(os.Stderr, "META UPLOAD FAIL: "+format+"\n", args...)
		os.Exit(1)
	}
	assertJSON := func(got any, want string) {
		data, err := json.Marshal(got)
		if err != nil || string(data) != want {
			fail("content %s, want %s (err %v)", data, want, err)
		}
	}
	task := metaMediaTask(7, 99, 123)
	if task.SendType != table.MEDIA || task.ThreadId != 7 || task.Otid != 99 ||
		len(task.AttachmentFBIds) != 1 || task.AttachmentFBIds[0] != 123 {
		fail("media task does not carry the attachment id: %+v", task)
	}
	image := &table.LSInsertAttachment{
		MessageId:          "m1",
		AttachmentMimeType: "image/jpeg",
		PlayableUrl:        "https://example.invalid/a.jpg?e=1",
	}
	assertJSON(metaMessageContent("hi", image), `{"text":"hi"}`)
	assertJSON(metaMessageContent("", image), `{"image":{"url":"https://example.invalid/a.jpg?e=1"}}`)
	voice := &table.LSInsertAttachment{
		MessageId:          "m2",
		AttachmentMimeType: "audio/ogg",
		Filename:           "v.ogg",
		Filesize:           7,
	}
	assertJSON(metaMessageContent("", voice), `{"voice":{"name":"v.ogg","size":7}}`)
	pdf := &table.LSInsertAttachment{MessageId: "m3", AttachmentMimeType: "application/pdf", Filesize: 12}
	assertJSON(metaMessageContent("", pdf), `{"file":{"name":"attachment","size":12}}`)
	unnamed := &table.LSInsertAttachment{
		MessageId:          "m4",
		AttachmentMimeType: "application/pdf",
		PlayableUrl:        "https://example.invalid/report.pdf?e=1",
		Filesize:           3,
	}
	assertJSON(metaMessageContent("", unnamed), `{"file":{"name":"report.pdf","size":3}}`)
	assertJSON(metaMessageContent("", nil), `"unsupported"`)
	fmt.Println("META UPLOAD OK")
	os.Exit(0)
}

// resolveCacheDest canonicalizes the cache root and refuses any destination
// whose real parent is outside it. A simple filename is required, so `..` and
// separators cannot reach a sibling directory.
func resolveCacheDest(root, dest string) (string, error) {
	if root == "" || dest == "" {
		return "", errors.New("empty cache root or destination")
	}
	rootAbs, err := filepath.Abs(root)
	if err != nil {
		return "", err
	}
	rootReal, err := filepath.EvalSymlinks(rootAbs)
	if err != nil {
		return "", err
	}
	destAbs, err := filepath.Abs(dest)
	if err != nil {
		return "", err
	}
	dirReal, err := filepath.EvalSymlinks(filepath.Dir(destAbs))
	if err != nil {
		return "", err
	}
	if dirReal != rootReal && !strings.HasPrefix(dirReal, rootReal+string(os.PathSeparator)) {
		return "", errors.New("destination escapes the cache root")
	}
	name := filepath.Base(destAbs)
	if name == "" || name == "." || name == ".." || strings.ContainsAny(name, `/\`) {
		return "", errors.New("invalid cache filename")
	}
	return filepath.Join(dirReal, name), nil
}

// downloadMedia decrypts and streams one attachment into the cache's temp
// path using only the persisted MediaRef fields. The write is atomic
// (tmp + rename), so a cap failure never publishes a partial file.
func (s *sidecarServer) downloadMedia(cmd sidecarCommand) {
	if cmd.MaxBytes == 0 || cmd.DirectPath == "" || cmd.MediaKey == "" {
		logger.Warnf("download_media missing path, media key or byte cap")
		return
	}
	if cmd.FileLength > cmd.MaxBytes {
		logger.Warnf("download_media: advertised size %d exceeds cap %d", cmd.FileLength, cmd.MaxBytes)
		return
	}
	dest, err := resolveCacheDest(cmd.Root, cmd.Dest)
	if err != nil {
		logger.Warnf("download_media rejected: %v", err)
		return
	}
	client := s.client
	if client == nil {
		logger.Warnf("download_media before start")
		return
	}
	mediaKey, err := base64.StdEncoding.DecodeString(cmd.MediaKey)
	if err != nil {
		logger.Warnf("download_media: bad media key")
		return
	}
	encHash, err := decodeOptionalHash(cmd.FileEncSHA256)
	if err != nil {
		logger.Warnf("download_media: bad encrypted hash")
		return
	}
	fileHash, err := decodeOptionalHash(cmd.FileSHA256)
	if err != nil {
		logger.Warnf("download_media: bad file hash")
		return
	}
	mediaType := mediaTypeFromKind(cmd.MediaType)
	if mediaType == "" {
		logger.Warnf("download_media: unknown media type %q", cmd.MediaType)
		return
	}
	tmp := dest + ".go-tmp"
	_ = os.Remove(tmp)
	_ = os.Remove(dest)
	file, err := os.OpenFile(tmp, os.O_CREATE|os.O_EXCL|os.O_WRONLY, 0o600)
	if err != nil {
		logger.Warnf("download_media create: %v", err)
		return
	}
	capped := &cappedFile{file: file, limit: int64(cmd.MaxBytes)}
	downloadErr := client.DownloadMediaWithPathToFile(
		context.Background(),
		cmd.DirectPath,
		encHash,
		fileHash,
		mediaKey,
		mediaType,
		"",
		false,
		capped,
	)
	closeErr := file.Close()
	if downloadErr != nil || capped.exceeded || closeErr != nil {
		_ = os.Remove(tmp)
		logger.Warnf("download_media: %v (exceeded=%t)", downloadErr, capped.exceeded)
		return
	}
	if err := os.Rename(tmp, dest); err != nil {
		_ = os.Remove(tmp)
		logger.Warnf("download_media rename: %v", err)
	}
}

func decodeOptionalHash(encoded string) ([]byte, error) {
	if encoded == "" {
		return nil, nil
	}
	return base64.StdEncoding.DecodeString(encoded)
}

func mediaTypeFromKind(kind string) whatsmeow.MediaType {
	switch kind {
	case "image":
		return whatsmeow.MediaImage
	case "video":
		return whatsmeow.MediaVideo
	case "audio", "voice":
		return whatsmeow.MediaAudio
	case "document", "file":
		return whatsmeow.MediaDocument
	case "sticker":
		return whatsmeow.MediaImage
	default:
		return ""
	}
}

func (s *sidecarServer) handleReceipt(evt *events.Receipt) {
	status := "delivered"
	if evt.Type == types.ReceiptTypeRead || evt.Type == types.ReceiptTypeReadSelf {
		status = "read"
	}
	for _, id := range evt.MessageIDs {
		emit(providerEvent{
			Type:      "message_status_updated",
			Platform:  platformWhatsApp,
			RoomID:    evt.Chat.String(),
			MessageID: string(id),
			Status:    status,
		})
	}
}

// ---------------------------------------------------------------------------
// History sync: rooms, human names, sender labels, progress
// ---------------------------------------------------------------------------

// rememberName records a push-style name (group subject, history push name).
// Full app-state names use rememberFullName. Empty values are ignored.
func (s *sidecarServer) rememberName(jid, name string) {
	jid = strings.TrimSpace(jid)
	name = strings.TrimSpace(name)
	if jid == "" || name == "" {
		return
	}
	s.mu.Lock()
	if s.names == nil {
		s.names = make(map[string]personName)
	}
	entry := s.names[jid]
	// A newer push name replaces the previous push name; the full name is a
	// separate field and stays intact (full > push at read time).
	entry.push = name
	s.names[jid] = entry
	s.mu.Unlock()
}

// rememberFullName records a contact full name from app state. It never
// erases an existing full name with an empty value.
func (s *sidecarServer) rememberFullName(jid, name string) {
	jid = strings.TrimSpace(jid)
	name = strings.TrimSpace(name)
	if jid == "" || name == "" {
		return
	}
	s.mu.Lock()
	if s.names == nil {
		s.names = make(map[string]personName)
	}
	entry := s.names[jid]
	entry.full = name
	s.names[jid] = entry
	s.mu.Unlock()
}

// cachedName returns a previously learned name, then falls back to whatsmeow's
// contact store. full > push > JID is resolved at read time.
func (s *sidecarServer) cachedName(jid types.JID) string {
	if jid.IsEmpty() {
		return ""
	}
	s.mu.Lock()
	entry := s.names[jid.String()]
	client := s.client
	s.mu.Unlock()
	if entry.full != "" || entry.push != "" {
		return preferredName(entry.full, entry.push, "")
	}
	if client == nil || client.Store == nil || client.Store.Contacts == nil {
		return ""
	}
	ctx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
	defer cancel()
	info, err := client.Store.Contacts.GetContact(ctx, jid)
	if err != nil || !info.Found {
		return ""
	}
	full := firstNonEmpty(info.FullName, info.BusinessName)
	push := firstNonEmpty(info.FirstName, info.PushName)
	if full != "" {
		s.rememberFullName(jid.String(), full)
	}
	if push != "" {
		s.rememberName(jid.String(), push)
	}
	return preferredName(full, push, "")
}

// formatJIDName is the last-resort label. It never returns a raw JID.
func formatJIDName(jid types.JID) string {
	if jid.IsEmpty() {
		return "Unknown"
	}
	switch jid.Server {
	case types.GroupServer:
		return "Group"
	case types.NewsletterServer:
		return "Channel"
	case types.BroadcastServer:
		return "Broadcast"
	}
	user := strings.TrimSpace(jid.User)
	if user == "" {
		return "Chat"
	}
	if jid.Server == types.DefaultUserServer || jid.Server == types.HiddenUserServer {
		if strings.HasPrefix(user, "+") {
			return user
		}
		return "+" + user
	}
	return user
}

// roomName is the only title the UI sees: group subject first, then a contact's
// full/push name, then a formatted phone (never a raw JID).
func (s *sidecarServer) roomName(chat types.JID) string {
	if name := s.cachedName(chat); name != "" {
		return name
	}
	if chat.Server == types.GroupServer {
		return "Group"
	}
	return formatJIDName(chat)
}

// senderName labels one message. Our own sends are "You"; group participants
// and DM contacts resolve to a human name or a formatted phone.
func (s *sidecarServer) senderName(sender types.JID, pushName string, fromMe bool) string {
	if fromMe {
		return "You"
	}
	if name := s.cachedName(sender); name != "" {
		return name
	}
	if name := strings.TrimSpace(pushName); name != "" {
		s.rememberName(sender.String(), name)
		return name
	}
	return formatJIDName(sender)
}

func (s *sidecarServer) persistPushName(rawJID, name string) {
	jid, err := types.ParseJID(rawJID)
	if err != nil {
		return
	}
	s.mu.Lock()
	client := s.client
	s.mu.Unlock()
	if client == nil || client.Store == nil || client.Store.Contacts == nil {
		return
	}
	ctx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
	defer cancel()
	if _, _, err := client.Store.Contacts.PutPushName(ctx, jid, name); err != nil {
		logger.Warnf("store push name: %v", err)
	}
}

func (s *sidecarServer) persistContactName(rawJID, first, full string) {
	jid, err := types.ParseJID(rawJID)
	if err != nil {
		return
	}
	s.mu.Lock()
	client := s.client
	s.mu.Unlock()
	if client == nil || client.Store == nil || client.Store.Contacts == nil {
		return
	}
	ctx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
	defer cancel()
	if err := client.Store.Contacts.PutContactName(ctx, jid, first, full); err != nil {
		logger.Warnf("store contact name: %v", err)
	}
}

func (s *sidecarServer) rememberPushName(evt *events.PushName) {
	name := strings.TrimSpace(evt.NewPushName)
	if name == "" {
		return
	}
	s.rememberName(evt.JID.String(), name)
	if !evt.JIDAlt.IsEmpty() {
		s.rememberName(evt.JIDAlt.String(), name)
	}
	s.persistPushName(evt.JID.String(), name)
}

func (s *sidecarServer) handleGroupInfo(evt *events.GroupInfo) {
	if evt == nil || evt.Name == nil {
		return
	}
	name := strings.TrimSpace(evt.Name.Name)
	if name == "" {
		return
	}
	s.rememberName(evt.JID.String(), name)
	emit(providerEvent{
		Type: "room_upserted",
		Room: &room{ID: evt.JID.String(), Platform: platformWhatsApp, Name: name},
	})
}

// handleHistorySync turns one downloaded HistorySync blob into the same
// room_upserted / message_received events as live traffic, plus progress. It
// walks conversations and messages one at a time and emits immediately, so a
// large sync is not accumulated in RAM on this side; the Rust reader's bounded
// channel and the stdout pipe provide backpressure. Historical timestamps stay
// in the past, so the existing live watermark treats them as backfill (no
// unread, no toast) and SQLite pages them in.
func (s *sidecarServer) handleHistorySync(evt *events.HistorySync) {
	if evt == nil || evt.Data == nil {
		emitSyncProgress(platformWhatsApp, syncError, 0, nil)
		return
	}
	data := evt.Data
	s.mu.Lock()
	s.sawHistory = true
	s.mu.Unlock()
	// Learn names first so both room titles and sender labels are human.
	for _, push := range data.GetPushnames() {
		name := strings.TrimSpace(push.GetPushname())
		if name == "" {
			continue
		}
		s.rememberName(push.GetID(), name)
		s.persistPushName(push.GetID(), name)
	}
	for _, contact := range data.GetInlineContacts() {
		full := strings.TrimSpace(contact.GetFullName())
		push := firstNonEmpty(contact.GetFirstName(), contact.GetUsername())
		if full == "" && push == "" {
			continue
		}
		if full != "" {
			s.rememberFullName(contact.GetPnJID(), full)
			s.rememberFullName(contact.GetLidJID(), full)
		}
		if push != "" {
			s.rememberName(contact.GetPnJID(), push)
			s.rememberName(contact.GetLidJID(), push)
		}
		s.persistContactName(contact.GetPnJID(), contact.GetFirstName(), full)
		s.emitContact(contact.GetPnJID(), full, push)
	}

	done := data.GetProgress()
	if evt.Notification != nil && evt.Notification.GetProgress() > done {
		done = evt.Notification.GetProgress()
	}
	total := uint32(100)
	emitSyncProgress(platformWhatsApp, syncSyncing, done, &total)
	for _, conv := range data.GetConversations() {
		s.handleHistoryConversation(conv)
	}
	if data.GetSyncType() == waHistorySync.HistorySync_ON_DEMAND {
		s.settleOnDemand(data)
	}
	s.markHistoryType(data.GetSyncType())
	if done >= total || s.historyComplete() {
		emitSyncProgress(platformWhatsApp, syncUpToDate, total, &total)
	}
}

// markHistoryType records one completed chunk type. PUSH_NAME and older FULL
// chunks do not complete the recent window.
func (s *sidecarServer) markHistoryType(kind waHistorySync.HistorySync_HistorySyncType) {
	s.mu.Lock()
	if s.historyTypes == nil {
		s.historyTypes = make(map[waHistorySync.HistorySync_HistorySyncType]bool)
	}
	s.historyTypes[kind] = true
	s.mu.Unlock()
}

// historyComplete is true once the phone has delivered both the initial
// bootstrap and the recent window; WhatsApp often never reports 100%, so this
// is the deterministic completion signal.
func (s *sidecarServer) historyComplete() bool {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.historyTypes[waHistorySync.HistorySync_INITIAL_BOOTSTRAP] &&
		s.historyTypes[waHistorySync.HistorySync_RECENT]
}

func (s *sidecarServer) handleHistoryConversation(conv *waHistorySync.Conversation) {
	if conv == nil {
		return
	}
	chatJID, err := conversationJID(conv)
	if err != nil {
		logger.Warnf("history conversation has no usable JID")
		return
	}
	name := firstNonEmpty(conv.GetName(), conv.GetDisplayName(), conv.GetUsername())
	if name != "" {
		s.rememberName(chatJID.String(), name)
		s.rememberName(conv.GetPnJID(), name)
		s.rememberName(conv.GetLidJID(), name)
	}
	s.markRoom(chatJID.String())
	emit(providerEvent{
		Type: "room_upserted",
		Room: &room{ID: chatJID.String(), Platform: platformWhatsApp, Name: s.roomName(chatJID)},
	})
	for _, historyMsg := range conv.GetMessages() {
		if historyMsg == nil {
			continue
		}
		s.emitHistoryMessage(chatJID, historyMsg.GetMessage())
	}
}

func (s *sidecarServer) emitHistoryMessage(chatJID types.JID, webMsg *waWeb.WebMessageInfo) {
	if webMsg == nil {
		return
	}
	s.mu.Lock()
	client := s.client
	s.mu.Unlock()
	if client == nil {
		return
	}
	evt, err := client.ParseWebMessage(chatJID, webMsg)
	if err != nil {
		// System/protocol rows without a sender are not displayable messages.
		logger.Debugf("history message skipped: %v", err)
		return
	}
	s.rememberInfo(evt.Info)
	status := "read"
	if evt.Info.IsFromMe {
		status = "delivered"
	}
	emit(providerEvent{
		Type: "message_received",
		Message: &message{
			Platform:   platformWhatsApp,
			RoomID:     chatJID.String(),
			ID:         string(evt.Info.ID),
			Timestamp:  evt.Info.Timestamp.UnixMilli(),
			IsFromMe:   evt.Info.IsFromMe,
			SenderName: s.senderName(evt.Info.Sender, evt.Info.PushName, evt.Info.IsFromMe),
			SenderID:   whatsappSenderID(evt.Info.Sender, evt.Info.IsFromMe),
			Content:    contentOf(evt.Message),
			Status:     status,
			Media:      mediaOf(evt.Message, platformWhatsApp, chatJID.String(), string(evt.Info.ID)),
		},
	})
}

// runHistoryFixture is the offline test path: CHATMUX_TEST_NO_NETWORK starts
// the sidecar without dialing, and CHATMUX_TEST_HISTORY_FIXTURE feeds a real
// HistorySync proto through the production handler.
func (s *sidecarServer) runHistoryFixture() {
	if path := os.Getenv("CHATMUX_TEST_ON_DEMAND_FIXTURE"); path != "" {
		data, err := loadHistoryFixture(path)
		if err != nil {
			logger.Errorf("load on-demand fixture: %v", err)
			emitSyncProgress(platformWhatsApp, syncError, 0, nil)
			return
		}
		// Pre-seed one pending fetch for the fixture's first chat so the
		// production ON_DEMAND handler settles it exactly once.
		if convs := data.GetConversations(); len(convs) > 0 {
			if jid, jidErr := conversationJID(convs[0]); jidErr == nil {
				s.mu.Lock()
				if s.pending == nil {
					s.pending = make(map[string]*historyFetch)
				}
				s.pending[jid.String()] = &historyFetch{
					room:     jid.String(),
					deadline: time.Now().Add(historyFetchTimeout),
				}
				s.mu.Unlock()
			}
		}
		s.handleHistorySync(&events.HistorySync{Data: data})
	}
	path := os.Getenv("CHATMUX_TEST_HISTORY_FIXTURE")
	if path == "" {
		return
	}
	data, err := loadHistoryFixture(path)
	if err != nil {
		logger.Errorf("load history fixture: %v", err)
		emitSyncProgress(platformWhatsApp, syncError, 0, nil)
		return
	}
	s.handleHistorySync(&events.HistorySync{Data: data})
}

func loadHistoryFixture(path string) (*waHistorySync.HistorySync, error) {
	raw, err := os.ReadFile(path)
	if err != nil {
		return nil, err
	}
	var data waHistorySync.HistorySync
	if err := protojson.Unmarshal(raw, &data); err != nil {
		return nil, err
	}
	return &data, nil
}

func firstNonEmpty(values ...string) string {
	for _, value := range values {
		if trimmed := strings.TrimSpace(value); trimmed != "" {
			return trimmed
		}
	}
	return ""
}

func truncateText(text string) string {
	const ellipsis = "..."
	if len(text) <= maxMessageTextBytes {
		return text
	}
	var out strings.Builder
	limit := maxMessageTextBytes - len(ellipsis)
	for _, r := range text {
		if out.Len()+len(string(r)) > limit {
			break
		}
		out.WriteRune(r)
	}
	out.WriteString(ellipsis)
	return out.String()
}

func contentOf(msg *waE2E.Message) any {
	if msg == nil {
		return "unsupported"
	}
	if text := msg.GetConversation(); text != "" {
		return map[string]any{"text": truncateText(text)}
	}
	if ext := msg.GetExtendedTextMessage(); ext != nil && ext.GetText() != "" {
		return map[string]any{"text": truncateText(ext.GetText())}
	}
	if img := msg.GetImageMessage(); img != nil {
		return map[string]any{"image": map[string]any{"url": truncateText(img.GetURL())}}
	}
	if doc := msg.GetDocumentMessage(); doc != nil {
		return map[string]any{"file": map[string]any{"name": truncateText(doc.GetFileName())}}
	}
	return "unsupported"
}

// mediaOf extracts the WhatsApp attachment metadata plus the JPEG/PNG preview
// that the message already embeds. Bytes are downloaded later through
// whatsmeow (the sidecar owns the protocol keys); this event only carries
// metadata, so a preview never needs a second network round trip.
func mediaOf(msg *waE2E.Message, platform, roomID, messageID string) *mediaRef {
	if msg == nil {
		return nil
	}
	ref := mediaRef{
		Platform:  platform,
		RoomID:    roomID,
		MessageID: messageID,
	}
	if img := msg.GetImageMessage(); img != nil {
		ref.Kind = "image"
		ref.Mime = img.GetMimetype()
		ref.SizeBytes = img.GetFileLength()
		ref.Width = img.GetWidth()
		ref.Height = img.GetHeight()
		ref.Thumbnail = base64.StdEncoding.EncodeToString(img.GetJPEGThumbnail())
		ref.Source = waSource("image", img.GetDirectPath(), img.GetMediaKey(), img.GetFileEncSHA256(), img.GetFileSHA256(), img.GetFileLength())
		return &ref
	}
	if vid := msg.GetVideoMessage(); vid != nil {
		ref.Kind = "video"
		ref.Mime = vid.GetMimetype()
		ref.SizeBytes = vid.GetFileLength()
		ref.Width = vid.GetWidth()
		ref.Height = vid.GetHeight()
		ref.DurationMS = uint64(vid.GetSeconds()) * 1000
		ref.Thumbnail = base64.StdEncoding.EncodeToString(vid.GetJPEGThumbnail())
		ref.Source = waSource("video", vid.GetDirectPath(), vid.GetMediaKey(), vid.GetFileEncSHA256(), vid.GetFileSHA256(), vid.GetFileLength())
		return &ref
	}
	if aud := msg.GetAudioMessage(); aud != nil {
		ref.Kind = "audio"
		if aud.GetPTT() {
			ref.Kind = "voice"
		}
		ref.Mime = aud.GetMimetype()
		ref.SizeBytes = aud.GetFileLength()
		ref.DurationMS = uint64(aud.GetSeconds()) * 1000
		ref.Source = waSource("audio", aud.GetDirectPath(), aud.GetMediaKey(), aud.GetFileEncSHA256(), aud.GetFileSHA256(), aud.GetFileLength())
		return &ref
	}
	if st := msg.GetStickerMessage(); st != nil {
		ref.Kind = "sticker"
		ref.Mime = st.GetMimetype()
		ref.SizeBytes = st.GetFileLength()
		ref.Width = st.GetWidth()
		ref.Height = st.GetHeight()
		ref.Thumbnail = base64.StdEncoding.EncodeToString(st.GetPngThumbnail())
		ref.Source = waSource("sticker", st.GetDirectPath(), st.GetMediaKey(), st.GetFileEncSHA256(), st.GetFileSHA256(), st.GetFileLength())
		return &ref
	}
	if doc := msg.GetDocumentMessage(); doc != nil {
		ref.Kind = "file"
		ref.Mime = doc.GetMimetype()
		ref.SizeBytes = doc.GetFileLength()
		ref.FileName = doc.GetFileName()
		ref.Thumbnail = base64.StdEncoding.EncodeToString(doc.GetJPEGThumbnail())
		ref.Source = waSource("document", doc.GetDirectPath(), doc.GetMediaKey(), doc.GetFileEncSHA256(), doc.GetFileSHA256(), doc.GetFileLength())
		return &ref
	}
	return nil
}

// waSource captures everything whatsmeow needs to decrypt the file. The media
// key and hashes are base64 strings; they are persisted with the MediaRef and
// never logged.
func waSource(mediaType, directPath string, mediaKey, encSHA, sha []byte, length uint64) mediaSource {
	return mediaSource{
		Kind:          "whats_app",
		DirectPath:    directPath,
		MediaKey:      base64.StdEncoding.EncodeToString(mediaKey),
		FileEncSHA256: base64.StdEncoding.EncodeToString(encSHA),
		FileSHA256:    base64.StdEncoding.EncodeToString(sha),
		FileLength:    length,
		MediaType:     mediaType,
	}
}

func (s *sidecarServer) sendText(cmd sidecarCommand) {
	s.mu.Lock()
	client := s.client
	s.mu.Unlock()
	if client == nil {
		logger.Warnf("send_text before start")
		return
	}
	chat, err := types.ParseJID(cmd.RoomID)
	if err != nil {
		logger.Warnf("send_text bad room %q: %v", redactLog(cmd.RoomID), err)
		return
	}
	// T-29: a reply quotes the replied-to message (WhatsApp's stanza id),
	// which rides on the extended-text variant; plain sends stay Conversation.
	msg := &waE2E.Message{}
	if cmd.ReplyTo != nil {
		msg.ExtendedTextMessage = &waE2E.ExtendedTextMessage{
			Text:        proto.String(cmd.Text),
			ContextInfo: &waE2E.ContextInfo{StanzaID: cmd.ReplyTo},
		}
	} else {
		msg.Conversation = proto.String(cmd.Text)
	}
	response, err := client.SendMessage(context.Background(), chat, msg)
	if err != nil {
		logger.Errorf("send_text: %v", err)
		// T-29: the failure carries the request id, so the UI can mark the
		// optimistic local row Failed instead of leaking a Sending marker.
		emit(providerEvent{
			Type:      "message_status_updated",
			Platform:  platformWhatsApp,
			RoomID:    cmd.RoomID,
			MessageID: cmd.ReqID,
			Status:    "failed",
		})
		return
	}
	emit(providerEvent{
		Type:     "send_ack",
		Platform: platformWhatsApp,
		RoomID:   cmd.RoomID,
		ReqID:    cmd.ReqID,
		Message: &message{
			Platform:  platformWhatsApp,
			RoomID:    cmd.RoomID,
			ID:        string(response.ID),
			Timestamp: response.Timestamp.UnixMilli(),
			IsFromMe:  true,
			Content:   map[string]any{"text": cmd.Text},
			Status:    "sent",
		},
	})
}

// T-29: upload one file and send it as a WhatsApp document. The ack carries
// the request id plus the local file name/size/path for the Failed-row retry.
func (s *sidecarServer) sendFile(cmd sidecarCommand) {
	s.mu.Lock()
	client := s.client
	s.mu.Unlock()
	if client == nil {
		logger.Warnf("send_file before start")
		return
	}
	chat, err := types.ParseJID(cmd.RoomID)
	if err != nil {
		logger.Warnf("send_file bad room %q: %v", cmd.RoomID, err)
		return
	}
	data, err := os.ReadFile(cmd.Path)
	if err != nil {
		logger.Errorf("send_file read %q: %v", cmd.Path, err)
		s.emitSendFailed(cmd)
		return
	}
	upload, err := client.Upload(context.Background(), data, whatsmeow.MediaDocument)
	if err != nil {
		logger.Errorf("send_file upload: %v", err)
		s.emitSendFailed(cmd)
		return
	}
	name := filepath.Base(cmd.Path)
	doc := &waE2E.DocumentMessage{
		Title:         proto.String(name),
		FileName:      proto.String(name),
		Mimetype:      proto.String("application/octet-stream"),
		FileLength:    proto.Uint64(uint64(len(data))),
		URL:           &upload.URL,
		DirectPath:    &upload.DirectPath,
		MediaKey:      upload.MediaKey,
		FileEncSHA256: upload.FileEncSHA256,
		FileSHA256:    upload.FileSHA256,
	}
	response, err := client.SendMessage(context.Background(), chat, &waE2E.Message{DocumentMessage: doc})
	if err != nil {
		logger.Errorf("send_file: %v", err)
		s.emitSendFailed(cmd)
		return
	}
	emit(providerEvent{
		Type:     "send_ack",
		Platform: platformWhatsApp,
		RoomID:   cmd.RoomID,
		ReqID:    cmd.ReqID,
		Message: &message{
			Platform:  platformWhatsApp,
			RoomID:    cmd.RoomID,
			ID:        string(response.ID),
			Timestamp: response.Timestamp.UnixMilli(),
			IsFromMe:  true,
			Content:   map[string]any{"file": map[string]any{"name": name, "size": len(data), "path": cmd.Path}},
			Status:    "sent",
		},
	})
}

// T-29: the visible failure of one sidecar send, against its request id.
func (s *sidecarServer) emitSendFailed(cmd sidecarCommand) {
	emit(providerEvent{
		Type:      "message_status_updated",
		Platform:  s.activePlatform(),
		RoomID:    cmd.RoomID,
		MessageID: cmd.ReqID,
		Status:    "failed",
	})
}

// T-29: outbound typing/composing presence for one room.
func (s *sidecarServer) sendTyping(cmd sidecarCommand) {
	s.mu.Lock()
	client := s.client
	s.mu.Unlock()
	if client == nil {
		return
	}
	chat, err := types.ParseJID(cmd.RoomID)
	if err != nil {
		logger.Warnf("typing bad room %q: %v", cmd.RoomID, err)
		return
	}
	state := types.ChatPresencePaused
	if cmd.Typing {
		state = types.ChatPresenceComposing
	}
	if err := client.SendChatPresence(context.Background(), chat, state, types.ChatPresenceMediaText); err != nil {
		logger.Warnf("typing: %v", err)
	}
}

func (s *sidecarServer) markRead(cmd sidecarCommand) {
	s.mu.Lock()
	client := s.client
	s.mu.Unlock()
	if client == nil {
		return
	}
	chat, err := types.ParseJID(cmd.RoomID)
	if err != nil {
		logger.Warnf("mark_read bad room %q: %v", redactLog(cmd.RoomID), err)
		return
	}
	err = client.MarkRead(
		context.Background(),
		[]types.MessageID{types.MessageID(cmd.MessageID)},
		time.Now(),
		chat,
		chat,
		types.ReceiptTypeRead,
	)
	if err != nil {
		logger.Warnf("mark_read: %v", err)
	}
}

func (s *sidecarServer) shutdown() {
	s.mu.Lock()
	client := s.client
	container := s.container
	cancel := s.cancel
	ig := s.ig
	igCancel := s.igCancel
	flow := s.meta
	s.client = nil
	s.container = nil
	s.cancel = nil
	s.ig = nil
	s.igCancel = nil
	s.igUserID = 0
	s.started = false
	s.igStarted = false
	s.platform = ""
	s.restoredAtStart = false
	s.meta = nil
	s.mu.Unlock()
	if flow != nil {
		flow.mu.Lock()
		flow.stopped = true
		flowCancel := flow.cancel
		flow.mu.Unlock()
		if flowCancel != nil {
			flowCancel()
		}
	}
	if igCancel != nil {
		igCancel()
	}
	if ig != nil {
		ig.Disconnect()
	}
	if client != nil {
		client.Disconnect()
	}
	if container != nil {
		_ = container.Close()
	}
	if cancel != nil {
		cancel()
	}
}

func stringPtr(value string) *string {
	return &value
}

// oversizedTestLine is a controlled hook used by the Rust smoke test to prove
// the bounded reader drops a > 1 MiB stdout line instead of buffering it.
func oversizedTestLine() {
	line := strings.Repeat("x", maxLineBytes+1)
	emit(providerEvent{Type: line})
}

// readCommandLine reads one newline-terminated line without buffering more than
// maxLineBytes. An oversized line is consumed through its newline and reported
// (oversized=true) so the caller can resync at the next command instead of
// letting bufio.Scanner's hard ErrTooLong kill the sidecar.
func readCommandLine(reader *bufio.Reader) ([]byte, bool, error) {
	line := make([]byte, 0, 256)
	oversized := false
	for {
		chunk, err := reader.ReadSlice('\n')
		if len(chunk) > 0 && !oversized {
			if len(line)+len(chunk) > maxLineBytes {
				oversized = true
				line = nil
			} else {
				line = append(line, chunk...)
			}
		}
		switch {
		case err == nil:
			return line, oversized, nil
		case err == bufio.ErrBufferFull:
			continue
		case err == io.EOF:
			return line, oversized, io.EOF
		default:
			return nil, oversized, err
		}
	}
}

func handleCommandLine(server *sidecarServer, line []byte) bool {
	if len(line) == 0 {
		return true
	}
	var cmd sidecarCommand
	if err := json.Unmarshal(line, &cmd); err != nil {
		logger.Warnf("bad command line: %v", err)
		return true
	}
	switch cmd.Cmd {
	case "start":
		server.start(cmd)
	case "login_start":
		server.handleLoginStart(cmd)
	case "login_code":
		server.handleLoginCode(cmd)
	case "send_text":
		if isMetaPlatform(server.activePlatform()) {
			server.sendInstagramText(cmd)
		} else {
			server.sendText(cmd)
		}
	case "send_file":
		if isMetaPlatform(server.activePlatform()) {
			server.sendInstagramFile(cmd)
		} else {
			server.sendFile(cmd)
		}
	case "typing":
		server.sendTyping(cmd)
	case "mark_read":
		server.markRead(cmd)
	case "set_reaction":
		if isMetaPlatform(server.activePlatform()) {
			// messagix has no reaction primitive; the UI gates on
			// SUPPORTS_REACTIONS, so this is a defensive failure only.
			logger.Warnf("set_reaction unsupported on %s", server.activePlatform())
		} else {
			server.setReaction(cmd)
		}
	case "fetch_history":
		active := server.activePlatform()
		if isMetaPlatform(active) {
			// messagix has no synchronous history primitive; the page is
			// already in the local store. Always settle the request (T-13).
			emit(providerEvent{
				Type:     "history_fetch_done",
				Platform: active,
				RoomID:   cmd.RoomID,
				Rows:     0,
			})
		} else {
			// T-33: ask our own phone for older messages. The result arrives as
			// an ON_DEMAND HistorySync; settle every request exactly once.
			server.requestOnDemand(cmd)
		}
	case "relink":
		server.relinkWhatsApp()
		return false
	case "stop":
		server.shutdown()
		return false
	case "download_media":
		server.downloadMedia(cmd)
	case "fetch_avatar":
		go server.fetchAvatar(cmd)
	default:
		logger.Warnf("unknown command %q", cmd.Cmd)
	}
	return true
}

// ---------------------------------------------------------------------------
// main: NDJSON command loop
// ---------------------------------------------------------------------------

func main() {
	if os.Getenv("CHATMUX_TEST_MEDIA_CAP") == "1" {
		mediaCapCheck()
	}
	if os.Getenv("CHATMUX_TEST_META_UPLOAD") == "1" {
		metaUploadCheck()
	}
	if os.Getenv("CHATMUX_TEST_OVERSIZED_STDOUT") == "1" {
		oversizedTestLine()
	}
	// Test-only: a foreign-platform event. The Rust supervisor must drop it
	// before it can touch the other platform's auth slot (L5).
	if os.Getenv("CHATMUX_TEST_FORGED_EVENT") == "1" {
		emit(providerEvent{
			Type:     "auth_changed",
			Platform: platformWhatsApp,
			State:    "disconnected",
			Detail:   stringPtr("forged"),
		})
	}

	server := &sidecarServer{}
	reader := bufio.NewReaderSize(os.Stdin, 64*1024)
	for {
		line, oversized, err := readCommandLine(reader)
		if oversized {
			logger.Warnf("dropping oversized stdin command line (> %d bytes)", maxLineBytes)
		} else if len(line) > 0 {
			line = bytes.TrimSpace(line)
			if !handleCommandLine(server, line) {
				return
			}
		}
		if err == io.EOF {
			break
		}
		if err != nil {
			logger.Errorf("stdin: %v", err)
			break
		}
	}
	// stdin EOF: the parent died or closed the pipe. Exit on every OS.
	server.shutdown()
}

// ---------------------------------------------------------------------------
// Meta password/2FA flows
// ---------------------------------------------------------------------------

func loginTimeout() time.Duration {
	if raw := os.Getenv("CHATMUX_TEST_LOGIN_TIMEOUT_MS"); raw != "" {
		if millis, err := strconv.Atoi(raw); err == nil && millis > 0 {
			return time.Duration(millis) * time.Millisecond
		}
	}
	return 3 * time.Minute
}

// stopFlow marks a superseded flow dead and cancels its context. It never
// emits anything: a cancelled flow must not persist cookies or connect.
func stopFlow(flow *metaFlow) {
	if flow == nil {
		return
	}
	flow.mu.Lock()
	flow.stopped = true
	cancel := flow.cancel
	flow.mu.Unlock()
	if cancel != nil {
		cancel()
	}
}

func (s *sidecarServer) flowIsCurrent(flow *metaFlow) bool {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.meta == flow
}

func (s *sidecarServer) handleLoginStart(cmd sidecarCommand) {
	platform := s.activePlatform()
	if platform != cmd.Platform || (platform != platformInstagram && platform != platformMessenger) {
		return
	}
	s.mu.Lock()
	if s.meta != nil {
		s.meta.mu.Lock()
		active := !s.meta.stopped
		s.meta.mu.Unlock()
		if active {
			// A second submit while the first is in flight is a no-op.
			s.mu.Unlock()
			return
		}
	}
	old := s.meta
	ctx, cancel := context.WithTimeout(context.Background(), loginTimeout())
	flow := &metaFlow{id: cmd.FlowID, platform: platform, ctx: ctx, cancel: cancel}
	s.meta = flow
	s.mu.Unlock()
	stopFlow(old)

	emitAuthForFlow(platform, "submitting", stringPtr("submitting"), flow.id)

	if os.Getenv("CHATMUX_TEST_FAKE_LOGIN") == "1" {
		s.fakeLoginStart(flow, cmd.Username, cmd.Password)
		return
	}
	if platform == platformInstagram {
		s.realInstagramStart(ctx, flow, cmd.Username, cmd.Password)
	} else {
		s.realMessengerStart(ctx, flow, cmd.Username, cmd.Password)
	}
}

func (s *sidecarServer) handleLoginCode(cmd sidecarCommand) {
	s.mu.Lock()
	flow := s.meta
	s.mu.Unlock()
	if flow == nil || flow.platform != cmd.Platform || flow.id != cmd.FlowID {
		return
	}
	flow.mu.Lock()
	stopped := flow.stopped
	flow.mu.Unlock()
	if stopped {
		return
	}
	if os.Getenv("CHATMUX_TEST_FAKE_LOGIN") == "1" {
		s.fakeLoginCode(flow, cmd.Code)
		return
	}
	if flow.platform == platformInstagram {
		s.realInstagramCode(flow, cmd.Code)
	} else {
		s.realMessengerCode(flow, cmd.Code)
	}
}

func (s *sidecarServer) fakeJar(platform string) *igcookies.Cookies {
	jar := &igcookies.Cookies{Platform: metaPlatformTypes(platform)}
	if platform == platformMessenger {
		jar.UpdateValues(map[igcookies.MetaCookieName]string{
			igcookies.FBCookieXS:     "FAKE-MESSENGER-XS",
			igcookies.FBCookieCUser:  "42",
			igcookies.MetaCookieDatr: "FAKE-DATR",
		})
	} else {
		jar.UpdateValues(map[igcookies.MetaCookieName]string{
			igcookies.IGCookieSessionID: "FAKE-IG-SESSION-DO-NOT-LEAK",
			igcookies.IGCookieCSRFToken: "FAKE-CSRF",
			igcookies.IGCookieDSUserID:  "42",
		})
	}
	return jar
}

func (s *sidecarServer) fakeLoginStart(flow *metaFlow, username, password string) {
	switch strings.ToLower(strings.TrimSpace(username)) {
	case "ok":
		s.finishMeta(flow, s.fakeJar(flow.platform), "password_login")
	case "totp":
		flow.mu.Lock()
		flow.challenge = "totp"
		flow.mu.Unlock()
		emitAuthForFlow(flow.platform, "waiting_for_code", stringPtr("challenge:totp"), flow.id)
	case "approve":
		flow.mu.Lock()
		flow.challenge = "approve"
		flow.mu.Unlock()
		emitAuthForFlow(flow.platform, "waiting_for_code", stringPtr("challenge:approve"), flow.id)
		go func() {
			select {
			case <-flow.ctx.Done():
				if errors.Is(flow.ctx.Err(), context.DeadlineExceeded) {
					s.failMeta(flow, "timeout")
				}
				return
			case <-time.After(400 * time.Millisecond):
			}
			s.finishMeta(flow, s.fakeJar(flow.platform), "password_login")
		}()
	case "bad":
		s.failMeta(flow, "bad_credentials")
	case "unsupported":
		s.failMeta(flow, "unsupported")
	case "rate":
		s.failMeta(flow, "rate_limited:60")
	default:
		s.failMeta(flow, "bad_credentials")
	}
	_ = password
}

func (s *sidecarServer) fakeLoginCode(flow *metaFlow, code string) {
	flow.mu.Lock()
	challenge := flow.challenge
	flow.mu.Unlock()
	if challenge == "totp" && strings.TrimSpace(code) == "123456" {
		s.finishMeta(flow, s.fakeJar(flow.platform), "password_login")
		return
	}
	s.failMeta(flow, "bad_credentials")
}

func (s *sidecarServer) finishMeta(flow *metaFlow, jar *igcookies.Cookies, detail string) {
	if jar == nil {
		s.failMeta(flow, "unsupported")
		return
	}
	if !s.flowIsCurrent(flow) {
		return
	}
	flow.mu.Lock()
	cancelled := flow.stopped || (flow.ctx != nil && flow.ctx.Err() != nil)
	if cancelled {
		flow.mu.Unlock()
		return
	}
	flow.stopped = true
	cancel := flow.cancel
	flow.mu.Unlock()
	if cancel != nil {
		cancel()
	}
	if flow.platform == platformMessenger {
		// The password flow runs through MessengerLite, but the long-lived
		// socket uses the regular Messenger endpoints and the same cookies.
		jar.Platform = igtypes.Messenger
	}
	emit(providerEvent{
		Type:     "session_cookies",
		Platform: flow.platform,
		Cookies:  jar.String(),
		FlowID:   flow.id,
	})
	s.startMetaClient(flow.platform, jar, detail, flow.id)
}

func (s *sidecarServer) failMeta(flow *metaFlow, detail string) {
	if !s.flowIsCurrent(flow) {
		return
	}
	flow.mu.Lock()
	stopped := flow.stopped
	flow.stopped = true
	cancel := flow.cancel
	flow.mu.Unlock()
	if stopped {
		return
	}
	if cancel != nil {
		cancel()
	}
	emitAuthForFlow(flow.platform, "error", stringPtr(detail), flow.id)
}

func classifyMetaError(err error) string {
	if err == nil {
		return "unsupported"
	}
	if errors.Is(err, context.DeadlineExceeded) {
		return "timeout"
	}
	if errors.Is(err, context.Canceled) {
		return "network"
	}
	text := strings.ToLower(err.Error())
	switch {
	case strings.Contains(text, "429") || strings.Contains(text, "rate limit") || strings.Contains(text, "rate-limit"):
		return "rate_limited:60"
	case strings.Contains(text, "invalid username or password") || strings.Contains(text, "credentials were rejected") ||
		strings.Contains(text, "password was rejected") || strings.Contains(text, "bad credentials"):
		return "bad_credentials"
	case strings.Contains(text, "captcha") || strings.Contains(text, "passkey") || strings.Contains(text, "checkpoint") ||
		strings.Contains(text, "challenge") || strings.Contains(text, "not supported") || strings.Contains(text, "unsupported"):
		return "unsupported"
	default:
		return "unsupported"
	}
}

func instagramChallengeName(c *instameow.InstagramWebTwoFactorChallenge) string {
	switch {
	case c.TOTP:
		return "totp"
	case c.SMS:
		return "sms"
	case c.WhatsApp:
		return "whatsapp"
	case c.Email:
		return "email"
	case c.AuthPlatform || c.ChallengeURL != "":
		return "approve"
	default:
		return ""
	}
}

func (s *sidecarServer) realInstagramStart(ctx context.Context, flow *metaFlow, username, password string) {
	client := instameow.NewClient(instameow.ClientParams{
		Cookies: &igcookies.Cookies{Platform: igtypes.Instagram},
		Log:     igLogger,
	})
	flow.mu.Lock()
	flow.ig = client
	flow.mu.Unlock()
	challenge, err := client.CreateInstagramWebSession(ctx, username, password)
	if err != nil {
		s.failMeta(flow, classifyMetaError(err))
		return
	}
	if challenge == nil {
		s.finishMeta(flow, client.GetCookies(), "password_login")
		return
	}
	name := instagramChallengeName(challenge)
	if name == "" {
		s.failMeta(flow, "unsupported")
		return
	}
	flow.mu.Lock()
	flow.challenge = name
	flow.authPlatform = challenge.AuthPlatform || challenge.ChallengeURL != ""
	flow.mu.Unlock()
	emitAuthForFlow(flow.platform, "waiting_for_code", stringPtr("challenge:"+name), flow.id)
	if challenge.AuthPlatform || challenge.ChallengeURL != "" {
		go s.pollInstagramAuthPlatform(ctx, flow)
	}
}

func (s *sidecarServer) realInstagramCode(flow *metaFlow, code string) {
	flow.mu.Lock()
	client := flow.ig
	authPlatform := flow.authPlatform
	flow.mu.Unlock()
	if client == nil {
		return
	}
	if authPlatform {
		step, err := client.DoInstagramWebAuthPlatformSteps(flow.ctx, map[string]string{
			"verification_code": code,
		})
		s.handleInstagramAuthPlatformStep(flow, step, err)
		return
	}
	if err := client.CompleteInstagramWebSessionTwoFactor(flow.ctx, code); err != nil {
		s.failMeta(flow, classifyMetaError(err))
		return
	}
	s.finishMeta(flow, client.GetCookies(), "password_login")
}

func (s *sidecarServer) pollInstagramAuthPlatform(ctx context.Context, flow *metaFlow) {
	for {
		select {
		case <-ctx.Done():
			if errors.Is(ctx.Err(), context.DeadlineExceeded) {
				s.failMeta(flow, "timeout")
			}
			return
		case <-time.After(2 * time.Second):
		}
		flow.mu.Lock()
		client := flow.ig
		stopped := flow.stopped
		flow.mu.Unlock()
		if client == nil || stopped {
			return
		}
		step, err := client.DoInstagramWebAuthPlatformSteps(ctx, map[string]string{})
		if s.handleInstagramAuthPlatformStep(flow, step, err) {
			return
		}
	}
}

// handleInstagramAuthPlatformStep translates the provider's LoginStep into our
// coarse AuthChanged events. It returns true when the flow has settled.
func (s *sidecarServer) handleInstagramAuthPlatformStep(flow *metaFlow, step *bridgev2.LoginStep, err error) bool {
	if err != nil {
		s.failMeta(flow, classifyMetaError(err))
		return true
	}
	if step == nil {
		flow.mu.Lock()
		client := flow.ig
		flow.mu.Unlock()
		if client != nil {
			s.finishMeta(flow, client.GetCookies(), "password_login")
		}
		return true
	}
	switch step.Type {
	case bridgev2.LoginStepTypeComplete:
		flow.mu.Lock()
		client := flow.ig
		flow.mu.Unlock()
		if client != nil {
			s.finishMeta(flow, client.GetCookies(), "password_login")
		}
		return true
	case bridgev2.LoginStepTypeDisplayAndWait:
		emitAuthForFlow(flow.platform, "waiting_for_code", stringPtr("challenge:approve"), flow.id)
		return false
	case bridgev2.LoginStepTypeCookies:
		s.failMeta(flow, "unsupported")
		return true
	case bridgev2.LoginStepTypeUserInput:
		if step.UserInputParams == nil {
			s.failMeta(flow, "unsupported")
			return true
		}
		input := map[string]string{}
		needsCode := false
		for _, field := range step.UserInputParams.Fields {
			switch field.ID {
			case "verification_code":
				needsCode = true
			case "captcha_code":
				s.failMeta(flow, "unsupported")
				return true
			default:
				if len(field.Options) > 0 {
					input[field.ID] = field.Options[0]
				}
			}
		}
		if needsCode {
			emitAuthForFlow(flow.platform, "waiting_for_code", stringPtr("challenge:totp"), flow.id)
			return false
		}
		if len(input) == 0 {
			s.failMeta(flow, "unsupported")
			return true
		}
		flow.mu.Lock()
		client := flow.ig
		flow.mu.Unlock()
		if client == nil {
			return true
		}
		next, nextErr := client.DoInstagramWebAuthPlatformSteps(flow.ctx, input)
		return s.handleInstagramAuthPlatformStep(flow, next, nextErr)
	default:
		s.failMeta(flow, "unsupported")
		return true
	}
}

func (s *sidecarServer) realMessengerStart(ctx context.Context, flow *metaFlow, username, password string) {
	client := messagix.NewClient(&igcookies.Cookies{Platform: igtypes.MessengerLiteAndroid}, igLogger, &messagix.Config{})
	flow.mu.Lock()
	flow.messenger = client
	flow.mu.Unlock()
	step, newCookies, err := client.MessengerLite.DoLoginSteps(ctx, map[string]string{
		"username": username,
		"password": password,
	})
	s.handleMessengerStep(flow, step, newCookies, err)
}

func (s *sidecarServer) realMessengerCode(flow *metaFlow, code string) {
	flow.mu.Lock()
	client := flow.messenger
	field := flow.challenge
	flow.mu.Unlock()
	if client == nil {
		return
	}
	input := map[string]string{}
	switch field {
	case "totp":
		input["totp_code"] = code
	case "sms":
		input["sms_code"] = code
	case "whatsapp":
		input["whatsapp_code"] = code
	case "backup":
		input["backup_code"] = code
	default:
		input["totp_code"] = code
	}
	step, newCookies, err := client.MessengerLite.DoLoginSteps(flow.ctx, input)
	s.handleMessengerStep(flow, step, newCookies, err)
}

func (s *sidecarServer) handleMessengerStep(flow *metaFlow, step *bridgev2.LoginStep, newCookies *igcookies.Cookies, err error) {
	if err != nil {
		s.failMeta(flow, classifyMetaError(err))
		return
	}
	if newCookies != nil {
		s.finishMeta(flow, newCookies, "password_login")
		return
	}
	if step == nil {
		s.failMeta(flow, "unsupported")
		return
	}
	switch step.Type {
	case bridgev2.LoginStepTypeComplete:
		flow.mu.Lock()
		client := flow.messenger
		flow.mu.Unlock()
		if client != nil && client.MessengerLite != nil {
			if session := client.MessengerLite.GetNativeSession(); session != nil {
				_ = session
			}
		}
		s.failMeta(flow, "unsupported")
	case bridgev2.LoginStepTypeDisplayAndWait:
		emitAuthForFlow(flow.platform, "waiting_for_code", stringPtr("challenge:approve"), flow.id)
		go s.pollMessenger(flow)
	case bridgev2.LoginStepTypeCookies:
		s.failMeta(flow, "unsupported")
	case bridgev2.LoginStepTypeUserInput:
		if step.UserInputParams == nil {
			s.failMeta(flow, "unsupported")
			return
		}
		input := map[string]string{}
		needsCode := ""
		for _, field := range step.UserInputParams.Fields {
			switch field.ID {
			case "username", "password":
				// The first call supplies both; a later password-only step is
				// unsupported because the password is deliberately not retained.
				s.failMeta(flow, "unsupported")
				return
			case "totp_code":
				needsCode = "totp"
			case "sms_code":
				needsCode = "sms"
			case "whatsapp_code":
				needsCode = "whatsapp"
			case "backup_code":
				needsCode = "backup"
			case "captcha_code":
				s.failMeta(flow, "unsupported")
				return
			default:
				if len(field.Options) > 0 {
					input[field.ID] = field.Options[0]
				}
			}
		}
		if needsCode != "" {
			flow.mu.Lock()
			flow.challenge = needsCode
			flow.mu.Unlock()
			emitAuthForFlow(flow.platform, "waiting_for_code", stringPtr("challenge:"+needsCode), flow.id)
			return
		}
		if len(input) == 0 {
			s.failMeta(flow, "unsupported")
			return
		}
		flow.mu.Lock()
		client := flow.messenger
		flow.mu.Unlock()
		if client == nil {
			return
		}
		next, cookies, nextErr := client.MessengerLite.DoLoginSteps(flow.ctx, input)
		s.handleMessengerStep(flow, next, cookies, nextErr)
	default:
		s.failMeta(flow, "unsupported")
	}
}

func (s *sidecarServer) pollMessenger(flow *metaFlow) {
	ticker := time.NewTicker(2 * time.Second)
	defer ticker.Stop()
	for {
		select {
		case <-flow.ctx.Done():
			if errors.Is(flow.ctx.Err(), context.DeadlineExceeded) {
				s.failMeta(flow, "timeout")
			}
			return
		case <-ticker.C:
		}
		flow.mu.Lock()
		client := flow.messenger
		stopped := flow.stopped
		flow.mu.Unlock()
		if client == nil || stopped {
			return
		}
		step, cookies, err := client.MessengerLite.DoLoginSteps(flow.ctx, nil)
		if err != nil {
			if errors.Is(err, context.DeadlineExceeded) {
				s.failMeta(flow, "timeout")
			} else {
				s.failMeta(flow, classifyMetaError(err))
			}
			return
		}
		if cookies != nil {
			s.finishMeta(flow, cookies, "password_login")
			return
		}
		if step != nil && step.Type != bridgev2.LoginStepTypeDisplayAndWait {
			s.handleMessengerStep(flow, step, cookies, err)
			return
		}
	}
}
