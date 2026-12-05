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
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"github.com/rs/zerolog"
	_ "modernc.org/sqlite"

	"go.mau.fi/mautrix-meta/pkg/instameow"
	"go.mau.fi/mautrix-meta/pkg/messagix"
	igcookies "go.mau.fi/mautrix-meta/pkg/messagix/cookies"
	igsocket "go.mau.fi/mautrix-meta/pkg/messagix/socket"
	"go.mau.fi/mautrix-meta/pkg/messagix/table"
	igtypes "go.mau.fi/mautrix-meta/pkg/messagix/types"
	"maunium.net/go/mautrix/bridgev2"
	"go.mau.fi/whatsmeow"
	waE2E "go.mau.fi/whatsmeow/proto/waE2E"
	"go.mau.fi/whatsmeow/store/sqlstore"
	"go.mau.fi/whatsmeow/types"
	"go.mau.fi/whatsmeow/types/events"
	waLog "go.mau.fi/whatsmeow/util/log"
	"google.golang.org/protobuf/proto"
)

// maxLineBytes mirrors MAX_IPC_LINE_BYTES on the Rust side (BLUEPRINT 7D).
const maxLineBytes = 1 * 1024 * 1024

const (
	platformWhatsApp  = "whats_app"
	platformInstagram = "instagram"
	platformMessenger = "messenger"
)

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
	Cmd       string  `json:"cmd"`
	Platform  string  `json:"platform,omitempty"`
	DataDir   string  `json:"data_dir,omitempty"`
	Cookies   string  `json:"cookies,omitempty"`
	FlowID    string  `json:"flow_id,omitempty"`
	Username  string  `json:"username,omitempty"`
	Password  string  `json:"password,omitempty"`
	Code      string  `json:"code,omitempty"`
	ReqID     string  `json:"req_id,omitempty"`
	RoomID    string  `json:"room_id,omitempty"`
	Text      string  `json:"text,omitempty"`
	ReplyTo   *string `json:"reply_to,omitempty"`
	MessageID string  `json:"message_id,omitempty"`
	BeforeID  *string `json:"before_id,omitempty"`
	Limit     uint32  `json:"limit,omitempty"`
}

type providerEvent struct {
	Type      string   `json:"type"`
	Platform  string   `json:"platform,omitempty"`
	State     string   `json:"state,omitempty"`
	Detail    *string  `json:"detail,omitempty"`
	Room      *room    `json:"room,omitempty"`
	Message   *message `json:"message,omitempty"`
	RoomID    string   `json:"room_id,omitempty"`
	MessageID string   `json:"message_id,omitempty"`
	Status    string   `json:"status,omitempty"`
	IsTyping  *bool    `json:"is_typing,omitempty"`
	Rows      uint32   `json:"rows,omitempty"`
	Cookies   string   `json:"cookies,omitempty"`
	FlowID    string   `json:"flow_id,omitempty"`
}

type room struct {
	ID       string `json:"id"`
	Platform string `json:"platform"`
	Name     string `json:"name"`
}

type message struct {
	Platform  string `json:"platform"`
	RoomID    string `json:"room_id"`
	ID        string `json:"id"`
	Timestamp int64  `json:"timestamp"`
	IsFromMe  bool   `json:"is_from_me"`
	Content   any    `json:"content"`
	Status    string `json:"status"`
}

// ---------------------------------------------------------------------------
// stderr-only logger
// ---------------------------------------------------------------------------

type stderrLogger struct {
	module string
}

func (l stderrLogger) outputf(level, msg string, args ...any) {
	fmt.Fprintf(os.Stderr, "%s [%s] %s\n", level, l.module, fmt.Sprintf(msg, args...))
}

func (l stderrLogger) Errorf(msg string, args ...any) { l.outputf("ERROR", msg, args...) }
func (l stderrLogger) Warnf(msg string, args ...any)  { l.outputf("WARN", msg, args...) }
func (l stderrLogger) Infof(msg string, args ...any)  { l.outputf("INFO", msg, args...) }
func (l stderrLogger) Debugf(msg string, args ...any) { l.outputf("DEBUG", msg, args...) }
func (l stderrLogger) Sub(module string) waLog.Logger {
	return stderrLogger{module: l.module + "/" + module}
}

var logger = stderrLogger{module: "wa-sidecar"}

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
	dataDir := cmd.DataDir
	if dataDir == "" {
		dataDir = filepath.Join(os.TempDir(), "chatmux-wa")
	}
	if err := os.MkdirAll(dataDir, 0o700); err != nil {
		s.mu.Unlock()
		logger.Errorf("create data dir: %v", err)
		emitAuth("error", stringPtr("cannot create WhatsApp data dir: "+err.Error()))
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
		return
	}
	device, err := container.GetFirstDevice(ctx)
	if err != nil {
		cancel()
		_ = container.Close()
		s.mu.Unlock()
		logger.Errorf("load device: %v", err)
		emitAuth("error", stringPtr("cannot load WhatsApp session: "+err.Error()))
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
		return
	}

	if client.Store.ID == nil {
		qrChannel, qrErr := client.GetQRChannel(ctx)
		if qrErr != nil {
			logger.Errorf("qr channel: %v", qrErr)
		} else {
			go s.handleQRChannel(qrChannel)
		}
		emitAuth("waiting_for_qr", nil)
	} else {
		emitAuth("connected", stringPtr(restoredSignal))
	}

	s.client = client
	s.container = container
	s.cancel = cancel
	s.started = true
	s.mu.Unlock()

	if err := client.Connect(); err != nil {
		logger.Errorf("connect: %v", err)
		emitAuth("error", stringPtr("WhatsApp connect failed: "+err.Error()))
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
		name := thread.ThreadName
		if name == "" {
			name = strconv.FormatInt(thread.ThreadKey, 10)
		}
		emit(providerEvent{
			Type: "room_upserted",
			Room: &room{
				ID:       strconv.FormatInt(thread.ThreadKey, 10),
				Platform: platform,
				Name:     name,
			},
		})
	}
	for _, msg := range tbl.LSInsertMessage {
		if msg == nil {
			continue
		}
		s.emitInstagramMessage(platform, msg.ThreadKey, msg.TimestampMs, msg.MessageId, msg.SenderId, msg.Text)
	}
	for _, msg := range tbl.LSDeleteThenInsertMessage {
		if msg == nil {
			continue
		}
		s.emitInstagramMessage(platform, msg.ThreadKey, msg.TimestampMs, msg.MessageId, msg.SenderId, msg.Text)
	}
}

func (s *sidecarServer) emitInstagramMessage(
	platform string,
	threadKey, timestampMS int64,
	messageID string,
	senderID int64,
	text string,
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
	content := any("unsupported")
	if text != "" {
		content = map[string]any{"text": text}
	}
	status := "read"
	if fromMe {
		status = "sent"
	}
	emit(providerEvent{
		Type: "message_received",
		Message: &message{
			Platform:  platform,
			RoomID:    roomID,
			ID:        messageID,
			Timestamp: timestampMS,
			IsFromMe:  fromMe,
			Content:   content,
			Status:    status,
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
		logger.Warnf("%s send_text bad room %q", platform, cmd.RoomID)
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
		emitAuthFor(platform, "error", stringPtr("send failed"))
		return
	}
	emit(providerEvent{
		Type: "message_received",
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
		s.mu.Unlock()
		if paired {
			emitAuth("connected", stringPtr(restoredSignal))
		}
	case *events.PairSuccess:
		emitAuth("connected", stringPtr(pairSignal))
	case *events.Disconnected:
		emitAuth("disconnected", stringPtr("socket disconnected"))
	case *events.LoggedOut:
		emitAuth("disconnected", stringPtr("logged out"))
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
		})
	}
}

func (s *sidecarServer) handleMessage(evt *events.Message) {
	chat := evt.Info.Chat.String()
	content := contentOf(evt.Message)
	// A room upsert is idempotent on the Rust side; send it so the first
	// message from a new chat creates the room.
	emit(providerEvent{
		Type: "room_upserted",
		Room: &room{
			ID:       chat,
			Platform: platformWhatsApp,
			Name:     chatName(evt),
		},
	})
	status := "read"
	if evt.Info.IsFromMe {
		status = "delivered"
	}
	emit(providerEvent{
		Type: "message_received",
		Message: &message{
			Platform:  platformWhatsApp,
			RoomID:    chat,
			ID:        string(evt.Info.ID),
			Timestamp: evt.Info.Timestamp.UnixMilli(),
			IsFromMe:  evt.Info.IsFromMe,
			Content:   content,
			Status:    status,
		},
	})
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

func chatName(evt *events.Message) string {
	if evt.Info.PushName != "" {
		return evt.Info.PushName
	}
	return evt.Info.Chat.String()
}

func contentOf(msg *waE2E.Message) any {
	if msg == nil {
		return "unsupported"
	}
	if text := msg.GetConversation(); text != "" {
		return map[string]any{"text": text}
	}
	if ext := msg.GetExtendedTextMessage(); ext != nil && ext.GetText() != "" {
		return map[string]any{"text": ext.GetText()}
	}
	if img := msg.GetImageMessage(); img != nil {
		return map[string]any{"image": map[string]any{"url": img.GetURL()}}
	}
	if doc := msg.GetDocumentMessage(); doc != nil {
		return map[string]any{"file": map[string]any{"name": doc.GetFileName()}}
	}
	return "unsupported"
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
		logger.Warnf("send_text bad room %q: %v", cmd.RoomID, err)
		return
	}
	response, err := client.SendMessage(context.Background(), chat, &waE2E.Message{
		Conversation: proto.String(cmd.Text),
	})
	if err != nil {
		logger.Errorf("send_text: %v", err)
		return
	}
	emit(providerEvent{
		Type: "message_received",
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

func (s *sidecarServer) markRead(cmd sidecarCommand) {
	s.mu.Lock()
	client := s.client
	s.mu.Unlock()
	if client == nil {
		return
	}
	chat, err := types.ParseJID(cmd.RoomID)
	if err != nil {
		logger.Warnf("mark_read bad room %q: %v", cmd.RoomID, err)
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
	case "mark_read":
		server.markRead(cmd)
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
			// whatsmeow does not expose a server-side history fetch primitive;
			// history arrives through events.HistorySync after pairing.
			logger.Infof("fetch_history: served from embedded history sync events")
		}
	case "stop":
		server.shutdown()
		return false
	default:
		logger.Warnf("unknown command %q", cmd.Cmd)
	}
	return true
}

// ---------------------------------------------------------------------------
// main: NDJSON command loop
// ---------------------------------------------------------------------------

func main() {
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
			igcookies.FBCookieXS:    "FAKE-MESSENGER-XS",
			igcookies.FBCookieCUser: "42",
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
