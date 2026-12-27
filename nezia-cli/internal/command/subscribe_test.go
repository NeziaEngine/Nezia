package command

import (
	"strings"
	"testing"

	"jp.nezia/nezia-cli/internal/client"
	neziav1 "jp.nezia/nezia-cli/internal/gen/neziav1"
	"jp.nezia/nezia-cli/internal/output"
)

// streamingDaemon は SubscribeNotifications で固定の通知列を流して閉じるフェイク。
// 受け取った要求の種類を kinds に記録する。
type streamingDaemon struct {
	fakeDaemon
	notifications []*neziav1.Notification
	kinds         []neziav1.NotificationKind
}

func (s *streamingDaemon) SubscribeNotifications(
	req *neziav1.SubscribeNotificationsRequest,
	stream neziav1.PreviewDaemon_SubscribeNotificationsServer,
) error {
	s.kinds = req.GetKinds()
	for _, n := range s.notifications {
		if err := stream.Send(n); err != nil {
			return err
		}
	}
	return nil // ストリームを正常に閉じる → cli 側は EOF で exit 0
}

func TestSubscribeEmitsJSONLAndExitsOnEOF(t *testing.T) {
	p := &neziav1.PlayingHandle{Index: 12, Generation: 4}
	fake := &streamingDaemon{
		notifications: []*neziav1.Notification{
			{Kind: &neziav1.Notification_VoiceEnded{
				VoiceEnded: &neziav1.VoiceEnded{Playing: p, Reason: neziav1.EndReason_END_REASON_STOP_ALL},
			}},
			{Kind: &neziav1.Notification_EventEnded{EventEnded: &neziav1.EventEnded{Playing: p}}},
			{Kind: &neziav1.Notification_LoopWrapped{LoopWrapped: &neziav1.LoopWrapped{Playing: p, Count: 3}}},
			{Kind: &neziav1.Notification_FilteredVoiceOverflow{FilteredVoiceOverflow: &neziav1.FilteredVoiceOverflow{Count: 2}}},
			{Kind: &neziav1.Notification_SubscriberLagged{
				SubscriberLagged: &neziav1.SubscriberLagged{NotificationsDropped: 7},
			}},
		},
	}
	env, stdout := newEnv(t, fake, output.JSON)
	if code := Dispatch(env, "subscribe", nil); code != client.ExitOK {
		t.Fatalf("exit=%d", code)
	}
	if fake.kinds != nil {
		t.Errorf("--kinds 省略で既定の種類 (空): %v", fake.kinds)
	}
	want := []string{
		`{"ok":true,"notification":"voice_ended","playing":"12-4","reason":"stop_all"}`,
		`{"ok":true,"notification":"event_ended","playing":"12-4"}`,
		`{"ok":true,"notification":"loop_wrapped","playing":"12-4","count":3}`,
		`{"ok":true,"notification":"filtered_voice_overflow","count":2}`,
		`{"ok":true,"notification":"subscriber_lagged","notifications_dropped":7}`,
	}
	lines := strings.Split(strings.TrimSpace(stdout.String()), "\n")
	if len(lines) != len(want) {
		t.Fatalf("expected %d lines, got %d: %q", len(want), len(lines), stdout.String())
	}
	for i := range want {
		if lines[i] != want[i] {
			t.Errorf("line%d=%q want %q", i, lines[i], want[i])
		}
	}
}

func TestSubscribeKindsFlag(t *testing.T) {
	fake := &streamingDaemon{}
	env, _ := newEnv(t, fake, output.JSON)
	if code := Dispatch(env, "subscribe", []string{"--kinds", "voice_started, loop_wrapped"}); code != client.ExitOK {
		t.Fatalf("exit=%d", code)
	}
	want := []neziav1.NotificationKind{
		neziav1.NotificationKind_NOTIFICATION_KIND_VOICE_STARTED,
		neziav1.NotificationKind_NOTIFICATION_KIND_LOOP_WRAPPED,
	}
	if len(fake.kinds) != 2 || fake.kinds[0] != want[0] || fake.kinds[1] != want[1] {
		t.Errorf("kinds=%v", fake.kinds)
	}

	env, _ = newEnv(t, fake, output.JSON)
	if code := Dispatch(env, "subscribe", []string{"--kinds", "nope"}); code != client.ExitAppErr {
		t.Errorf("unknown kind: exit=%d", code)
	}
}

func TestSubscribeTextFormat(t *testing.T) {
	fake := &streamingDaemon{
		notifications: []*neziav1.Notification{
			{Kind: &neziav1.Notification_PlayFailed{PlayFailed: &neziav1.PlayFailed{
				Playing: &neziav1.PlayingHandle{Index: 1, Generation: 0},
				Reason:  neziav1.PlayFailReason_PLAY_FAIL_REASON_VOICE_LIMIT,
			}}},
		},
	}
	env, stdout := newEnv(t, fake, output.Text)
	if code := Dispatch(env, "subscribe", nil); code != client.ExitOK {
		t.Fatalf("exit=%d", code)
	}
	if got := stdout.String(); got != "ok notification=play_failed playing=1-0 reason=voice_limit\n" {
		t.Errorf("stdout=%q", got)
	}
}
