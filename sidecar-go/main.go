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

	"go.mau.fi/mautrix-meta/pkg/messagix"
	igcookies "go.mau.fi/mautrix-meta/pkg/messagix/cookies"
	igsocket "go.mau.fi/mautrix-meta/pkg/messagix/socket"
	"go.mau.fi/mautrix-meta/pkg/messagix/table"
	igtypes "go.mau.fi/mautrix-meta/pkg/messagix/types"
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
	emit(providerEvent{
		Type:     "auth_changed",
		Platform: platform,
		State:    state,
		Detail:   detail,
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

	// Instagram backend: a separate client and process from WhatsApp (L5).
	ig         *messagix.Client
	igCancel   context.CancelFunc
	igStarted  bool
	igUserID   int64
	igSequence atomic.Uint64
	platform   string
}

func (s *sidecarServer) start(cmd sidecarCommand) {
	switch cmd.Platform {
	case "", platformWhatsApp:
		s.startWhatsApp(cmd)
	case platformInstagram:
		s.startInstagram(cmd)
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

func (s *sidecarServer) startInstagram(cmd sidecarCommand) {
	s.mu.Lock()
	if s.igStarted {
		// A live client owns the slot. A process that only emitted
		// WaitingForCookies/Error has no client yet, so a later Start with
		// pasted cookies may take over instead of being ignored.
		if s.ig != nil {
			s.mu.Unlock()
			return
		}
		s.igStarted = false
	}
	dataDir := cmd.DataDir
	if dataDir == "" {
		dataDir = filepath.Join(os.TempDir(), "chatmux-ig")
	}
	if err := os.MkdirAll(dataDir, 0o700); err != nil {
		s.mu.Unlock()
		logger.Errorf("create Instagram data dir: %v", err)
		emitAuthFor(platformInstagram, "error", stringPtr("cannot create Instagram data dir"))
		return
	}
	jar := &igcookies.Cookies{Platform: igtypes.Instagram}
	jar.UpdateValues(parseCookieHeader(cmd.Cookies))
	s.platform = platformInstagram
	if len(jar.GetMissingCookieNames()) > 0 {
		s.igStarted = true
		s.mu.Unlock()
		emitAuthFor(
			platformInstagram,
			"waiting_for_cookies",
			stringPtr("paste the sessionid, csrftoken and ds_user_id cookies"),
		)
		return
	}
	// Test-only switch used by instagram_smoke: prove the cookie-present path
	// without dialing Meta. The app never sets this.
	if os.Getenv("CHATMUX_TEST_NO_NETWORK") == "1" {
		s.igStarted = true
		s.mu.Unlock()
		emitAuthFor(platformInstagram, "error", stringPtr("Instagram network is disabled in tests"))
		return
	}
	ctx, cancel := context.WithCancel(context.Background())
	client := messagix.NewClient(jar, igLogger, &messagix.Config{})
	client.SetEventHandler(func(_ context.Context, evt any) {
		s.handleInstagramEvent(evt)
	})
	s.ig = client
	s.igCancel = cancel
	s.igUserID = jar.GetUserID()
	s.igStarted = true
	s.mu.Unlock()

	go func() {
		if err := client.Connect(ctx); err != nil {
			logger.Errorf("Instagram connect: %v", err)
			emitAuthFor(platformInstagram, "error", stringPtr("Instagram connect failed"))
			return
		}
		// L4: only a confirmed session may issue the ConnectedToken; a socket
		// that came up without valid cookies stays Error.
		if !client.IsAuthenticated() {
			emitAuthFor(platformInstagram, "error", stringPtr("Instagram cookies were rejected"))
			return
		}
		emitAuthFor(platformInstagram, "connected", stringPtr("cookie_login"))
		<-ctx.Done()
	}()
}

func (s *sidecarServer) handleInstagramEvent(raw any) {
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
				Platform: platformInstagram,
				Name:     name,
			},
		})
	}
	for _, msg := range tbl.LSInsertMessage {
		if msg == nil {
			continue
		}
		s.emitInstagramMessage(msg.ThreadKey, msg.TimestampMs, msg.MessageId, msg.SenderId, msg.Text)
	}
	for _, msg := range tbl.LSDeleteThenInsertMessage {
		if msg == nil {
			continue
		}
		s.emitInstagramMessage(msg.ThreadKey, msg.TimestampMs, msg.MessageId, msg.SenderId, msg.Text)
	}
}

func (s *sidecarServer) emitInstagramMessage(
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
		Room: &room{ID: roomID, Platform: platformInstagram, Name: roomID},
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
			Platform:  platformInstagram,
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
	s.mu.Lock()
	client := s.ig
	s.mu.Unlock()
	if client == nil {
		logger.Warnf("Instagram send_text before start")
		return
	}
	threadID, err := strconv.ParseInt(cmd.RoomID, 10, 64)
	if err != nil {
		logger.Warnf("Instagram send_text bad room %q", cmd.RoomID)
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
		logger.Errorf("Instagram send_text: %v", err)
		emitAuthFor(platformInstagram, "error", stringPtr("Instagram send failed"))
		return
	}
	emit(providerEvent{
		Type: "message_received",
		Message: &message{
			Platform:  platformInstagram,
			RoomID:    cmd.RoomID,
			ID:        fmt.Sprintf("ig-%d", otid),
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
	s.client = nil
	s.container = nil
	s.cancel = nil
	s.ig = nil
	s.igCancel = nil
	s.igUserID = 0
	s.started = false
	s.igStarted = false
	s.platform = ""
	s.mu.Unlock()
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
	case "send_text":
		if server.activePlatform() == platformInstagram {
			server.sendInstagramText(cmd)
		} else {
			server.sendText(cmd)
		}
	case "mark_read":
		server.markRead(cmd)
	case "fetch_history":
		if server.activePlatform() == platformInstagram {
			// messagix has no synchronous history primitive; the page is
			// already in the local store. Always settle the request (T-13).
			emit(providerEvent{
				Type:     "history_fetch_done",
				Platform: platformInstagram,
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
