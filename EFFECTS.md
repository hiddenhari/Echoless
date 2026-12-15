# Headless effects (Windows x64)
From the project root, build with `cargo build --locked --release -p echoless-cli`. Edit configs/effects.toml, then run:

    target\release\echoless.exe devices
    target\release\echoless.exe run --mic default --reference system --output "CABLE Input" --processor aec3 --effects configs/effects.toml

Choose the physical mic (not CABLE Output) and the speaker endpoint that is actually playing. Stop with Ctrl+C. Do not enable speaker monitoring. The GUI does not yet configure effects. The separate --effects file is opt-in; plugins execute native code in the CLI, so use trusted absolute paths only. Run without the flag to get the original signal path. AEC bypass still passes through effects. This static configuration requires restart for edits. Use managed mode below for live changes. Neither mode isolates plugin crashes.

The rack requires 48 kHz/10 ms and supports 1–32 serial mono/stereo effects on main buses with default settings. It follows AEC/NS and precedes master gain/limiting. Stereo is preserved between stereo effects; mono inputs receive the mean of L/R. The worker pre-rolls one silent block, then reports plugin latency plus the configured buffer. A late result is discarded in favor of matching delayed dry audio. A stalled worker, changed latency or invalid samples can leave output dry until restart. Inspect stderr for errors and shutdown counters. A crashing DLL can still terminate the process.

To replay speech with a matching reference WAV:

    target\release\echoless.exe offline --mic mic.wav --reference reference.wav --chain aec3 --effects configs/effects.toml --out processed.wav

With effects, offline rendering is paced for asynchronous plugins. The output follows a live timeline: initial silence and no extra tail past the shorter input. Pad both inputs with silence to capture tails. Reported latency excludes devices and cable.

## Managed sessions (Windows)

    target\release\echoless.exe run --mic Realtek --reference system --output "CABLE Input" --processor aec3 --effects configs/rack.toml --status-json

Also works with paced offline WAVs. Send one JSON object per stdin line; each fx_reply has ok, optional echoed request, and result or error. Example commands (independent, not a script):

    {"cmd":"fx_scan","request":1}
    {"cmd":"fx_list"}
    {"cmd":"fx_add","path":"C:/Program Files/Common Files/VST3/ZL Compressor.vst3"}
    {"cmd":"fx_open_editor","id":2}
    {"cmd":"fx_close_editor","id":2}
    {"cmd":"fx_move","id":2,"index":0}
    {"cmd":"fx_set_enabled","id":2,"enabled":false}
    {"cmd":"fx_bypass","enabled":true}
    {"cmd":"fx_parameters","id":2}
    {"cmd":"fx_get_parameter","id":2,"param":1213086891}
    {"cmd":"fx_set_parameter","id":2,"param":1213086891,"value":0.65}
    {"cmd":"fx_remove","id":3}
    {"cmd":"fx_save"}

Scan enumerates CommonProgramFiles/VST3 without loading DLLs. Get stable instance IDs from fx_list or fx_add. Positions are zero based. fx_parameters lists continuous, writable automatable parameters; values are normalized 0-1. Closing via the title bar emits fx_editor_closed. Removing an instance closes the editor first.

The TOML session field opts into management. Relative JSON paths resolve beside the TOML. Existing JSON takes precedence over initial slots, order and bypass. To start empty replace all plugin tables with plugins = [] and use a new session filename. Managed bypass keeps the worker buffer; it does not mute or bypass AEC. Active latency changes are not crossfaded.

Use fx_save before shutdown. A graceful exit also saves via a temporary file and rename. Force-killing can lose changes. Use one process per file. Plugin state, IDs, order and bypass persist, not window layout. Never load untrusted session files: they select DLLs and supply native plugin state. A malformed session, missing module or mismatched UID stops startup. Move the JSON aside while stopped to reset.
