# Incular gaps

Problems in Incular that Spoutpeak works around. Each entry says what
goes wrong, what Flutter does, and what Spoutpeak does about it (and
where). When Incular fixes one, remove the workaround and the entry.

Everything listed for 0.1.1 was re-checked against 0.1.2; the fixed entries
and their workarounds are gone (icons, text shadows, rounded clips,
centred text, wheel routing, layers over scroll views, focus hand-back,
the `TextField` focus border, growing buttons, `Ticker`, post-frame
callbacks, public transition controllers, tooltips over later siblings,
transparent layers, infinite constraints, blur clipping, button centring,
signal writes during a build, panics in `Simulation`).

Spoutpeak now builds against Incular's master, pinned to a commit in
`Cargo.toml` (after 0.1.6, which is the newest release). With that update:
- fixed: the desktop accessibility tree takes a semantic forest, so our
  `incular-accessibility` patch is gone;
- changed, see their entries: the video surface and `Simulation::click`;
- the `Tooltip`, nested `GestureDetector` and `ButtonStyle` entries have not
  been tried again. They were last confirmed on 0.1.3.

## Overlays and gestures

### `Tooltip` takes the taps meant for its child
`incular::material::Tooltip` wraps its child in an `ActionSurface`, which
wins every tap on the child. A clickable tile inside a `Tooltip` no longer
reacts to clicks.
- Repro: `Tooltip::new(text, GestureDetector::new(tile).on_tap(..))`;
  click the tile: `on_tap` never fires.
- Flutter: `Tooltip` listens for hover and long press only; the child's
  tap recognizer still wins taps.
- Workaround: our own tooltip, a `MouseRegion` for hover plus an
  `OverlayPortal` placed at the pointer (`ui/tooltip.rs`).

### An ancestor `GestureDetector` still fires for taps on non-button descendants
0.1.2 lets an enabled `Button` win the tap over enclosing detectors, but a
`GestureDetector` inside another `GestureDetector` still triggers both
`on_tap`s.
- Flutter: the innermost tap recognizer wins the arena.
- Workaround: none needed now; overlapping tap targets are siblings in a
  `Stack` (`ui/player.rs`, `popup_layer` and the click-to-pause surface).

## Controls

### `ButtonStyle::animation_duration` does not animate the background
Hover and pressed *overlays* now fade (ink highlights), but a change of the
state-resolved background still happens in one frame.
- Workaround: none. Spoutpeak's buttons use background states with a
  transparent overlay, so their hover colours change instantly.

## Media

### No video surface
There is no widget that plays video. Since 0.1.6, `Texture` shows frames that
are already on the GPU (`external_texture`, `GpuDevice::open_shared_texture`),
which would need a decoder in this process instead of ffmpeg child processes.
- Workaround: ffmpeg child processes decode to raw RGBA, and every frame is
  uploaded as a new `ImageHandle` (`player/engine.rs`). This costs a full
  CPU copy and a texture upload per frame, and it limits resolution.
- Phones do not need this: `AndroidView` and `UiKitView` can show a native
  player (Media3, AVPlayer), as Flutter's `video_player` package does.
  On Android Spoutpeak does so (`android/`, `player/native.rs`); iOS has no
  player yet. Native views show above everything Incular draws, so the
  controls over the picture are native too, a copy of the desktop's bar.

## Android builds

### `cargo incular build android --release` makes a debug package
The flag only reaches Rust. The package is always built with Gradle's
`assembleDebug` (`tools/incular-cli/src/android.rs:174`), so it is marked
debuggable, is named `app-debug.apk`, and carries the debug key's signature.
- Repro: `cargo incular build android --release --abi arm64-v8a`; then
  `aapt2 dump badging app-debug.apk` lists `application-debuggable`.
- Flutter: `flutter build apk --release` runs `assembleRelease`, and signs
  with the key named in the project's Gradle file.
- Wanted: `assembleRelease` for `--release`, a way to name a signing key
  (kept out of `Incular.toml`), and an error or a clear note without one.
- Workaround: run that command, then `gradle assembleRelease` in
  `target/incular/spoutpeak/android`, then `zipalign` and `apksigner` by hand.

### No app icon
`Incular.toml` has no icon setting, so the generated manifest names none and
the launcher shows Android's default one.
- Flutter: the project owns `android/app/src/main/res` and the manifest.
- Wanted: `[app] icon = "..."`, or a resource directory and a manifest
  fragment of the project's own.
- Workaround: `build.rs` copies `assets/android` into the generated project's
  `src/main/res`, `src/debug` and `src/release`, which `cargo incular` leaves
  alone and Gradle merges.

### No way to ask for a permission
`permissions` only declares them. Nothing asks the user at run time, reports
the answer, or hands out the activity needed to ask from Kotlin.
- Flutter: plugins get the activity (`ActivityAware`) and the result
  (`RequestPermissionsResultListener`).
- Workaround: an `Application` of our own follows the current activity
  (`android/Microphone.kt`), named by the manifest fragment above.

### Libraries of dependencies ship for processors the app isn't built for
`--abi arm64-v8a` builds one library, but Gradle still packs every processor's
copy of a dependency's libraries.
- Repro: depend on `org.jellyfin.media3:media3-ffmpeg-decoder:1.8.0+1`, build
  with `--abi arm64-v8a` and install on an x86_64 emulator. Android picks
  x86_64, finds no `libincular_app.so` there, and the app crashes at start.
- Flutter: `flutter build apk --target-platform` leaves the others out.
- Wanted: `ndk.abiFilters` in the generated Gradle project, from `--abi`.
- Workaround: `build-apk.ps1` adds the filter with `ci/arm64-only.gradle`.

### No setting for plain HTTP
Android refuses plain `http://` to apps whose manifest does not allow it
(`android:usesCleartextTraffic` or a `networkSecurityConfig`). The manifest is
generated, edits to it are overwritten, and `Incular.toml` has no such key.
Many addons link to plain HTTP, and so does Spoutpeak's own torrent server
(`http://127.0.0.1`).
- Repro: open an `http://` address with Media3's `DefaultHttpDataSource`:
  it fails with "Cleartext HTTP traffic to … not permitted".
- Flutter: the app's own `AndroidManifest.xml` is edited directly.
- Wanted: a key such as `[android] cleartext = true`, or a manifest fragment
  of the project's own that is merged into the generated one.
- Workaround: `SocketSource` in `android/WebSource.kt` speaks HTTP over a
  plain socket, which the rule does not cover.

## Dev tooling

### `Simulation::click` cannot find poster cards by title
A poster card (a `Button` holding an image, a title and a year) was not
found by its title: labels had to match exactly and the card's label is not
its title alone. Incular's changelog says one line of a merged label is now
enough; try it before writing new scripts with coordinates.
- Workaround: scripts click by coordinate (`clickat`, logical pixels;
  captures are physical, 1.5x on this machine).
