package command

import (
	"encoding/json"
	"flag"
	"fmt"
	"math"
	"strconv"

	"google.golang.org/protobuf/encoding/protojson"
	"google.golang.org/protobuf/proto"

	"jp.nezia/nezia-cli/internal/client"
	neziav1 "jp.nezia/nezia-cli/internal/gen/neziav1"
	"jp.nezia/nezia-cli/internal/output"
)

const macroUsage = "usage: macro list | macro resolve <name> [amount 0..1] [--points n]"

// cmdMacro は意図マクロ (「こもり」などの意図をエフェクトの設定に変える) のディスパッチ。
func cmdMacro(env *Env, args []string) int {
	if len(args) == 0 {
		return env.failMacroUsage()
	}
	switch args[0] {
	case "list":
		if len(args) != 1 {
			return env.failMacroUsage()
		}
		return cmdMacroList(env)
	case "resolve":
		return cmdMacroResolve(env, args[1:])
	default:
		return env.failMacroUsage()
	}
}

func (e *Env) failMacroUsage() int {
	return e.fail(&client.CodedError{Code: "INVALID_ARGUMENT", Msg: macroUsage, Exit: client.ExitAppErr})
}

func cmdMacroList(env *Env) int {
	c, err := env.dial()
	if err != nil {
		return env.fail(err)
	}
	ctx, cancel := env.Opts.Context()
	defer cancel()
	resp, err := c.PD.ListMacros(ctx, &neziav1.ListMacrosRequest{})
	if err != nil {
		return env.fail(client.MapRPCError(err))
	}
	macros, err := protoList(resp.GetMacros())
	if err != nil {
		return env.fail(err)
	}
	env.Format.OK(env.Stdout, output.KV{Key: "macros", Value: macros})
	return client.ExitOK
}

func cmdMacroResolve(env *Env, args []string) int {
	fs := flag.NewFlagSet("macro resolve", flag.ContinueOnError)
	fs.SetOutput(env.Stderr)
	points := fs.Uint("points", 0, "also return each moving parameter as a table of n points")
	pos, err := parseAnywhere(fs, args)
	if err != nil {
		return client.ExitAppErr
	}
	if len(pos) < 1 || len(pos) > 2 || *points > math.MaxUint32 {
		return env.failMacroUsage()
	}
	amount := 1.0
	if len(pos) == 2 {
		if amount, err = strconv.ParseFloat(pos[1], 32); err != nil {
			return env.fail(&client.CodedError{
				Code: "INVALID_ARGUMENT",
				Msg:  fmt.Sprintf("%q is not a number", pos[1]),
				Exit: client.ExitAppErr,
			})
		}
	}
	c, err := env.dial()
	if err != nil {
		return env.fail(err)
	}
	ctx, cancel := env.Opts.Context()
	defer cancel()
	resp, err := c.PD.ResolveMacro(ctx, &neziav1.ResolveMacroRequest{
		Name: pos[0], Amount: float32(amount), Points: uint32(*points),
	})
	if err != nil {
		return env.fail(client.MapRPCError(err))
	}
	effects, err := protoList(resp.GetEffects())
	if err != nil {
		return env.fail(err)
	}
	kvs := []output.KV{{Key: "effects", Value: effects}}
	if *points > 0 {
		curves, err := protoList(resp.GetCurves())
		if err != nil {
			return env.fail(err)
		}
		kvs = append(kvs, output.KV{Key: "curves", Value: curves})
	}
	env.Format.OK(env.Stdout, kvs...)
	return client.ExitOK
}

// jsonList は protojson の配列。text 形式でも同じ 1 行 JSON で出す。
type jsonList []json.RawMessage

func (l jsonList) String() string {
	b, err := json.Marshal([]json.RawMessage(l))
	if err != nil {
		return "null"
	}
	return string(b)
}

// protoList は、mixer load / --clip の JSON と同じ形 (protojson) にする。0 や false も省略しない。
func protoList[T proto.Message](msgs []T) (jsonList, error) {
	out := make(jsonList, 0, len(msgs))
	for _, m := range msgs {
		b, err := protojson.MarshalOptions{EmitDefaultValues: true}.Marshal(m)
		if err != nil {
			return nil, err
		}
		out = append(out, b)
	}
	return out, nil
}
