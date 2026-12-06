package main

// T-33: app-state sync after connect.
//
// The one-time HistorySync and the app-state patches are separate streams. A
// fresh link whose history sync was missed still has app state to fetch:
// contact full names, pins, mutes, archive flags and group subjects. We pull
// every patch name once per process and seed the chat list from contacts when
// history did not arrive.

import (
	"context"
	"strings"
	"time"

	"go.mau.fi/whatsmeow/appstate"
	"go.mau.fi/whatsmeow/types"
	"go.mau.fi/whatsmeow/types/events"
)

// afterConnect runs on every Connected. The app-state fetch retries while a
// patch version is still 0 (bounded backoff) and the whole pass is rate-limited
// to one per 5 s, so a reconnect storm cannot hammer the server.
func (s *sidecarServer) afterConnect() {
	s.mu.Lock()
	recent := !s.appStateAt.IsZero() && time.Since(s.appStateAt) < 5*time.Second
	if !recent {
		s.appStateAt = time.Now()
	}
	seed := s.seedContacts
	s.mu.Unlock()
	if !recent {
		s.fetchAppState()
	}
	if seed {
		s.emitContactsAsRooms()
	}
}

func (s *sidecarServer) fetchAppState() {
	s.mu.Lock()
	client := s.client
	seed := s.seedContacts
	s.mu.Unlock()
	if client == nil || client.Store == nil || client.Store.AppState == nil {
		return
	}
	// A full sync normally suppresses events; when seeding the chat list we
	// want Contact/Pin/Mute/Archive events too.
	client.EmitAppStateEventsOnFullSync = seed
	ctx, cancel := context.WithTimeout(context.Background(), 60*time.Second)
	defer cancel()
	for attempt := 0; attempt < 3; attempt++ {
		pending := false
		for _, name := range appstate.AllPatchNames {
			if version, _, err := client.Store.AppState.GetAppStateVersion(ctx, string(name)); err == nil && version > 0 {
				continue
			}
			if err := client.FetchAppState(ctx, name, true, false); err != nil {
				logger.Warnf("app state %s: %v", name, redactLog(err.Error()))
			}
			if version, _, err := client.Store.AppState.GetAppStateVersion(ctx, string(name)); err == nil && version > 0 {
				continue
			}
			pending = true
		}
		if !pending {
			break
		}
		time.Sleep(time.Duration(1<<attempt) * time.Second)
	}
	logger.Infof("app state sync finished")
}

func (s *sidecarServer) handleAppStateSyncComplete(evt *events.AppStateSyncComplete) {
	if evt == nil {
		return
	}
	s.mu.Lock()
	seed := s.seedContacts
	s.mu.Unlock()
	if seed && evt.Name == appstate.WAPatchCriticalUnblockLow {
		s.emitContactsAsRooms()
	}
}

// handleContact applies a contact full name from app state. The precedence is
// full_name > first/push > JID.
func (s *sidecarServer) handleContact(evt *events.Contact) {
	if evt == nil || evt.Action == nil || evt.JID.IsEmpty() {
		return
	}
	full := strings.TrimSpace(evt.Action.GetFullName())
	first := strings.TrimSpace(evt.Action.GetFirstName())
	name := preferredName(full, first, "")
	if name == "" {
		return
	}
	if full != "" {
		s.rememberFullName(evt.JID.String(), full)
	}
	if first != "" {
		s.rememberName(evt.JID.String(), first)
	}
	if alt := evt.Action.GetLidJID(); alt != "" {
		if full != "" {
			s.rememberFullName(alt, full)
		}
		if first != "" {
			s.rememberName(alt, first)
		}
	}
	s.persistContactName(evt.JID.String(), first, full)
	s.emitContact(evt.JID.String(), full, first)
	s.emitContactRoom(evt.JID)
}

// emitContact sends the two names separately; the UI resolves precedence.
func (s *sidecarServer) emitContact(jid, full, push string) {
	if strings.TrimSpace(jid) == "" {
		return
	}
	event := providerEvent{Type: "contact_upserted", Platform: platformWhatsApp, RoomID: jid}
	if full != "" {
		event.FullName = &full
	}
	if push != "" {
		event.PushName = &push
	}
	emit(event)
}

func (s *sidecarServer) handlePin(evt *events.Pin) {
	if evt == nil || evt.JID.IsEmpty() {
		return
	}
	s.emitContactRoom(evt.JID)
}

func (s *sidecarServer) handleMute(evt *events.Mute) {
	if evt == nil || evt.JID.IsEmpty() {
		return
	}
	s.emitContactRoom(evt.JID)
}

func (s *sidecarServer) handleArchive(evt *events.Archive) {
	if evt == nil || evt.JID.IsEmpty() {
		return
	}
	s.emitContactRoom(evt.JID)
}

// emitContactRoom upserts one chat from app state, so the list is not empty
// while history is missing.
func (s *sidecarServer) emitContactRoom(jid types.JID) {
	if jid.IsEmpty() || s.roomCount() >= 512 {
		return
	}
	name := s.roomName(jid)
	if name == "" {
		return
	}
	s.markRoom(jid.String())
	emit(providerEvent{
		Type: "room_upserted",
		Room: &room{ID: jid.String(), Platform: platformWhatsApp, Name: name},
	})
}

// emitContactsAsRooms seeds the chat list from the contact store. It is the
// fallback for a linked device whose HistorySync was missed.
func (s *sidecarServer) emitContactsAsRooms() {
	s.mu.Lock()
	client := s.client
	s.mu.Unlock()
	if client == nil || client.Store == nil || client.Store.Contacts == nil {
		return
	}
	if s.roomCount() > 0 {
		return
	}
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	contacts, err := client.Store.Contacts.GetAllContacts(ctx)
	if err != nil {
		logger.Warnf("list contacts: %v", redactLog(err.Error()))
		return
	}
	for jid, info := range contacts {
		if s.roomCount() >= 512 {
			return
		}
		if jid.Server != types.DefaultUserServer && jid.Server != types.HiddenUserServer {
			continue
		}
		full := strings.TrimSpace(info.FullName)
		push := firstNonEmpty(info.FirstName, info.PushName)
		if full == "" && push == "" {
			continue
		}
		if full != "" {
			s.rememberFullName(jid.String(), full)
		}
		if push != "" {
			s.rememberName(jid.String(), push)
		}
		s.emitContact(jid.String(), full, push)
		s.emitContactRoom(jid)
	}
}

// preferredName mirrors `app_state_name` in spec/LAWS.bend: full_name over
// push_name over the JID fallback. Empty values are skipped.
func preferredName(full, push, jid string) string {
	for _, candidate := range []string{full, push} {
		if trimmed := strings.TrimSpace(candidate); trimmed != "" {
			return trimmed
		}
	}
	return strings.TrimSpace(jid)
}
