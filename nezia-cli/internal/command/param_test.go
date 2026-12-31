package command

import (
	"context"
	"os"
	"path/filepath"
	"testing"

	neziav1 "jp.nezia/nezia-cli/internal/gen/neziav1"
	"jp.nezia/nezia-cli/internal/output"
)

type paramDaemon struct {
	fakeDaemon
	last      *neziav1.SetGameParamsRequest
	undefined []string
}

func (p *paramDaemon) SetGameParams(
	_ context.Context, req *neziav1.SetGameParamsRequest,
) (*neziav1.SetGameParamsResponse, error) {
	p.last = req
	return &neziav1.SetGameParamsResponse{Undefined: p.undefined}, nil
}

func TestParamSet(t *testing.T) {
	fake := &paramDaemon{}
	env, stdout := newEnv(t, fake, output.JSON)
	if code := Dispatch(env, "param", []string{"set", "temp", "-5", "rpm", "3500.5"}); code != 0 {
		t.Fatalf("exit=%d", code)
	}
	v := fake.last.GetValues()
	if len(v) != 2 || v[0].GetName() != "temp" || v[0].GetValue() != -5 || v[1].GetValue() != 3500.5 {
		t.Errorf("values=%v", v)
	}
	if got := stdout.String(); got != `{"ok":true}`+"\n" {
		t.Errorf("stdout=%q", got)
	}

	fake.undefined = []string{"typo"}
	env, stdout = newEnv(t, fake, output.JSON)
	if code := Dispatch(env, "param", []string{"set", "typo", "1"}); code != 0 {
		t.Fatalf("exit=%d", code)
	}
	if got := stdout.String(); got != `{"ok":true,"undefined":["typo"]}`+"\n" {
		t.Errorf("stdout=%q", got)
	}
}

func TestParamSetRejectsBadArguments(t *testing.T) {
	for _, args := range [][]string{
		nil, {"set"}, {"set", "a"}, {"get", "a", "1"}, {"set", "a", "x"}, {"set", "a", "NaN"},
		{"set", "a", "1", "b"},
	} {
		fake := &paramDaemon{}
		env, _ := newEnv(t, fake, output.JSON)
		if code := Dispatch(env, "param", args); code != 1 || fake.last != nil {
			t.Errorf("%v: exit=%d sent=%v", args, code, fake.last)
		}
	}
}

func TestContainerCreateForwardsClipParams(t *testing.T) {
	path := filepath.Join(t.TempDir(), "clip.json")
	if err := os.WriteFile(path, []byte(clipJSON), 0o644); err != nil {
		t.Fatal(err)
	}
	fake := &mixerDaemon{}
	env, _ := newEnv(t, fake, output.JSON)
	if code := Dispatch(env, "container", []string{"create", "0-0", "1-0", "--clip", path}); code != 0 {
		t.Fatalf("exit=%d", code)
	}
	if len(fake.lastChildren) != 2 || fake.lastContainerClip.GetPriority() != 32 {
		t.Errorf("children=%v clip=%v", fake.lastChildren, fake.lastContainerClip)
	}
}
