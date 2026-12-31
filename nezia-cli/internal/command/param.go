package command

import (
	"fmt"
	"math"
	"strconv"

	"jp.nezia/nezia-cli/internal/client"
	neziav1 "jp.nezia/nezia-cli/internal/gen/neziav1"
	"jp.nezia/nezia-cli/internal/output"
)

// cmdParam は param サブコマンド群のディスパッチ。現状は set のみ。
//
// 負の値 (-5) がフラグと解釈されないよう、flag を使わずに読む。
func cmdParam(env *Env, args []string) int {
	if len(args) < 3 || args[0] != "set" || len(args)%2 == 0 {
		return env.fail(&client.CodedError{
			Code: "INVALID_ARGUMENT",
			Msg:  "usage: param set <name> <value> [<name> <value>...]",
			Exit: client.ExitAppErr,
		})
	}
	req := &neziav1.SetGameParamsRequest{}
	for i := 1; i < len(args); i += 2 {
		v, err := strconv.ParseFloat(args[i+1], 32)
		if err != nil || math.IsNaN(v) {
			return env.fail(&client.CodedError{
				Code: "INVALID_ARGUMENT",
				Msg:  fmt.Sprintf("%q is not a number", args[i+1]),
				Exit: client.ExitAppErr,
			})
		}
		req.Values = append(req.Values, &neziav1.GameParamValue{Name: args[i], Value: float32(v)})
	}
	c, err := env.dial()
	if err != nil {
		return env.fail(err)
	}
	ctx, cancel := env.Opts.Context()
	defer cancel()
	resp, err := c.PD.SetGameParams(ctx, req)
	if err != nil {
		return env.fail(client.MapRPCError(err))
	}
	if u := resp.GetUndefined(); len(u) > 0 {
		env.Format.OK(env.Stdout, output.KV{Key: "undefined", Value: u})
	} else {
		env.Format.OK(env.Stdout)
	}
	return client.ExitOK
}
