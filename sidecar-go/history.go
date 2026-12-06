package main

// T-33: on-demand history and always-settling fetch_history.
//
// whatsmeow has no synchronous history page: we ask our own phone with a
// BuildHistorySyncRequest and the answer arrives as an ON_DEMAND HistorySync
// through the same production handler. Every request is tracked and settled
// exactly once with history_fetch_done (rows, or 0 on timeout), so the UI's
// older-history guard never hangs.

import (
	"context"
	"os"
	"path/filepath"
	"time"

	waHistorySync "go.mau.fi/whatsmeow/proto/waHistorySync"
	"go.mau.fi/whatsmeow/types"
)

const historyFetchTimeout = 15 * time.Second
const historyFetchPerRoom = 5 * time.Second
const historyFetchGlobalWindow = time.Minute
const historyFetchGlobalCap = 20

type historyFetch struct {
	room     string
	deadline time.Time
}

// markRoom records that a chat exists. When no history was imported, the chat
// list is seeded from app-state contacts instead.
func (s *sidecarServer) markRoom(raw string) {
	if raw == "" {
		return
	}
	s.mu.Lock()
	if s.rooms == nil {
		s.rooms = make(map[string]bool)
	}
	s.rooms[raw] = true
	s.mu.Unlock()
}

func (s *sidecarServer) roomCount() int {
	s.mu.Lock()
	defer s.mu.Unlock()
	return len(s.rooms)
}

// rememberInfo keeps the oldest-known message per chat so an on-demand request
// can page backwards from it.
func (s *sidecarServer) rememberInfo(info types.MessageInfo) {
	if info.Chat.IsEmpty() || info.ID == "" {
		return
	}
	s.mu.Lock()
	if s.lastInfo == nil {
		s.lastInfo = make(map[string]types.MessageInfo)
	}
	s.lastInfo[info.Chat.String()] = info
	s.mu.Unlock()
}

// startFetchWatchdog settles requests whose ON_DEMAND response never arrived.
func (s *sidecarServer) startFetchWatchdog() {
	s.fetchOnce.Do(func() {
		go func() {
			ticker := time.NewTicker(time.Second)
			for range ticker.C {
				s.settleExpiredFetches()
			}
		}()
	})
}

// allowFetch enforces one request per room per 5 s and at most 20 per rolling
// minute. It records the request when allowed.
func (s *sidecarServer) allowFetch(room string, now time.Time) bool {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.lastFetch == nil {
		s.lastFetch = make(map[string]time.Time)
	}
	if last, ok := s.lastFetch[room]; ok && now.Sub(last) < historyFetchPerRoom {
		return false
	}
	cutoff := now.Add(-historyFetchGlobalWindow)
	kept := make([]time.Time, 0, len(s.fetchTimes))
	for _, at := range s.fetchTimes {
		if at.After(cutoff) {
			kept = append(kept, at)
		}
	}
	s.fetchTimes = kept
	if len(s.fetchTimes) >= historyFetchGlobalCap {
		return false
	}
	s.lastFetch[room] = now
	s.fetchTimes = append(s.fetchTimes, now)
	return true
}

func (s *sidecarServer) settleExpiredFetches() {
	now := time.Now()
	s.mu.Lock()
	expired := make([]string, 0)
	for room, pending := range s.pending {
		if pending != nil && !now.Before(pending.deadline) {
			expired = append(expired, room)
		}
	}
	s.mu.Unlock()
	for _, room := range expired {
		s.settleRoom(room, 0)
	}
}

func (s *sidecarServer) settleRoom(room string, rows uint32) {
	s.mu.Lock()
	pending := s.pending[room]
	delete(s.pending, room)
	s.mu.Unlock()
	if pending == nil {
		return
	}
	emit(providerEvent{
		Type:     "history_fetch_done",
		Platform: platformWhatsApp,
		RoomID:   room,
		Rows:     rows,
	})
}

// requestOnDemand asks the linked phone for older messages in one chat. It
// always settles, even when no request can be sent.
func (s *sidecarServer) requestOnDemand(cmd sidecarCommand) {
	s.startFetchWatchdog()
	room := cmd.RoomID
	if !s.allowFetch(room, time.Now()) {
		// Throttled: settle with zero rows so the UI never hangs.
		emit(providerEvent{
			Type:     "history_fetch_done",
			Platform: platformWhatsApp,
			RoomID:   room,
			Rows:     0,
		})
		return
	}
	s.mu.Lock()
	client := s.client
	info, known := s.lastInfo[room]
	if s.pending == nil {
		s.pending = make(map[string]*historyFetch)
	}
	s.mu.Unlock()
	if !known && cmd.BeforeID != nil {
		if jid, err := types.ParseJID(room); err == nil {
			info = types.MessageInfo{
				ID: types.MessageID(*cmd.BeforeID),
				MessageSource: types.MessageSource{
					Chat: jid,
				},
				Timestamp: time.Unix(0, 0),
			}
			known = true
		}
	}
	if client == nil || client.Store == nil || client.Store.ID == nil || !known || info.Chat.IsEmpty() {
		emit(providerEvent{
			Type:     "history_fetch_done",
			Platform: platformWhatsApp,
			RoomID:   room,
			Rows:     0,
		})
		return
	}
	count := int(cmd.Limit)
	if count <= 0 {
		count = 50
	}
	if count > 100 {
		count = 100
	}
	s.mu.Lock()
	s.pending[room] = &historyFetch{room: room, deadline: time.Now().Add(historyFetchTimeout)}
	s.mu.Unlock()
	go func() {
		ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
		defer cancel()
		if _, err := client.SendPeerMessage(ctx, client.BuildHistorySyncRequest(&info, count)); err != nil {
			logger.Warnf("on-demand history request: %v", redactLog(err.Error()))
			s.settleRoom(room, 0)
		}
	}()
}

// settleOnDemand settles a pending request when its ON_DEMAND chunk arrives,
// reporting how many rows that chat carried in the chunk.
func (s *sidecarServer) settleOnDemand(data *waHistorySync.HistorySync) {
	for _, conv := range data.GetConversations() {
		jid, err := conversationJID(conv)
		if err != nil {
			continue
		}
		s.settleRoom(jid.String(), uint32(len(conv.GetMessages())))
	}
}

// conversationJID resolves the chat JID of one history conversation, falling
// back to the alternate JIDs older chunks carry.
func conversationJID(conv *waHistorySync.Conversation) (types.JID, error) {
	if conv == nil {
		return types.EmptyJID, errNoChatJID
	}
	if jid, err := types.ParseJID(conv.GetID()); err == nil {
		return jid, nil
	}
	for _, alt := range []string{conv.GetNewJID(), conv.GetOldJID(), conv.GetPnJID(), conv.GetLidJID()} {
		if jid, err := types.ParseJID(alt); err == nil {
			return jid, nil
		}
	}
	return types.EmptyJID, errNoChatJID
}

func (s *sidecarServer) emitNotice(text string) {
	emit(providerEvent{
		Type:     "notice",
		Platform: platformWhatsApp,
		Text:     &text,
		Detail:   &text,
	})
}

// relinkWhatsApp logs the linked device out cleanly and deletes the local
// session, so the supervisor's next run starts a fresh QR scan. The process
// then exits; the Rust supervisor respawns it with an empty store.
func (s *sidecarServer) relinkWhatsApp() {
	s.mu.Lock()
	client := s.client
	container := s.container
	cancel := s.cancel
	dataDir := s.dataDir
	s.client = nil
	s.container = nil
	s.started = false
	s.mu.Unlock()

	logoutOK := true
	if client != nil {
		ctx, done := context.WithTimeout(context.Background(), 15*time.Second)
		if err := client.Logout(ctx); err != nil {
			logoutOK = false
			logger.Warnf("relink logout: %v", redactLog(err.Error()))
		}
		client.Disconnect()
		done()
	}
	if container != nil {
		_ = container.Close()
	}
	if cancel != nil {
		cancel()
	}
	// The local session is cleared even when the network logout failed.
	if dataDir != "" {
		for _, name := range []string{"whatsapp.db", "whatsapp.db-wal", "whatsapp.db-shm"} {
			_ = os.Remove(filepath.Join(dataDir, name))
		}
	}
	if !logoutOK {
		s.emitNotice("Couldn't sign out this device from WhatsApp. On your phone open Linked devices and remove ChatMux.")
	}
	emitAuth("waiting_for_qr", nil)
	emitSyncProgress(platformWhatsApp, syncConnecting, 0, nil)
}
