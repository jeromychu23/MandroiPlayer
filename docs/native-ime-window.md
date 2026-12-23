# Managed IME window

Start a dedicated managed VM headless, with an explicit private ADB server and
a valid lifecycle lock. Keep the same private HOME, Android SDK and ADB settings
for setup and launch. Use a fresh test AVD because the local build signs each APK
with an ephemeral key and setup leaves an already installed package untouched.

```sh
rtk bash scripts/build_ime_apk.sh
rtk cargo build --offline
rtk target/debug/orbit --ime-setup dist/mandroi-ime.apk --data-dir "$ROOT" --avd-id "$AVD" --adb-port "$PORT"
rtk target/debug/orbit --ime-window --data-dir "$ROOT" --avd-id "$AVD" --adb-port "$PORT"
```

The new window opens inactive. Click the displayed Android field to activate it.
The original manager and its transitional input row remain separate. This minimal
surface polls PNG frames via ADB and supports taps, text and backward delete.
It does not implement drag, continuous video, or a Qt plugin. Candidate placement
uses the last tap in normalized display coordinates, not a guest caret API.

## Integration

* `ime_transport::Target::new` requires the managed lock, a nonzero private port
  other than 5037 and the exact AVD id. The worker rechecks instance UID and
  lifecycle identity before each batch. Only a single latest frame is retained.
* `native_ime::Window::new(target, ctx)` owns the eframe window. The VM image
  receives local winit/egui IME events. Losing focus or clicking invalidates
  queued input and clears host composition. Resizing only changes presentation.
* A package-scoped DUMP-protected discovery broadcast returns a random Android
  abstract Unix socket name. ADB connects directly to that socket without
  installing a forward. The service checks the peer UID. Each request contains
  an opcode (u8), editor generation (u64), sequence (u64), byte length (u16)
  and UTF-8 bytes, all integers big endian. Replies are the active generation
  or zero. Operations 0, 1 and 2 query focus, commit and delete respectively.
  Sequence values increase within the editor. The main looper checks the current
  InputConnection before applying the operation. Uncertain writes are never retried.
  An acknowledgement reflects the InputConnection return value, not rendered text.

## Verification

Run `rtk cargo test --offline` for synthetic event and offscreen surface tests.
The ignored `private_fixture` test requires the isolated AVD
`mandroiplayer-isolated-ime`, a 720×1280 display at density 320, and the PR3
page open in the dedicated `io.mandroi.fixture/io.mandroi.fixture.Test` WebView.
Use the built test binary in the private VM HOME with PR3_ROOT and PR3_PORT set,
passing `private_fixture --ignored --nocapture`. Inspect `$PR3_ROOT/result.png`
for the page verdict. The test uses synthetic host events and actual guest taps,
focus generations, commits and replay rejection. Only an interactive macOS run
can verify real Zhuyin candidate selection, cancellation and OS focus changes.
