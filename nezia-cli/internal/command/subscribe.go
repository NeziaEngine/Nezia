package command

import (
	"context"
	"errors"
	"flag"
	"fmt"
	"io"
	"strings"

	"jp.nezia/nezia-cli/internal/client"
	neziav1 "jp.nezia/nezia-cli/internal/gen/neziav1"
	"jp.nezia/nezia-cli/internal/output"
)

// notificationKinds は --kinds に書ける名前 → proto の種類。
var notificationKinds = map[string]neziav1.NotificationKind{
	"voice_ended":             neziav1.NotificationKind_NOTIFICATION_KIND_VOICE_ENDED,
	"streaming_underrun":      neziav1.NotificationKind_NOTIFICATION_KIND_STREAMING_UNDERRUN,
	"capture_overflow":        neziav1.NotificationKind_NOTIFICATION_KIND_CAPTURE_OVERFLOW,
	"event_ended":             neziav1.NotificationKind_NOTIFICATION_KIND_EVENT_ENDED,
	"user_notify":             neziav1.NotificationKind_NOTIFICATION_KIND_USER_NOTIFY,
	"event_failed":            neziav1.NotificationKind_NOTIFICATION_KIND_EVENT_FAILED,
	"event_started":           neziav1.NotificationKind_NOTIFICATION_KIND_EVENT_STARTED,
	"play_failed":             neziav1.NotificationKind_NOTIFICATION_KIND_PLAY_FAILED,
	"container_picked":        neziav1.NotificationKind_NOTIFICATION_KIND_CONTAINER_PICKED,
	"snapshot_fade_completed": neziav1.NotificationKind_NOTIFICATION_KIND_SNAPSHOT_FADE_COMPLETED,
	"device_lost":             neziav1.NotificationKind_NOTIFICATION_KIND_DEVICE_LOST,
	"voice_started":           neziav1.NotificationKind_NOTIFICATION_KIND_VOICE_STARTED,
	"voice_virtualized":       neziav1.NotificationKind_NOTIFICATION_KIND_VOICE_VIRTUALIZED,
	"voice_restored":          neziav1.NotificationKind_NOTIFICATION_KIND_VOICE_RESTORED,
	"loop_wrapped":            neziav1.NotificationKind_NOTIFICATION_KIND_LOOP_WRAPPED,
	"filtered_voice_overflow": neziav1.NotificationKind_NOTIFICATION_KIND_FILTERED_VOICE_OVERFLOW,
	"param_voice_overflow":    neziav1.NotificationKind_NOTIFICATION_KIND_PARAM_VOICE_OVERFLOW,
}

// parseKinds は "a,b" を proto の種類の列にする。空文字列は nil (既定の種類)。
func parseKinds(s string) ([]neziav1.NotificationKind, error) {
	if strings.TrimSpace(s) == "" {
		return nil, nil
	}
	var kinds []neziav1.NotificationKind
	for _, name := range strings.Split(s, ",") {
		k, ok := notificationKinds[strings.TrimSpace(name)]
		if !ok {
			return nil, &client.CodedError{
				Code: "INVALID_ARGUMENT",
				Msg:  fmt.Sprintf("unknown notification kind %q", name),
				Exit: client.ExitAppErr,
			}
		}
		kinds = append(kinds, k)
	}
	return kinds, nil
}

// cmdSubscribe はエンジンの通知を 1 通知 1 行 (JSONL) で stdout に流し続ける。
// daemon が終了するかクライアントが切断されるまでブロックする。
// --timeout はストリームには適用しない (購読は長寿命が前提のため)。
func cmdSubscribe(env *Env, args []string) int {
	fs := flag.NewFlagSet("subscribe", flag.ContinueOnError)
	fs.SetOutput(env.Stderr)
	kindsFlag := fs.String("kinds", "", "受け取る種類 (カンマ区切り、省略 = 既定の種類)")
	if _, err := parseAnywhere(fs, args); err != nil {
		return client.ExitAppErr
	}
	kinds, err := parseKinds(*kindsFlag)
	if err != nil {
		return env.fail(err)
	}
	c, err := env.dial()
	if err != nil {
		return env.fail(err)
	}
	// 長寿命ストリームなので Options.Context (デフォルト 10s) は使わない。
	ctx := context.Background()
	stream, err := c.PD.SubscribeNotifications(ctx, &neziav1.SubscribeNotificationsRequest{Kinds: kinds})
	if err != nil {
		return env.fail(client.MapRPCError(err))
	}
	for {
		n, err := stream.Recv()
		if err != nil {
			// daemon 側のストリーム終了 (daemon 停止など) は正常終了として扱う。
			if errors.Is(err, io.EOF) {
				return client.ExitOK
			}
			return env.fail(client.MapRPCError(err))
		}
		emitNotification(env, n)
	}
}

func playingKV(p *neziav1.PlayingHandle) output.KV {
	h := client.Handle{Index: p.GetIndex(), Generation: p.GetGeneration()}
	return output.KV{Key: "playing", Value: h.String()}
}

// enumName は proto の列挙子名から接頭辞を外して小文字にする
// (例: END_REASON_STOP_ALL → stop_all)。
func enumName(full, prefix string) string {
	return strings.ToLower(strings.TrimPrefix(full, prefix))
}

// emitNotification は通知を 1 行で出力する。種類は "notification" キーで表す。
func emitNotification(env *Env, n *neziav1.Notification) {
	kv := func(name string, rest ...output.KV) {
		env.Format.OK(env.Stdout, append([]output.KV{{Key: "notification", Value: name}}, rest...)...)
	}
	switch k := n.GetKind().(type) {
	case *neziav1.Notification_VoiceEnded:
		kv("voice_ended", playingKV(k.VoiceEnded.GetPlaying()),
			output.KV{Key: "reason", Value: enumName(k.VoiceEnded.GetReason().String(), "END_REASON_")})
	case *neziav1.Notification_StreamingUnderrun:
		b := k.StreamingUnderrun.GetBuffer()
		h := client.Handle{Index: b.GetIndex(), Generation: b.GetGeneration()}
		kv("streaming_underrun", output.KV{Key: "buffer", Value: h.String()})
	case *neziav1.Notification_CaptureOverflow:
		kv("capture_overflow", output.KV{Key: "dropped_samples", Value: k.CaptureOverflow.GetDroppedSamples()})
	case *neziav1.Notification_EventEnded:
		kv("event_ended", playingKV(k.EventEnded.GetPlaying()))
	case *neziav1.Notification_UserNotify:
		kv("user_notify", playingKV(k.UserNotify.GetPlaying()),
			output.KV{Key: "tag", Value: k.UserNotify.GetTag()})
	case *neziav1.Notification_EventFailed:
		kv("event_failed", playingKV(k.EventFailed.GetPlaying()),
			output.KV{Key: "reason", Value: enumName(k.EventFailed.GetReason().String(), "EVENT_FAIL_REASON_")})
	case *neziav1.Notification_EventStarted:
		kv("event_started", playingKV(k.EventStarted.GetPlaying()))
	case *neziav1.Notification_PlayFailed:
		kv("play_failed", playingKV(k.PlayFailed.GetPlaying()),
			output.KV{Key: "reason", Value: enumName(k.PlayFailed.GetReason().String(), "PLAY_FAIL_REASON_")})
	case *neziav1.Notification_ContainerPicked:
		kv("container_picked", playingKV(k.ContainerPicked.GetPlaying()),
			output.KV{Key: "index", Value: k.ContainerPicked.GetIndex()})
	case *neziav1.Notification_SnapshotFadeCompleted:
		s := k.SnapshotFadeCompleted.GetSnapshot()
		h := client.Handle{Index: s.GetIndex(), Generation: s.GetGeneration()}
		kv("snapshot_fade_completed", output.KV{Key: "snapshot", Value: h.String()})
	case *neziav1.Notification_DeviceLost:
		kv("device_lost")
	case *neziav1.Notification_VoiceStarted:
		kv("voice_started", playingKV(k.VoiceStarted.GetPlaying()))
	case *neziav1.Notification_VoiceVirtualized:
		kv("voice_virtualized", playingKV(k.VoiceVirtualized.GetPlaying()))
	case *neziav1.Notification_VoiceRestored:
		kv("voice_restored", playingKV(k.VoiceRestored.GetPlaying()))
	case *neziav1.Notification_LoopWrapped:
		kv("loop_wrapped", playingKV(k.LoopWrapped.GetPlaying()),
			output.KV{Key: "count", Value: k.LoopWrapped.GetCount()})
	case *neziav1.Notification_FilteredVoiceOverflow:
		kv("filtered_voice_overflow", output.KV{Key: "count", Value: k.FilteredVoiceOverflow.GetCount()})
	case *neziav1.Notification_ParamVoiceOverflow:
		kv("param_voice_overflow", output.KV{Key: "count", Value: k.ParamVoiceOverflow.GetCount()})
	case *neziav1.Notification_SubscriberLagged:
		kv("subscriber_lagged", output.KV{Key: "notifications_dropped", Value: k.SubscriberLagged.GetNotificationsDropped()})
	default:
		// 未知の種類 (新しい daemon + 古い cli)。種類だけ通知して継続する。
		kv("unknown")
	}
}
