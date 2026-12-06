package main

// T-33: field-log redaction.
//
// Log files live on disk in the release app, so a line must never carry a
// message body, token, cookie, key, QR payload or a full phone number. Redact
// at the call site with redactLog before handing anything to zerolog.

import (
	"errors"
	"strings"

	"go.mau.fi/whatsmeow/types"
)

var errNoChatJID = errors.New("history conversation has no chat JID")

// redactLog masks phone-like digit runs (>= 7 digits) and long secret-like
// tokens. It mirrors provider_sidecar::redact_log_line.
func redactLog(line string) string {
	var out strings.Builder
	var word strings.Builder
	flush := func() {
		raw := word.String()
		word.Reset()
		if raw == "" {
			return
		}
		digits := 0
		for _, r := range raw {
			if r >= '0' && r <= '9' {
				digits++
			}
		}
		switch {
		case digits >= 7:
			out.WriteString(redactPhone(raw))
		case len(raw) >= 24 && digits > 6:
			out.WriteString(redactToken(raw))
		default:
			out.WriteString(raw)
		}
	}
	for _, r := range line {
		if isLogWord(r) {
			word.WriteRune(r)
		} else {
			flush()
			out.WriteRune(r)
		}
	}
	flush()
	return out.String()
}

func isLogWord(r rune) bool {
	switch {
	case r >= 'a' && r <= 'z', r >= 'A' && r <= 'Z', r >= '0' && r <= '9':
		return true
	case r == '+', r == '_', r == '-', r == '/', r == '=':
		return true
	default:
		return false
	}
}

// redactPhone keeps only the last two digits. Short runs are not phones and
// pass through unchanged.
func redactPhone(raw string) string {
	digits := make([]rune, 0, len(raw))
	for _, r := range raw {
		if r >= '0' && r <= '9' {
			digits = append(digits, r)
		}
	}
	if len(digits) < 7 {
		return raw
	}
	return "+***" + string(digits[len(digits)-2:])
}

func redactToken(_ string) string {
	return "***"
}

// redactJID is a last-resort log label. It never prints the phone number.
func redactJID(jid types.JID) string {
	if jid.IsEmpty() {
		return "***"
	}
	return jid.Server
}
