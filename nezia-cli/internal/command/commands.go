package command

import (
	"flag"
	"fmt"
	"path/filepath"
	"strings"

	"jp.nezia/nezia-cli/internal/client"
	neziav1 "jp.nezia/nezia-cli/internal/gen/neziav1"
	"jp.nezia/nezia-cli/internal/output"
)

// parseAnywhere は位置引数の後に置かれたフラグも解釈する
// (標準 flag は最初の非フラグ引数でパースを打ち切るため)。位置引数を返す。
func parseAnywhere(fs *flag.FlagSet, args []string) ([]string, error) {
	var pos []string
	for {
		if err := fs.Parse(args); err != nil {
			return nil, err
		}
		args = fs.Args()
		if len(args) == 0 {
			return pos, nil
		}
		pos = append(pos, args[0])
		args = args[1:]
	}
}

func cmdPing(env *Env) int {
	c, err := env.dial()
	if err != nil {
		return env.fail(err)
	}
	ctx, cancel := env.Opts.Context()
	defer cancel()
	resp, err := c.PD.Ping(ctx, &neziav1.PingRequest{})
	if err != nil {
		return env.fail(client.MapRPCError(err))
	}
	// version handshake: 不一致は warning (stderr、契約出力は汚さない)。
	// どちらかが dev ビルドの間はスキーマ差の判定にならないため黙る。
	if version != "dev" && !strings.Contains(resp.GetVersion(), "dev") &&
		!strings.Contains(version, "dirty") && resp.GetVersion() != version {
		fmt.Fprintf(env.Stderr, "warning: version mismatch cli=%s daemon=%s\n", version, resp.GetVersion())
	}
	env.Format.OK(env.Stdout, output.KV{Key: "version", Value: resp.GetVersion()})
	return client.ExitOK
}

// bufferStorages は --storage の値。空はエンジンの既定。
var bufferStorages = map[string]neziav1.BufferStorage{
	"":      neziav1.BufferStorage_BUFFER_STORAGE_UNSPECIFIED,
	"adpcm": neziav1.BufferStorage_BUFFER_STORAGE_ADPCM,
	"pcm16": neziav1.BufferStorage_BUFFER_STORAGE_PCM16,
}

// adpcmLayers は --max-layer の値。空は全層。
var adpcmLayers = map[string]neziav1.AdpcmLayer{
	"":     neziav1.AdpcmLayer_ADPCM_LAYER_UNSPECIFIED,
	"base": neziav1.AdpcmLayer_ADPCM_LAYER_BASE,
	"mid":  neziav1.AdpcmLayer_ADPCM_LAYER_MID,
	"high": neziav1.AdpcmLayer_ADPCM_LAYER_HIGH,
}

func cmdLoad(env *Env, args []string) int {
	fs := flag.NewFlagSet("load", flag.ContinueOnError)
	fs.SetOutput(env.Stderr)
	streaming := fs.Bool("streaming", false, "load as streaming buffer (no full decode; for long BGM)")
	bufferSeconds := fs.Float64("buffer-seconds", 0, "streaming ring capacity in seconds (0 = daemon default)")
	storage := fs.String("storage", "", "in-memory format: adpcm | pcm16 (empty = engine default)")
	maxLayer := fs.String("max-layer", "", "highest ADPCM layer to keep: base | mid | high (empty = high)")
	pos, err := parseAnywhere(fs, args)
	if err != nil {
		return client.ExitAppErr
	}
	if len(pos) != 1 {
		return env.fail(&client.CodedError{Code: "INVALID_ARGUMENT", Msg: "usage: load <path> [--streaming] [--buffer-seconds f] [--storage adpcm|pcm16] [--max-layer base|mid|high]", Exit: client.ExitAppErr})
	}
	storageValue, ok := bufferStorages[*storage]
	if !ok {
		return env.fail(&client.CodedError{Code: "INVALID_ARGUMENT", Msg: "--storage must be adpcm or pcm16", Exit: client.ExitAppErr})
	}
	layerValue, ok := adpcmLayers[*maxLayer]
	if !ok {
		return env.fail(&client.CodedError{Code: "INVALID_ARGUMENT", Msg: "--max-layer must be base, mid or high", Exit: client.ExitAppErr})
	}
	// daemon はカレントディレクトリが異なるため絶対パスで送る。
	path, err := filepath.Abs(pos[0])
	if err != nil {
		return env.fail(&client.CodedError{Code: "INVALID_ARGUMENT", Msg: err.Error(), Exit: client.ExitAppErr})
	}
	c, err := env.dial()
	if err != nil {
		return env.fail(err)
	}
	ctx, cancel := env.Opts.Context()
	defer cancel()
	resp, err := c.PD.LoadBuffer(ctx, &neziav1.LoadBufferRequest{
		Path:          path,
		Streaming:     *streaming,
		BufferSeconds: float32(*bufferSeconds),
		Storage:       storageValue,
		MaxLayer:      layerValue,
	})
	if err != nil {
		return env.fail(client.MapRPCError(err))
	}
	b := resp.GetBuffer()
	h := client.Handle{Index: b.GetIndex(), Generation: b.GetGeneration()}
	env.Format.OK(env.Stdout, output.KV{Key: "buffer", Value: h.String()})
	return client.ExitOK
}

func cmdPeaks(env *Env, args []string) int {
	fs := flag.NewFlagSet("peaks", flag.ContinueOnError)
	fs.SetOutput(env.Stderr)
	bins := fs.Int("bins", 256, "number of peak bins (1..4096)")
	pos, err := parseAnywhere(fs, args)
	if err != nil {
		return client.ExitAppErr
	}
	if len(pos) != 1 {
		return env.fail(&client.CodedError{Code: "INVALID_ARGUMENT", Msg: "usage: peaks <path> [--bins n]", Exit: client.ExitAppErr})
	}
	path, err := filepath.Abs(pos[0])
	if err != nil {
		return env.fail(&client.CodedError{Code: "INVALID_ARGUMENT", Msg: err.Error(), Exit: client.ExitAppErr})
	}
	c, err := env.dial()
	if err != nil {
		return env.fail(err)
	}
	ctx, cancel := env.Opts.Context()
	defer cancel()
	resp, err := c.PD.ComputePeaks(ctx, &neziav1.ComputePeaksRequest{Path: path, Bins: uint32(*bins)})
	if err != nil {
		return env.fail(client.MapRPCError(err))
	}
	env.Format.OK(env.Stdout, output.KV{Key: "peaks", Value: resp.GetPeaks()})
	return client.ExitOK
}

func cmdPlay(env *Env, args []string) int {
	fs := flag.NewFlagSet("play", flag.ContinueOnError)
	fs.SetOutput(env.Stderr)
	volume := fs.Float64("volume", 1.0, "linear gain")
	pitch := fs.Float64("pitch", 1.0, "playback rate")
	loop := fs.Bool("loop", false, "loop playback")
	bus := fs.String("bus", "", "target bus name (from mixer load)")
	clipPath := fs.String("clip", "", "clip params JSON file (ClipParams)")
	pos, err := parseAnywhere(fs, args)
	if err != nil {
		return client.ExitAppErr
	}
	if len(pos) != 1 {
		return env.fail(&client.CodedError{Code: "INVALID_ARGUMENT", Msg: "usage: play <buffer> [--volume f] [--pitch f] [--loop] [--bus name]", Exit: client.ExitAppErr})
	}
	h, err := client.ParseHandle(pos[0])
	if err != nil {
		return env.fail(err)
	}
	// --clip: ClipParams (proto) を protojson で読む。JSON スキーマ = proto 定義。
	var clip *neziav1.ClipParams
	if *clipPath != "" {
		clip = &neziav1.ClipParams{}
		if cerr := readProtoJSON(*clipPath, clip); cerr != nil {
			return env.fail(cerr)
		}
	}
	c, err := env.dial()
	if err != nil {
		return env.fail(err)
	}
	ctx, cancel := env.Opts.Context()
	defer cancel()
	resp, err := c.PD.Play(ctx, &neziav1.PlayRequest{
		Buffer:  &neziav1.BufferId{Index: h.Index, Generation: h.Generation},
		Volume:  float32(*volume),
		Pitch:   float32(*pitch),
		Looping: *loop,
		Bus:     *bus,
		Clip:    clip,
	})
	if err != nil {
		return env.fail(client.MapRPCError(err))
	}
	p := resp.GetPlaying()
	ph := client.Handle{Index: p.GetIndex(), Generation: p.GetGeneration()}
	env.Format.OK(env.Stdout, output.KV{Key: "playing", Value: ph.String()})
	return client.ExitOK
}

func cmdStop(env *Env, args []string) int {
	fs := flag.NewFlagSet("stop", flag.ContinueOnError)
	fs.SetOutput(env.Stderr)
	all := fs.Bool("all", false, "stop all playings")
	pos, err := parseAnywhere(fs, args)
	if err != nil {
		return client.ExitAppErr
	}

	c, err := env.dial()
	if err != nil {
		return env.fail(err)
	}
	ctx, cancel := env.Opts.Context()
	defer cancel()

	var accepted bool
	switch {
	case *all && len(pos) == 0:
		resp, err := c.PD.StopAll(ctx, &neziav1.StopAllRequest{})
		if err != nil {
			return env.fail(client.MapRPCError(err))
		}
		accepted = resp.GetAccepted()
	case !*all && len(pos) == 1:
		h, err := client.ParseHandle(pos[0])
		if err != nil {
			return env.fail(err)
		}
		resp, err := c.PD.Stop(ctx, &neziav1.StopRequest{
			Playing: &neziav1.PlayingHandle{Index: h.Index, Generation: h.Generation},
		})
		if err != nil {
			return env.fail(client.MapRPCError(err))
		}
		accepted = resp.GetAccepted()
	default:
		return env.fail(&client.CodedError{Code: "INVALID_ARGUMENT", Msg: "usage: stop <playing> | stop --all", Exit: client.ExitAppErr})
	}

	// accepted=false はコマンドキュー満杯 or 既に無効なハンドル (daemon.proto)。
	if !accepted {
		return env.fail(&client.CodedError{Code: "REJECTED", Msg: "command not accepted (queue full or stale handle)", Exit: client.ExitAppErr})
	}
	env.Format.OK(env.Stdout)
	return client.ExitOK
}
