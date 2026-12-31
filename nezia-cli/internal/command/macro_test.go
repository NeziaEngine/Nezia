package command

import (
	"context"
	"encoding/json"
	"testing"

	"google.golang.org/protobuf/encoding/protojson"

	neziav1 "jp.nezia/nezia-cli/internal/gen/neziav1"
	"jp.nezia/nezia-cli/internal/output"
)

type macroDaemon struct {
	fakeDaemon
	last *neziav1.ResolveMacroRequest
}

func (m *macroDaemon) ListMacros(context.Context, *neziav1.ListMacrosRequest) (*neziav1.ListMacrosResponse, error) {
	return &neziav1.ListMacrosResponse{Macros: []*neziav1.MacroInfo{{Name: "distance", Label: "距離感"}}}, nil
}

func (m *macroDaemon) ResolveMacro(
	_ context.Context, req *neziav1.ResolveMacroRequest,
) (*neziav1.ResolveMacroResponse, error) {
	m.last = req
	resp := &neziav1.ResolveMacroResponse{Effects: []*neziav1.EffectDef{{
		Enabled: true,
		Params:  &neziav1.EffectDef_Reverb{Reverb: &neziav1.ReverbParams{Wet: 0, Dry: 1}},
	}}}
	if req.GetPoints() > 0 {
		resp.Curves = []*neziav1.MacroCurve{{Effect: 0, EffectParam: 2, Curve: []float32{0, 0.5}}}
	}
	return resp, nil
}

func TestMacroList(t *testing.T) {
	env, stdout := newEnv(t, &macroDaemon{}, output.JSON)
	if code := Dispatch(env, "macro", []string{"list"}); code != 0 {
		t.Fatalf("exit=%d", code)
	}
	want := `{"ok":true,"macros":[{"name":"distance","label":"距離感","description":"","sound":false,"soundLowPassLink":false}]}` + "\n"
	if got := stdout.String(); got != want {
		t.Errorf("stdout=%q", got)
	}
}

// 結果のエフェクトは、mixer load の JSON にそのまま貼れる。0 も省略しない。
func TestMacroResolveOutputIsMixerJSON(t *testing.T) {
	fake := &macroDaemon{}
	env, stdout := newEnv(t, fake, output.JSON)
	if code := Dispatch(env, "macro", []string{"resolve", "distance", "0", "--points", "2"}); code != 0 {
		t.Fatalf("exit=%d", code)
	}
	if fake.last.GetName() != "distance" || fake.last.GetAmount() != 0 || fake.last.GetPoints() != 2 {
		t.Errorf("request=%v", fake.last)
	}
	var out struct {
		Effects []json.RawMessage
		Curves  []struct {
			Effect, EffectParam *int
			Curve               []float64
		}
	}
	if err := json.Unmarshal([]byte(stdout.String()), &out); err != nil {
		t.Fatal(err)
	}
	def := &neziav1.EffectDef{}
	if err := protojson.Unmarshal(out.Effects[0], def); err != nil || def.GetReverb().GetDry() != 1 {
		t.Errorf("effect=%s err=%v", out.Effects[0], err)
	}
	if c := out.Curves[0]; c.Effect == nil || *c.EffectParam != 2 || len(c.Curve) != 2 {
		t.Errorf("stdout=%q", stdout.String())
	}
}

func TestMacroResolveDefaultsToFullAmount(t *testing.T) {
	fake := &macroDaemon{}
	env, _ := newEnv(t, fake, output.JSON)
	if code := Dispatch(env, "macro", []string{"resolve", "distance"}); code != 0 || fake.last.GetAmount() != 1 {
		t.Errorf("exit=%d request=%v", code, fake.last)
	}
}

func TestMacroRejectsBadArguments(t *testing.T) {
	for _, args := range [][]string{
		nil, {"nope"}, {"list", "x"}, {"resolve"}, {"resolve", "muffle", "x"}, {"resolve", "muffle", "1", "2"},
	} {
		fake := &macroDaemon{}
		env, _ := newEnv(t, fake, output.JSON)
		if code := Dispatch(env, "macro", args); code != 1 || fake.last != nil {
			t.Errorf("%v: exit=%d sent=%v", args, code, fake.last)
		}
	}
}
