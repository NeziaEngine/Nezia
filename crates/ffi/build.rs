fn main() {
    println!("cargo:rerun-if-changed=src");

    let bindings_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("bindings");
    std::fs::create_dir_all(&bindings_dir).expect("create bindings dir");

    let inputs = [
        "src/types.rs",
        "src/engine.rs",
        "src/buffer.rs",
        "src/buffer_async.rs",
        "src/buffer_reader.rs",
        "src/playing.rs",
        "src/event.rs",
        "src/dictionary.rs",
        "src/sound_object.rs",
        "src/switch.rs",
        "src/game_param.rs",
        "src/bus.rs",
        "src/spatial.rs",
        "src/audio_meta.rs",
        "src/effect.rs",
        "src/emitter.rs",
        "src/capture.rs",
        "src/send.rs",
        "src/snapshot.rs",
        "src/attenuation_curve.rs",
        "src/streaming.rs",
        "src/memory.rs",
        "src/profiler.rs",
    ];

    let mut builder = csbindgen::Builder::default()
        .csharp_class_name("LibNezia")
        .csharp_namespace("Nezia.Native")
        .csharp_dll_name("nezia")
        .csharp_entry_point_prefix("")
        .csharp_method_prefix("")
        .csharp_use_function_pointer(true);

    for input in inputs {
        builder = builder.input_extern_file(input);
    }

    builder
        .generate_csharp_file(bindings_dir.join("NeziaNative.g.cs"))
        .expect("generate C# bindings");
}
