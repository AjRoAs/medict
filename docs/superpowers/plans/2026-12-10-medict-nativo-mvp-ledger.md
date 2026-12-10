# SDD ledger — plan: docs/superpowers/plans/2026-12-10-medict-nativo-mvp.md

Spec: docs/superpowers/specs/2026-12-10-medict-nativo-slint-design.md
Branch: native-slint (start a7f3679a rebrand; plan commit 6bc8aeed)
Scope: Tasks 1-17 (+18 if reached). Task 19 requires explicit user confirmation — never dispatch without it.

## Pre-flight scan

| Tasks | Shared file / interface | Finding |
|---|---|---|
| T1 | own text | Verification runs `cargo check -p medict` (Tauri crate); on Windows x86_64 that crate forces transcribe-cpp `vulkan`, needing the Vulkan SDK, which is not installed. Conflict with environment. |
| T1 | own text | Moving src-tauri into a workspace also requires moving its `[profile.*]` sections and Cargo.lock to the root (cargo ignores member profiles). Plan only names `[patch.crates-io]`. |
| T1↔T2 | `CoreEvent::ProfilesChanged`, `NoticeCode::InvalidConfig` | consistent |
| T2↔T3/T4 | `Profile`, `PunctuationMode` | consistent |
| T2↔T8 | `Settings.language` vs `Profile.language` | Two language sources; plan does not say which drives transcription. |
| T3↔T4 | `TextChunk`, `LangRules`, `numbers::apply` | consistent |
| T5↔T8 | engine API | consistent (unchanged signatures) |
| T6↔T10 | tokio runtime owned by Core | consistent |
| T7↔T8 | `StreamRouter` moved to audio | consistent |
| T9↔T10 | `MainThread`, `PasteConfig`, `active_window_id` | consistent |
| T10↔T11 | `Core::start` "creates Shortcuts" (T10 Produces says Shortcuts routing; T11 says Core::start creates Shortcuts) | Order conflict: T10 runs before Shortcuts exists. |
| T10↔T14 | App must raise `Notice DeviceDisconnected` | Core has no public way for the app to emit a Notice. Gap. |
| T11↔T16 | `Shortcuts::capture_next` used by settings UI | Core owns Shortcuts; app has no handle. Gap. |
| T12↔T13↔T14 | `DeviceProfile`, `Decoder`, `DeviceMonitor`, `DeviceEvent` | consistent |
| T14↔T15↔T16 | UI wiring | consistent |
| each task self-consistency | tests vs code | T3 test list OK after plan fix; T4 auto test expects capitalization from cleanup (consistent with cleanup spec); others consistent. |

## Rulings (pre-flight)

- Ruling: Local verification uses `--no-default-features` (CPU-only) for medict-core/app, and for the Tauri crate only `cargo metadata`/`cargo tree -p medict` (no compile) — Vulkan SDK absent; spec allows GPU as optional feature — cost if wrong: GPU build regressions undetected until someone builds with Vulkan SDK (Task 18 docs).
- Ruling: T1 moves `[profile.*]` sections too and moves `src-tauri/Cargo.lock` to the root `Cargo.lock` (git mv) to keep pinned versions — cargo requires profiles/lock at workspace root — cost if wrong: Tauri CLI tooling expecting src-tauri/Cargo.lock; low, removed at T19.
- Ruling: Transcription language = active profile's `language` when it is "es"/"en"; when profile language is "auto", use `Settings.language` — profile is the user-facing unit per spec §5.1 — cost if wrong: small rework in T8/T10.
- Ruling: T10 does not create Shortcuts; T11 adds Shortcuts creation into `Core::start` and adds `Core::capture_shortcut(&self) -> Result<String>` and `Core::rebind_shortcut` happens inside `update_settings` when `shortcut` changes — fixes order conflict and T16 gap — cost if wrong: minor API reshuffle.
- Ruling: T10 adds `Core::notice(&self, n: Notice)` (emits via Host) so the app can raise device notices — closes T14 gap — cost if wrong: none.
- Ruling: Environment — cmake is not on PATH of existing shells; every build command must first `export PATH="/c/Users/aroja/AppData/Local/Microsoft/WinGet/Packages/Kitware.CMake_Microsoft.Winget.Source_8wekyb3d8bbwe/cmake-4.4.4-windows-x86_64/bin:$PATH"`.

## Progress
Task 1: complete (commits 6bc8aeed..4ed351df, review clean)
Task 1: minor (deferred): transcribe-cpp declared 4x in medict-core Cargo.toml; `gpu = ["dep:transcribe-cpp"]` nominal — needs explanatory comment
Task 1: minor (deferred): Linux aarch64 also gets vulkan (matches src-tauri today)
Task 1: minor (deferred): NoticeCode::level uses `_ =>` wildcard; new codes silently Error
Task 1: minor (deferred): ModelId = String placeholder alias
Task 1: Ruling: NoticeCode::DeviceDisconnected level should be Error (spec §7: Error = no result came out; a disconnect cancels the dictation) — carry the one-line change into Task 10 dispatch — cost if wrong: notice shown as error instead of warning
Task 2: complete (commits 4ed351df..1f47f626, review clean)
Task 2: minor (deferred): settings read errors other than NotFound (invalid UTF-8, permissions) silently reset to defaults without InvalidConfig/.bad — relates to Review Focus #5
Task 2: minor (deferred): profile InvalidConfig detail carries only path, not error text
Task 2: minor (deferred): save() rejects '.' in ids but load() accepts my.profile.toml; no Windows reserved-name check
Task 2: minor (deferred): .lock().unwrap() throughout (poisoned mutex panics)
Task 2: minor (deferred): test gaps (load-time clamping, NaN/min>target branches, delete emits ProfilesChanged, all-broken folder, ButtonAction serde)
Task 2: minor (deferred): one bad field discards whole settings.json
Task 2: Ruling: when active_profile is missing (deleted or all files broken), Core falls back to first available profile, else an in-memory default "general" — carry into Task 10 dispatch — cost if wrong: small
Task 3: complete (commits 1f47f626..b3a01e89, review clean)
Task 3: Ruling: numbers::flush(carry, rules) added beyond plan — required by the carry rule; Task 4 StreamProcessor::finish and process() must call it — cost if wrong: trailing numbers lost (covered by T4 tests)
Task 3: minor (deferred): unit that is a prefix of a longer unit converts early at chunk boundary ("…milímetros" | "de mercurio" → "mm de mercurio")
Task 3: minor (deferred → folded into T4 dispatch): accent-less unit variants (centimetros, milimetros…) missing
Task 3: minor (deferred): loose es grammar "veinte cinco"→25, "veinte una vez"→"21 vez"
Task 3: minor (deferred → folded into T4 dispatch): doc comment on apply() that trailing number waits for flush
Task 3: minor (deferred): en "one hundred and twenty", "a hundred", millions unsupported
Task 4: review → Needs fixes (Important: StreamProcessor hold window too short for vocabulary/multi-word replacements and stutter+filler → push emits text finish contradicts). Fix round 1 dispatched to original implementer. FIX_BASE=7b24e3c2
Task 4: minor (deferred): O(n²) re-render + regex recompilation per push (est. 5–70 ms/push at 2k words; acceptable)
Task 4: minor (deferred): language "auto" → es rules: English dictation under auto profile gets Spanish number words ("once"→11)
Task 4: fix round 1/5 (4 addressed, 0 open — stream hold window, stutter+filler, delta debug_assert, tests; commits 7b24e3c2..0f1abc96)
Task 4: minor (deferred): delta() in release silently emits nothing on invariant violation; UNIVERSAL_PATTERNS cloned per call
Task 4: complete (commits b3a01e89..0f1abc96, review clean after 1 fix round)
- Ruling: Environment — use CARGO_TARGET_DIR=C:\mt (short path, avoids Windows path-length failures; holds the compiled transcribe-cpp cache) for all cargo commands from Task 5 on.
Task 5: complete (commits 0f1abc96..6bb2ce3b, review clean)
Task 5: minor (deferred): supervisor.rs CRLF→LF churn; consider .gitattributes
Task 5: note → Task 14: medict binary main must call engine::is_worker_invocation()/run_worker() first (already in plan T14)
- Controller fix (outside plan): b3133e8b restores handy-computer names broken by the rebrand (nix cachix name, model test).
Task 6: complete (commits 6bb2ce3b..37f30353, review clean)
Task 6: Ruling: resource path convention — Paths.resources_dir IS the resources folder; join relative paths without a "resources/" prefix (e.g. resources_dir.join("models/silero-vad-v6.2-F32.gguf")). Fix models/model.rs:~1141 doubled prefix + flatten leftover bare block in migrate_bundled_models — folded into Task 7 dispatch — cost if wrong: bundled resources not found
Task 6: minor (deferred): verification started/completed collapse into ModelsChanged (no "verifying" state for UI)
Task 7: complete (commits b3133e8b..8b2fa9f6, review clean)
Task 7: minor (deferred): recording_notice_code arms all → MicrophoneUnavailable (collapse)
Task 7: minor (deferred): Level = mean of spectrum buckets (reads low/flat); revisit for overlay
Task 7: minor (deferred): ignored silero test uses ../../src-tauri/resources path (update at T19)
Task 7: minor (deferred): Windows output mute moved untested — manual check in T14
Task 8: complete (commits 8b2fa9f6..e0747032, review clean)
Task 8: Ruling: chunked live decode (Whisper etc.) emits no LiveText, so preview/progressive would only work with native-stream models — spec §4.1 wants both. Task 10 dispatch adds: emit LiveText{committed = joined completed chunks, tentative = ""} as each live chunk completes; document LiveText contract (committed append-only, final text from transcribe_recording) — cost if wrong: progressive mode limited to streaming models
Task 8: Ruling: Task 10 clears stale ModelLoadFailed/NoModelSelected notices after a successful load (original did) — needs a way to "clear" in UI: emit CoreEvent::NoticeCleared? → decide in T10: add CoreEvent::NoticesCleared(Vec<NoticeCode>) if needed
Task 8: minor (deferred): audio::stream_router ↔ transcription::RunOutcome circular module dep
Task 8: minor (deferred): idle watcher keeps manager alive forever (inherited)
Task 9: review → Needs fixes (Important: macOS MutexGuard move E0507; Output::paste deadlock on main thread; elevated-window Blocked restores clipboard). Fix round 1 dispatched. FIX_BASE=be19b35a
Task 9: minor (deferred): SavedClipboard::capture runs even when restore_clipboard=false (macOS); primary_selection.rs not ported; macOS/Linux paths never compiled (no Mac)
Task 9: fix round 1/5 (3 addressed, 0 open — macOS E0507, main-thread deadlock, elevated Blocked restore; commits be19b35a..56939297)
Task 9: minor (deferred): ignored clipboard tests need --test-threads=1 (shared clipboard race)
Task 9: complete (commits e0747032..56939297, review clean after 1 fix round)
Task 10: review → Needs fixes (Important: update_settings model change bypasses select_model → dictation silently on old model). Fix round 1 dispatched. FIX_BASE=90925fd2
Task 10: Ruling: fold reviewer minors into round 1 — Cancel off caller thread (Core::input never blocks; app calls from UI loop); progressive mismatch → processed final to clipboard (no silent loss); delete of active profile resets Settings.active_profile — cost if wrong: small extra diff in this round
Task 10: minor (deferred): single-slot Host event tap; redundant Idle events on cancel-while-processing; tiny cancel-vs-paste race windows (documented)
Task 10: fix round 1/5 (5 addressed, 1 new Important — off-thread cancel while idle can cancel the next recording; commits 90925fd2..ba164ac2)
Task 10: minor (deferred): update_settings read-modify-write on a copy can overwrite a concurrent settings change
Task 10: fix round 2 dispatched (idle-cancel race + stacked cancels; unmatched_final dropped on nothing_came_out; shutdown vs cancel thread). FIX_BASE=ba164ac2
Task 10: fix round 2/5 (3 addressed, 0 open — cancel ordered on coordinator thread, unmatched final, shutdown join; commits ba164ac2..549d5162)
Task 10: minor (deferred): Core Drop doesn't wait for coordinator; shutdown timeout detaches thread
Task 10: complete (commits 56939297..549d5162, review clean after 2 fix rounds)
- Controller fix (outside plan): a5cd79f9 restores handy-keys to_handy_string in src-tauri (rebrand broke it).
Task 11: complete (commits 549d5162..65a03e75, review clean)
Task 11: minor (deferred): Rebind while capture suspended → OS refusal on resume only logged (no notice); capture ignores Resume/Suspend-ack send errors; None→start_shortcuts path untested; Escape gating untested (OS-bound)
Task 12: complete (commits a5cd79f9..d57e09de, review clean; controller verified unchecked items: variant names, FromStr/Display, load_profiles, report-ID doc, tests present)
Task 12: Ruling: default button map stays Record→ToggleRecording (press-to-start/stop, Dragon/PowerMic convention); Trigger→HoldToRecord kept for devices that report it (none yet); Play unmapped. Document in About/Devices page — cost if wrong: no out-of-box hold-to-talk on dictaphones (user can remap)
Task 12: minor (deferred): slider SpeechMike variants may emit spurious transitions; SpeechOne/Premium Air/PowerMic4 maps unverified by hardware
Task 13: complete (commits d57e09de..7c3f9965, review clean)
Task 13: minor (deferred): ReaderCtx::run removes entry before sending Disconnected → possible Connected-before-Disconnected misorder on transient error; no enumeration-based disconnect fallback; LED write errors ignored; hidapi Linux build deps (libudev) to document; lib.rs doc stale; empty-serial id not stable across replug
Task 14: complete (commits 7c3f9965..c9cfb5b4, review clean). R1 decision: Slint 1.19.1 SystemTrayIcon (submenus supported), no tray-icon/muda.
Task 14: Ruling (accepted deviation): StopAndPaste sends Toggle while recording (device Release ignored on locked session)
Task 14: minor (deferred): build.rs copy_if_changed size-only; deleted target resources not recopied; CARGO_PKG_NAME set_var hack for .po domain; registry theme read per tray update; single-instance Err logged only to stderr; recording-owner heuristic misses queued-press case; no notice dismiss
Task 14: USER MANUAL CHECK pending: tray visuals/menu, Quit, dictation into Notepad, real SpeechMike buttons + LEDs
Task 15: complete (commits c9cfb5b4..667f2eda, review approved; reviewer's "Important" items were risk analyses with no defect — click-through whole-window OK, ShowWindow desync mitigated, idle cost zero)
Task 15: Ruling (accepted deviations): app-wide Slint software renderer (OpenGL made transparency opaque); fixed 420x160 overlay window; raw ShowWindow after first show — cost if wrong: CPU rendering for settings window (small)
Task 15: minor (deferred): no throttle on Level-driven redraws (~30 Hz cap suggested); macOS NonactivatingPanel bit on plain NSWindow unverified; cc bumped to 1.13.0 workspace-wide via notify-rust (medict-core build verified; src-tauri not built)
Task 16: review → Needs fix (Important: RawReport diagnostic unthrottled + flag stays on when hidden). Fix round 1 dispatched. FIX_BASE=59f7520f
Task 16: minor (deferred): refresh_all reads core mutexes on UI thread; error details raw English; no notice dismiss UI; partial HF cache file may remain after cancel; no FAIL-first run recorded
Task 16: fix round 1/5 (1 addressed, 0 open — coalesced RawReport + stop diagnostics on hide/leave; commits 59f7520f..0c9beb34). Controller verified: settings window only hidden via close_requested; page 3 = Devices.
Task 16: minor (deferred): capture_shortcut thread holds Arc<Core> ≤10 s (Quit then skips Core::shutdown); stale-line race after stop_diagnostic
Task 16: complete (commits 667f2eda..0c9beb34, review clean after 1 fix round)
Task 17: complete (commits 0c9beb34..29a50d93, review clean)
Task 17: minor (deferred → follow-up): macOS permissions only read, never requested (requestAccessForMediaType / AXIsProcessTrustedWithOptions prompt); cached HF model auto-selected → wizard & permissions step skipped; hidden wizard still pushes models on events; MEDICT_DATA_DIR="" edge
Task 18: review → Needs doc fixes (Important: ready-definition asymmetry; per-row reproducible commands + model-load confirmation). Fix round 1 dispatched. FIX_BASE=09b1687b
Task 18: RESULT: success criterion PARTIALLY met — startup lower (145 vs 207 ms window-to-tray); idle memory lower only with model loaded (private 422 vs 1101 MB; WS 627 vs 643 ≈ noise); vs cold Handy medict higher (604 vs 462 MB WS) because medict preloads the model. Follow-up candidate: lazy model load.
Task 18: minor (deferred): GPU-build DLLs not in packager resources; dmg/deb/appimage untested; no CLI quit command; measure.ps1 kills by name at cleanup
Task 18: fix round 1/5 (2 Important addressed; new defect: BEL control char in $M path); fix round 2/5 (addressed — controller mechanical re-check: no control chars, path correct; commits 758a7eeb..fdb0591d)
Task 18: complete (commits 29a50d93..fdb0591d, review clean after 2 fix rounds). Ruling: round-2 re-review done by controller mechanical grep instead of a reviewer dispatch — one-line doc fix, objective check — cost if wrong: none
FINAL REVIEW (6bc8aeed..fdb0591d): With fixes. Important: (1) delete_model leaves Settings.model selected; (2) settings read error ≠ NotFound → defaults silently overwrite file (data loss); (3) progressive mismatch (single-chunk join_chunks untrimmed vs trimmed committed) → partial paste, no notice; (4) PLAN DEFECT "dos puntos" hybrid=true corrupts "dos puntos de sutura"; (5) VAD model still sourced from src-tauri (breaks after T19); (6) release installer CPU-only, GPU DLLs not packaged (deferred to GPU release).
Ruling: final fix wave = Important 1–5 + cheap minors (T13 Disconnected-before-remove swap; NoticeCode::level exhaustive; --cancel on primary exits; update_settings applies f inside store update; mute restored on quit when Core shutdown skipped). #6 deferred (documented in BUILD-native.md) — cost if wrong: GPU users get CPU-only preview build.
Ruling: "dos puntos" hybrid=false (plan defect; spec R5 mitigation wins over plan text) — cost if wrong: hybrid users must say colon in dictated mode.
FINAL FIX WAVE: commits fdb0591d..4479843d; re-review: all findings addressed.
Final: parked — read-only settings store (unreadable settings.json) blocks model selection so dictation is unusable until the file is fixed — Ruling: accepted for MVP (preferable to silent data loss; notice names the file); follow-up: keep in-memory changes, skip only disk write — cost if wrong: user with a locked settings file can't dictate until fixed
Final: parked — InvalidConfig toast re-pops on every refused save — Ruling: acceptable noise, one footer entry — cost if wrong: annoyance
Final: parked minors — delete_model removes file then errors if save refused; strip_prefix_ignoring_whitespace lacks word boundary; button_map/chunking replaced as whole fields (undocumented); GPU DLLs not packaged (Important #6, before GPU release)
