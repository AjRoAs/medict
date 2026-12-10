# medict nativo (MVP) — Plan de implementación

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Sustituir Tauri+React por un workspace Rust (`medict-core`, `medict-devices`, `medict-app` con Slint) que dicte con atajo o dictáfono, procese el texto (puntuación, números, vocabulario) y lo pegue.

**Architecture:** `medict-core` es una biblioteca sin interfaz: un objeto `Core` recibe órdenes por métodos y publica `CoreEvent` por un canal. Se porta código de `src-tauri/src` sustituyendo `AppHandle`/`emit`/`app.state::<T>()` por un `Host` explícito y dependencias pasadas por constructor. `medict-devices` lee dictáfonos HID con perfiles en TOML. `medict-app` es el binario Slint que conecta ambos.

**Tech Stack:** Rust 2021, Slint 1.17 (`slint`, `slint-build`, feature `unstable-winit-030`), `transcribe-cpp` 0.6, `handy-recorder` 0.1.2, `handy-keys` 0.3.5, `hidapi` 2, `serde`/`serde_json`/`toml`, `crossbeam-channel`, `directories`, `interprocess` (instancia única), `auto-launch`, `cargo-packager`.

**Spec:** `docs/superpowers/specs/2026-12-10-medict-nativo-slint-design.md`

## Global Constraints

- Identificador de la app y carpeta de datos: `com.ajroas.medict`. Binario: `medict`.
- `medict-core` y `medict-devices` NO dependen de `tauri*` ni de `slint`.
- El código Tauri (`src-tauri/`, `src/`) sigue compilando hasta la Tarea 19; no se modifica salvo el `Cargo.toml` raíz del workspace.
- Idiomas del pipeline de texto e interfaz: `es` y `en`. Separador decimal: `,` en `es`, `.` en `en`.
- Modos de puntuación: `auto` | `dictated` | `hybrid`. Defecto: `auto`.
- Troceado (defecto / rango): objetivo 30 s (5–30), mínimo 5 s (2–objetivo), máximo 40 s (objetivo–60), pausa mínima 100 ms (50–1000). Valores fuera de rango se recortan al rango, nunca fallan.
- Salida de streaming: `preview_then_paste` (defecto) | `progressive`.
- Aceleración GPU como feature de cargo `gpu` (Vulkan en Windows/Linux x86_64, Metal en macOS aarch64), activa por defecto en el binario de release; el desarrollo local puede compilar con `--no-default-features` sin Vulkan SDK.
- Requisito local: CMake (instalado: 4.4.4). En Windows, terminal nuevo para que esté en `PATH`.
- Commits con prefijo convencional (`feat:`, `fix:`, `refactor:`, `chore:`, `docs:`, `test:`) y la línea `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
- Antes de cada commit: `cargo fmt --all` y `cargo clippy -p <crate> --all-targets -- -D warnings` en el crate tocado.
- Rama de trabajo: `native-slint`.

## Review Focus

1. **Palabras comunes que parecen números o comandos** ("un paciente", "una vez", "one of them", "punto de vista", "a point of care") deben quedar intactas: los números solo se convierten en secuencias numéricas o ante unidad, y en modo `hybrid` solo aplican los comandos marcados `hybrid = true` (multi-palabra). Tests en Tareas 3 y 4.
2. **Dictáfono desconectado a mitad de un dictado**: la grabación termina como cancelación, se emite `Notice` `DeviceDisconnected`, no queda ningún estado "grabando" colgado. Test en Tarea 10 (con fuente `Device`) y Tarea 13.
3. **Pulsar dictar sin modelo descargado o seleccionado**: `Notice` `NoModelSelected`, el coordinador vuelve a `Idle`, sin pánico. Test en Tarea 10.
4. **El pegado falla** (ventana elevada en Windows, foco perdido, Wayland sin herramienta): el texto queda en el portapapeles y se emite `Notice` `PasteFailed`. Test en Tarea 9 y Tarea 10.
5. **`settings.json` o un perfil TOML corrupto**: la app arranca con valores por defecto (settings) o ignora ese perfil, y emite `Notice` `InvalidConfig` con la ruta. Test en Tarea 2.

---

## Mapa de archivos

```
Cargo.toml                                  workspace (members: crates/*, src-tauri)
crates/medict-core/
  Cargo.toml
  src/lib.rs                                re-exports, Core
  src/host.rs                               Host (eventos, rutas)
  src/events.rs                             CoreEvent, DictationState, Notice, NoticeCode
  src/settings.rs                           Settings, ChunkingSettings, carga/guardado
  src/profiles.rs                           Profile, ProfileStore
  src/text/{mod,numbers,punctuation,vocabulary,cleanup,rules}.rs
  rules/{es,en}.toml
  src/engine/…                              copia de engine_supervisor/
  src/models/…                              catalog/, model.rs, download, gguf_meta, capabilities
  src/audio/…                               audio_toolkit/{audio,vad,chunking}, managers/audio.rs
  src/transcription/{mod,live,chunked}.rs
  src/output/{mod,clipboard,paste_tx/*,input}.rs
  src/coordinator.rs                        máquina de estados (de transcription_coordinator.rs)
  src/dictation.rs                          pipeline de un dictado (sustituye actions.rs)
  src/shortcuts.rs                          handy-keys
  src/core.rs                               fachada Core
  tests/{text_es,text_en,text_chunks,settings,coordinator,integration_wav}.rs
crates/medict-devices/
  Cargo.toml
  src/{lib,profile,decode,monitor,led}.rs
  devices/{speechmike-iii,speechmike-premium,speechone,powermic-ii,powermic-iii,powermic-4}.toml
  examples/hid_dump.rs
  tests/decode.rs
crates/medict-app/
  Cargo.toml, build.rs
  ui/{app,tray,overlay,settings/*,wizard}.slint
  i18n/{es,en}/LC_MESSAGES/medict.po
  assets/                                   iconos (movidos de src-tauri/icons y resources)
  src/{main,wiring,overlay_native,single_instance,tray}.rs
  packager.toml / Cargo.toml [package.metadata.packager]
```

---

## Hito A — Núcleo

### Task 1: Workspace y `Host`

**Files:**
- Modify: `Cargo.toml` (crear en la raíz: `[workspace] members = ["crates/*", "src-tauri"]`, `resolver = "2"`; mover `[patch.crates-io]` de `src-tauri/Cargo.toml` aquí, ya que los patch solo valen en la raíz)
- Create: `crates/medict-core/Cargo.toml`, `src/lib.rs`, `src/host.rs`, `src/events.rs`
- Test: `crates/medict-core/src/host.rs` (mod tests)

**Interfaces:**
- Produces:
  - `pub struct Host` (Clone, `Arc` interno) con `pub fn new(paths: Paths) -> (Host, crossbeam_channel::Receiver<CoreEvent>)`, `pub fn emit(&self, e: CoreEvent)`, `pub fn paths(&self) -> &Paths`, `pub fn notice(&self, n: Notice)` (atajo de `emit(CoreEvent::Notice(n))`).
  - `pub struct Paths { pub data_dir: PathBuf, pub models_dir: PathBuf, pub profiles_dir: PathBuf, pub logs_dir: PathBuf, pub resources_dir: PathBuf }` y `Paths::for_app() -> Result<Paths>` usando `directories::ProjectDirs::from("com", "ajroas", "medict")`; `Paths::in_dir(root: &Path) -> Paths` para tests.
  - `pub enum CoreEvent` exactamente como en la spec §3.1, más la variante `ProfilesChanged`. Los eventos de dispositivo no pasan por el núcleo; viven en `medict-app`.
  - `pub enum DictationState { Idle, Recording, Transcribing, Pasting }`.
  - `pub struct Notice { pub code: NoticeCode, pub level: NoticeLevel, pub detail: Option<String> }`, `pub enum NoticeLevel { Error, Warning }`, `pub enum NoticeCode { NoModelSelected, ModelLoadFailed, MicrophoneUnavailable, MicrophoneSilent, TranscriptionFailed, PasteFailed, DownloadFailed, DeviceDisconnected, FocusChangedDuringProgressive, InvalidConfig }` con `NoticeCode::level(&self) -> NoticeLevel`.
  - Feature `gpu` en `medict-core` (default) que activa en `transcribe-cpp` lo mismo que hoy por target (`dynamic-backends`+`vulkan` en Windows/Linux x86_64, `metal` en macOS aarch64); sin `gpu`, `transcribe-cpp` sin features.

- [ ] **Step 1: Test** `host_emits_events_in_order`: `Host::new(Paths::in_dir(tmp))`, emitir `State(Recording)` y `Level(0.5)`, `try_recv` devuelve ambos en orden. `notice_uses_code_level`: `NoticeCode::PasteFailed.level() == Error`, `MicrophoneSilent.level() == Warning`, `FocusChangedDuringProgressive.level() == Warning`.
- [ ] **Step 2:** `cargo test -p medict-core` → FAIL (no compila).
- [ ] **Step 3:** Implementar. Workspace raíz; comprobar que `src-tauri` sigue compilando en el workspace.
- [ ] **Step 4:** `cargo test -p medict-core --no-default-features` → PASS; `cargo check -p medict --no-default-features` (el crate Tauri) → OK o, si el crate Tauri no tiene esa feature, `cargo check -p medict` → OK.
- [ ] **Step 5:** Commit `feat(core): add workspace, Host and core events`.

### Task 2: Settings y perfiles

**Files:**
- Create: `crates/medict-core/src/settings.rs`, `src/profiles.rs`
- Test: `crates/medict-core/tests/settings.rs`

**Interfaces:**
- Consumes: `Host`, `Paths`, `Notice` (Task 1).
- Produces:
  - `pub struct Settings { pub microphone: Option<String>, pub shortcut: String /* defecto "ctrl+space" en Win/Linux, "option+space" en macOS */, pub activation: Activation, pub model: Option<String>, pub language: String /* "auto" | "es" | "en" */, pub active_profile: String /* "general" */, pub autostart: bool, pub start_hidden: bool, pub mute_while_recording: bool, pub chunking: ChunkingSettings, pub streaming_output: StreamingOutput, pub use_device_microphone: bool, pub button_map: BTreeMap<String /* DictationButton name */, ButtonAction>, pub paste_method: PasteMethod }` con `Default` y `#[serde(default)]` en todos los campos.
  - `pub enum Activation { Hold, Toggle, HoldOrToggle }` (defecto `HoldOrToggle`, el comportamiento actual de Handy).
  - `pub struct ChunkingSettings { pub target_secs: f32, pub min_secs: f32, pub max_secs: f32, pub min_pause_ms: u32 }` con `pub fn clamped(self) -> Self` aplicando los rangos de Global Constraints (orden: target, luego min ≤ target, luego max ≥ target).
  - `pub enum StreamingOutput { PreviewThenPaste, Progressive }`.
  - `pub enum ButtonAction { ToggleRecording, HoldToRecord, StopAndPaste, Cancel, NextProfile, SetProfile(String), None }`; mapa por defecto: `Record→ToggleRecording`, `Trigger→HoldToRecord`, `EndOfLetter→StopAndPaste`, `Insert→StopAndPaste`, `F4→Cancel`, `F1→NextProfile`.
  - `pub enum PasteMethod { Clipboard, Reliable }` (defecto `Reliable` en Windows/macOS, `Clipboard` en Linux).
  - `pub struct SettingsStore`: `pub fn load(host: &Host) -> SettingsStore` (archivo `data_dir/settings.json`; si no existe → defecto; si es inválido → defecto + `Notice InvalidConfig` con la ruta en `detail`, y el archivo corrupto se renombra a `settings.json.bad`), `pub fn get(&self) -> Settings`, `pub fn update(&self, f: impl FnOnce(&mut Settings)) -> Result<Settings>` (aplica `chunking.clamped()`, escribe atómicamente: archivo temporal + rename, emite `SettingsChanged`).
  - `pub struct Profile { pub id: String /* nombre de archivo sin .toml */, pub name: String, pub language: String, pub punctuation: PunctuationMode, pub numbers: bool, pub vocabulary: Vec<String>, pub replacements: Vec<Replacement> }`, `pub struct Replacement { pub from: String, pub to: String, #[serde(default)] pub case_sensitive: bool }`, `pub enum PunctuationMode { Auto, Dictated, Hybrid }` serializado en minúsculas.
  - `pub struct ProfileStore`: `pub fn load(host: &Host) -> ProfileStore` (lee `profiles_dir/*.toml`; si el directorio está vacío crea `general.toml` con `name="General"`, `language="es"`, `punctuation="auto"`, `numbers=true`; un TOML inválido se omite y emite `InvalidConfig`), `pub fn list(&self) -> Vec<Profile>`, `pub fn get(&self, id: &str) -> Option<Profile>`, `pub fn save(&self, p: Profile) -> Result<()>` (emite `ProfilesChanged`), `pub fn delete(&self, id: &str) -> Result<()>` (no permite borrar el último).

- [ ] **Step 1: Tests**: `defaults_roundtrip` (guardar y recargar da `Settings::default()`); `corrupt_settings_falls_back` (escribir `{not json` → `get() == Settings::default()`, existe `settings.json.bad`, se recibió `Notice{code: InvalidConfig, detail: Some(ruta)}`); `chunking_is_clamped` (`target_secs: 1.0, min_secs: 50.0, max_secs: 500.0, min_pause_ms: 5` → `5.0, 5.0, 60.0, 50`); `unknown_fields_ignored` (JSON con campo extra carga sin error); `first_run_creates_general_profile`; `invalid_profile_skipped` (un `bad.toml` inválido junto a `general.toml` → `list()` tiene 1 y se emitió `InvalidConfig`); `cannot_delete_last_profile`.
- [ ] **Step 2:** `cargo test -p medict-core --no-default-features --test settings` → FAIL.
- [ ] **Step 3:** Implementar.
- [ ] **Step 4:** Mismo comando → PASS.
- [ ] **Step 5:** Commit `feat(core): add settings and profile stores`.

### Task 3: Pipeline de texto — reglas y números

**Files:**
- Create: `crates/medict-core/src/text/mod.rs`, `src/text/rules.rs`, `src/text/numbers.rs`, `rules/es.toml`, `rules/en.toml`
- Test: `crates/medict-core/tests/text_es.rs`, `tests/text_en.rs` (sección números)

**Interfaces:**
- Consumes: `Profile`, `PunctuationMode` (Task 2).
- Produces:
  - `pub struct LangRules { pub lang: String, pub decimal_separator: char, pub commands: Vec<Command>, pub numbers: NumberWords, pub units: Vec<Unit> }` cargado con `pub fn LangRules::builtin(lang: &str) -> Option<&'static LangRules>` (los TOML se incluyen con `include_str!` y se parsean una vez con `OnceLock`).
  - `pub struct Command { pub phrase: String, pub output: String, pub hybrid: bool, pub space_before: bool, pub space_after: bool, pub capitalize_next: bool }`.
  - `pub struct Unit { pub phrases: Vec<String>, pub symbol: String }`.
  - `pub struct TextChunk { pub text: String, pub carry: String }` — `carry` = cola sin resolver que la etapa deja para el siguiente fragmento.
  - `pub fn numbers::apply(input: &TextChunk, rules: &LangRules) -> TextChunk`.
- Decisiones:
  - Un número se convierte solo si forma una secuencia numérica de 2+ palabras ("treinta y siete", "ciento veinte") o va seguido de unidad o de "coma"/"point" + número, o forma parte de "X sobre Y"/"X over Y". "un", "una", "uno", "one", "a" aislados no se convierten nunca.
  - Al final de un fragmento, una secuencia numérica incompleta (termina en palabra numérica, en "coma"/"point" o en "sobre"/"over") se mueve a `carry`.
  - Unidades `es`: miligramos/miligramo→mg, gramos→g, microgramos→mcg, mililitros→ml, litros→l, kilogramos/kilos→kg, centímetros→cm, milímetros→mm, milímetros de mercurio→mmHg, latidos por minuto→lpm, respiraciones por minuto→rpm, unidades internacionales→UI, por ciento→%, grados (centígrados)→°C. `en`: milligrams→mg, grams→g, micrograms→mcg, milliliters→ml, liters→l, kilograms/kilos→kg, centimeters→cm, millimeters→mm, millimeters of mercury→mmHg, beats per minute→bpm, breaths per minute→rpm, international units→IU, percent→%, degrees (celsius)→°C. Número y unidad separados por un espacio, salvo `%` (pegado).

- [ ] **Step 1: Tests** (tablas `(entrada, salida)`): es: `"cinco miligramos"→"5 mg"`, `"tres coma cinco"→"3,5"`, `"tres coma cinco miligramos"→"3,5 mg"`, `"ciento veinte sobre ochenta"→"120/80"`, `"treinta y siete coma dos grados"→"37,2 °C"`, `"dos mil veinticinco"→"2025"`, `"noventa y ocho por ciento"→"98%"`, `"un paciente de cuarenta años"` queda igual (una sola palabra numérica sin unidad), `"una vez al día"` igual, `"cuarenta y cinco años"→"45 años"`; `"setenta y dos latidos por minuto"→"72 lpm"`. en: `"five milligrams"→"5 mg"`, `"three point five"→"3.5"`, `"one hundred twenty over eighty"→"120/80"`, `"ninety eight percent"→"98%"`, `"one of them"` igual, `"a point of care test"` igual. Carry: `apply(TextChunk{text:"dosis de tres coma", carry:""})` → `text=="dosis de "`, `carry=="tres coma"`.
- [ ] **Step 2:** `cargo test -p medict-core --no-default-features --test text_es --test text_en` → FAIL.
- [ ] **Step 3:** Implementar (parser de palabras numéricas por idioma con valores en el TOML; sin dependencias externas).
- [ ] **Step 4:** → PASS.
- [ ] **Step 5:** Commit `feat(core): add language rules and number normalization`.

### Task 4: Pipeline de texto — puntuación, vocabulario, limpieza, fragmentos

**Files:**
- Create: `crates/medict-core/src/text/punctuation.rs`, `src/text/vocabulary.rs`, `src/text/cleanup.rs`
- Modify: `crates/medict-core/src/text/mod.rs`
- Copy: `src-tauri/src/audio_toolkit/text.rs` → funciones `remove_filler_words` y `apply_custom_words` dentro de `cleanup.rs`/`vocabulary.rs` (con sus tests)
- Test: `tests/text_es.rs`, `tests/text_en.rs` (secciones puntuación/vocabulario), `tests/text_chunks.rs`

**Interfaces:**
- Consumes: `LangRules`, `TextChunk`, `numbers::apply` (Task 3), `Profile` (Task 2).
- Produces:
  - `pub fn process(text: &str, profile: &Profile) -> String` — texto completo.
  - `pub struct StreamProcessor` con `pub fn new(profile: Profile) -> Self`, `pub fn push(&mut self, fragment: &str) -> String` (devuelve el texto ya resoluble; retiene `carry`), `pub fn finish(&mut self) -> String`.
  - Orden fijo: `numbers` → `punctuation` → `vocabulary` (reemplazos del perfil, palabra completa; luego `apply_custom_words` con el vocabulario) → `cleanup` (muletillas, espacios dobles, espacio antes de signo, mayúscula al inicio y tras `.`/`?`/`!`/nueva línea).
  - `dictated`: primero se eliminan `. , ; : ? ! ¿ ¡` producidos por el modelo (no los generados por `numbers`, que ya son dígitos) y luego se aplican todos los comandos. `hybrid`: no se elimina nada y solo se aplican comandos con `hybrid = true`. `auto`: no se aplican comandos.
  - Comandos `es` (con `hybrid`): coma (no), punto (no), punto y seguido (sí), punto y aparte (sí, salida `".\n"`), nueva línea (sí, `"\n"`), nuevo párrafo (sí, `"\n\n"`), dos puntos (sí), punto y coma (sí), abrir paréntesis (sí), cerrar paréntesis (sí), abrir interrogación (sí, `¿`), cerrar interrogación (sí, `?`), abrir exclamación (sí), cerrar exclamación (sí), guion (no), abrir comillas (sí), cerrar comillas (sí). `en`: comma (no), period/full stop (no), new line (sí), new paragraph (sí), colon (no), semicolon (sí), open/close parenthesis (sí), question mark (sí), exclamation mark/point (sí), dash/hyphen (no), open/close quote (sí).
  - Si `LangRules::builtin(profile.language)` es `None` (o `language == "auto"`), se usa la regla del idioma detectado si se conoce y si no `es`; el comportamiento con idioma desconocido: solo `vocabulary` y `cleanup`.

- [ ] **Step 1: Tests**: dictated es: `"paciente estable coma sin fiebre punto"`→`"Paciente estable, sin fiebre."`; `"motivo de consulta dos puntos dolor torácico punto y aparte exploración"`→`"Motivo de consulta: dolor torácico.\nExploración"`; hybrid es: `"Desde el punto de vista clínico, estable nueva línea plan"`→`"Desde el punto de vista clínico, estable\nPlan"`; auto: `"tiene buena evolución punto"` queda `"Tiene buena evolución punto"`; reemplazo `fa→FA` sobre `"paciente con fa crónica"`→`"Paciente con FA crónica"` y no toca `"fármaco"`; dictated en: `"patient is stable comma afebrile period"`→`"Patient is stable, afebrile."`. `text_chunks.rs`: para 10 frases de las tablas, partir en todos los puntos de corte entre palabras y comprobar `StreamProcessor` (push de cada parte + finish) == `process(frase)`; caso clave: `["dosis de tres coma", "cinco miligramos punto"]` en dictated → `"Dosis de 3,5 mg."`.
- [ ] **Step 2:** → FAIL.
- [ ] **Step 3:** Implementar.
- [ ] **Step 4:** `cargo test -p medict-core --no-default-features --test text_es --test text_en --test text_chunks` → PASS.
- [ ] **Step 5:** Commit `feat(core): add punctuation, vocabulary and streaming text pipeline`.

### Task 5: Motor de transcripción aislado

**Files:**
- Copy: `src-tauri/src/engine_supervisor/` → `crates/medict-core/src/engine/` (mod, protocol, supervisor, worker y sus tests); ajustar rutas `crate::engine_supervisor` → `crate::engine`
- Modify: `crates/medict-core/src/lib.rs`, `Cargo.toml` (dependencias que use: `transcribe-cpp`, `serde`, `log`, etc.)

**Interfaces:**
- Produces (sin cambios de firma respecto al original): `engine::{EngineSupervisor, LoadSpec, EngineError, CancelMark, StreamHandle, StreamProgress, Finalized, LoadedInfo, DeviceInfo, DeviceSelector, WORKER_FLAG, is_worker_invocation, run_worker}`. Variables de entorno `MEDICT_TRANSCRIBE_WORKER_EXE`, `MEDICT_WORKER_FAULT*` se conservan.

- [ ] **Step 1:** Copiar y compilar: `cargo test -p medict-core --no-default-features engine` → los tests portados compilan y pasan (los que requieren modelo siguen `#[ignore]` como en el original).
- [ ] **Step 2:** `cargo build -p medict-core` (con `gpu`) en Windows: si falta Vulkan SDK, documentar en BUILD-native.md (Tarea 18) y verificar solo `--no-default-features`.
- [ ] **Step 3:** Commit `feat(core): port isolated transcription engine`.

### Task 6: Modelos (catálogo y descarga)

**Files:**
- Copy+adapt: `src-tauri/src/catalog/` → `crates/medict-core/src/models/catalog/`; `managers/model.rs`, `managers/model/download.rs` (+ `download/tests.rs`), `managers/gguf_meta.rs`, `managers/model_capabilities.rs` → `src/models/`
- Remove from port: detector de idioma (`LANGUAGE_DETECTOR_ID`, `download_language_detector`, `language_detector_path`), modelos retirados (`RetiredModel`, `get_retired_models`, `delete_retired_model`).

**Interfaces:**
- Consumes: `Host`, `Paths.models_dir`, `CoreEvent::{DownloadProgress, ModelsChanged}`, `NoticeCode::DownloadFailed`.
- Produces: `pub struct ModelManager` con `pub fn new(host: Host) -> Result<Self>`, `get_available_models() -> Vec<ModelInfo>`, `get_model_info(&str) -> Option<ModelInfo>`, `pub async fn download_model(&self, id: &str) -> Result<()>`, `cancel_download(&str) -> Result<()>`, `delete_model(&str) -> Result<()>`, `get_model_path(&str) -> Result<PathBuf>`, `set_runtime_capabilities(...)` (misma firma original). `ModelInfo` sin cambios. Cada `app_handle.emit("model-download-progress", p)` pasa a `host.emit(CoreEvent::DownloadProgress{model, done, total})`; los demás `emit` de cambio de estado pasan a `CoreEvent::ModelsChanged`.
- El runtime async: `ModelManager` recibe un `tokio::runtime::Handle` en `new`? **No**: `Core` (Tarea 10) posee un runtime `tokio` multi-hilo y llama a `download_model` con `rt.spawn`.

- [ ] **Step 1:** Portar tests existentes de `download/tests.rs` y de catálogo; añadir `progress_events_emitted` usando el servidor local que ya montan esos tests: tras descargar, el receptor contiene ≥1 `DownloadProgress` y un `ModelsChanged`.
- [ ] **Step 2:** `cargo test -p medict-core --no-default-features models` → FAIL hasta portar.
- [ ] **Step 3:** Portar.
- [ ] **Step 4:** → PASS.
- [ ] **Step 5:** Commit `feat(core): port model catalog and downloads`.

### Task 7: Audio y troceado configurable

**Files:**
- Copy+adapt: `src-tauri/src/audio_toolkit/{audio,vad,chunking.rs,constants.rs,utils.rs,mod.rs}` (sin `lang_id.rs` ni `text.rs`) → `crates/medict-core/src/audio/toolkit/`; `managers/audio.rs` → `src/audio/manager.rs`
- Remove from port: `helpers::clamshell`, AirPods mode, `update_airpods_mode`, `update_selected_channel` si depende de UI.

**Interfaces:**
- Consumes: `Host`, `SettingsStore`, `ChunkingSettings`, `NoticeCode::{MicrophoneUnavailable, MicrophoneSilent}`.
- Produces:
  - `Chunker::new(make_scorer: MakeScorer, cfg: ChunkingSettings) -> Chunker` — las constantes `TARGET_SECONDS`, `MAX_CHUNK_SAMPLES`, `MIN_CHUNK_SAMPLES`, `LOOKAHEAD_SAMPLES`, `MIN_SILENCE_SAMPLES` pasan a campos derivados de `cfg` (lookahead = min).
  - `AudioRecordingManager::new(host: Host, settings: SettingsStore, stream: Arc<StreamRouter>) -> Result<Self>`; resto de API pública igual (`try_start_recording`, `stop_recording`, `cancel_generation`, `last_input_silent`, `preload_vad`, `apply_mute`/`remove_mute`, `update_selected_device`, `invalidate_device_cache`). `Level` se emite como `CoreEvent::Level(f32)`.
  - `pub fn list_input_devices() -> Vec<AudioDevice>` con `pub struct AudioDevice { pub id: String, pub name: String, pub is_default: bool }`.
- `StreamRouter` se mueve aquí desde `managers/transcription.rs` (lo usan audio y transcripción).

- [ ] **Step 1:** Portar los tests de `chunking.rs` y `audio/sink/tests.rs`; añadir `chunker_respects_config`: con `ChunkingSettings{target_secs:5.0, min_secs:2.0, max_secs:8.0, min_pause_ms:100}`, empujar 20 s de ruido continuo sin pausas → todos los trozos ≤ 8 s y ≥ 2 s salvo el último.
- [ ] **Step 2:** → FAIL.
- [ ] **Step 3:** Portar.
- [ ] **Step 4:** `cargo test -p medict-core --no-default-features audio` → PASS.
- [ ] **Step 5:** Commit `feat(core): port audio capture with configurable chunking`.

### Task 8: Transcripción (lotes, streaming, troceado en vivo)

**Files:**
- Copy+adapt: `managers/transcription.rs` (+ `transcription/{live,chunked,policy,job}.rs` y cualquier submódulo que importen) → `crates/medict-core/src/transcription/`
- Remove from port: `language_detection` (sustituir `Plan` por `pub enum LanguageChoice { Auto, Fixed(String) }` derivado de `Settings.language`), `chinese_script`, `overlay` (sus `emit` pasan a eventos), `LoadingGuard` se conserva.

**Interfaces:**
- Consumes: `EngineSupervisor` (T5), `ModelManager` (T6), `AudioRecordingManager`, `StreamRouter`, `Chunker` (T7), `SettingsStore`, `Host`.
- Produces: `TranscriptionManager::new(host: Host, settings: SettingsStore, models: Arc<ModelManager>, engine: Arc<EngineSupervisor>) -> Result<Self>`; `load_model(&str)`, `unload_model()`, `is_model_loaded()`, `get_current_model()`; y la API de sesión que hoy usa `actions.rs` (iniciar sesión en vivo, alimentar, finalizar → `RunOutcome` con texto crudo). Los eventos de vista previa salen como `CoreEvent::LiveText{committed, tentative}`. Fallos de carga → `Notice ModelLoadFailed`; ninguno seleccionado → `Notice NoModelSelected`.
- Mantener sin cambios la lógica de unir trozos (`join_chunks`/`join_transcripts`) y la política de streaming nativo vs troceado.

- [ ] **Step 1:** Portar los tests unitarios existentes (incluido el de prompt de custom words). Crear `tests/integration_wav.rs` con `#[ignore]` `transcribes_test_wav`: requiere `MEDICT_TEST_MODEL` (ruta GGUF) y `MEDICT_TEST_WAV`; transcribe y comprueba texto no vacío.
- [ ] **Step 2:** → FAIL.
- [ ] **Step 3:** Portar.
- [ ] **Step 4:** `cargo test -p medict-core --no-default-features transcription` → PASS. Con un modelo descargado (p. ej. Moonshine base o Whisper small): `MEDICT_TEST_MODEL=… MEDICT_TEST_WAV=… cargo test -p medict-core --test integration_wav -- --ignored` → PASS.
- [ ] **Step 5:** Commit `feat(core): port transcription with live streaming and chunking`.

### Task 9: Salida (pegado)

**Files:**
- Copy+adapt: `clipboard.rs`, `paste_tx/{mod,windows,macos}.rs`, `input.rs` → `crates/medict-core/src/output/`

**Interfaces:**
- Consumes: `Settings.paste_method`, `NoticeCode::PasteFailed`.
- Produces: `pub fn paste(text: &str, cfg: &PasteConfig) -> Result<PasteOutcome, PasteError>` con `pub struct PasteConfig { pub method: PasteMethod, pub restore_clipboard: bool /* true */, pub restore_delay_ms: u64 /* valor actual de Handy */ }`; `PasteOutcome` igual que el original. El ejecutor de hilo principal en macOS (hoy vía `AppHandle::run_on_main_thread`) pasa a un `pub trait MainThread: Send + Sync { fn run(&self, f: Box<dyn FnOnce() + Send>); }` que `medict-app` implementa con `slint::invoke_from_event_loop`; `paste` recibe `&dyn MainThread`.
- `pub fn active_window_id() -> Option<u64>` (Windows: `GetForegroundWindow`; macOS: PID de la app frontal; Linux X11: `_NET_ACTIVE_WINDOW` si está disponible, si no `None`) para el modo progresivo.

- [ ] **Step 1:** Portar los tests unitarios de `paste_tx` (`evaluate`, recibos). Añadir `paste_failure_keeps_text_in_clipboard` usando una costura: `paste_with(text, cfg, chord: &dyn Fn() -> Result<()>)` cuando el envío del atajo falla devuelve `Err(PasteError::KeystrokeFailed)` y el portapapeles contiene `text` (test `#[ignore]` en CI sin escritorio; ejecutarlo localmente).
- [ ] **Step 2:** → FAIL. **Step 3:** Portar. **Step 4:** `cargo test -p medict-core --no-default-features output` → PASS; `-- --ignored paste_failure` localmente → PASS.
- [ ] **Step 5:** Commit `feat(core): port reliable paste output`.

### Task 10: Coordinador, dictado y fachada `Core`

**Files:**
- Copy+adapt: `transcription_coordinator.rs` → `crates/medict-core/src/coordinator.rs`
- Create: `src/dictation.rs` (sustituye `actions.rs`: iniciar → grabar → transcribir → `text::process`/`StreamProcessor` → pegar), `src/core.rs`
- Test: `crates/medict-core/tests/coordinator.rs`

**Interfaces:**
- Consumes: todo lo anterior.
- Produces:
  - `Core` con la API de la spec §3.1: `start(CoreConfig) -> Result<(Core, Receiver<CoreEvent>)>`, `input(DictationInput)`, `settings()`, `update_settings(..)`, `profiles()`, `save_profile(..)`, `delete_profile(&str)`, `set_active_profile(..)`, `models()`, `download_model(..)`, `cancel_download(..)`, `select_model(..)`, `audio_devices()`, `shutdown()`.
  - `pub struct CoreConfig { pub paths: Paths, pub main_thread: Arc<dyn MainThread>, pub gpu_allowed: bool }`.
  - `DictationInput { Press(InputSource), Release(InputSource), Toggle(InputSource), Cancel(InputSource) }`, `InputSource { Keyboard, Device(String /* DeviceId */), Tray, Cli }`.
  - Costura de prueba: `dictation.rs` usa `pub(crate) trait Pipeline { fn start(&self) -> Result<()>; fn stop(&self) -> Result<String /* texto crudo */>; fn cancel(&self); fn paste(&self, text: &str) -> Result<()>; }`; la implementación real envuelve audio+transcripción+salida; los tests usan una falsa.
  - Modo progresivo: con `StreamingOutput::Progressive`, cada `committed` nuevo pasa por `StreamProcessor::push` y se pega; antes de cada pegado se compara `active_window_id()` con el del inicio; si difiere se deja de pegar, el resto se pega solo al portapapeles y se emite `Notice FocusChangedDuringProgressive`.
  - Toda la lógica de gracia de liberación, pulsaciones encoladas y cancelación del coordinador original se conserva; `binding_id` se sustituye por `InputSource`.

- [ ] **Step 1: Tests** (con `Pipeline` falso): `hold_records_and_pastes` (Press→Release ⇒ estados `Recording, Transcribing, Pasting, Idle` y `Pasted{text}` con el texto procesado por el perfil activo); `toggle_twice` (Toggle, Toggle ⇒ igual); `device_and_keyboard_share_state` (Press(Device) luego Toggle(Keyboard) ⇒ detiene la misma sesión); `cancel_mid_recording` (⇒ `Idle`, sin `Pasted`); `device_disconnect_cancels` (Press(Device("d1")) y luego `Cancel(Device("d1"))` ⇒ `Idle` + sin `Pasted`; la app emitirá el `Notice` `DeviceDisconnected`); `no_model_notice` (`Pipeline::start` devuelve error `NoModel` ⇒ `Notice NoModelSelected`, estado `Idle`); `paste_failure_notice` (`paste` falla ⇒ `Notice PasteFailed`, `Idle`); `press_while_busy_is_queued` (portado del original).
- [ ] **Step 2:** → FAIL. **Step 3:** Implementar. **Step 4:** `cargo test -p medict-core --no-default-features --test coordinator` → PASS.
- [ ] **Step 5:** Commit `feat(core): add dictation coordinator and Core facade`.

### Task 11: Atajos de teclado

**Files:**
- Copy+adapt: `shortcut/handy_keys.rs` (+ partes de `shortcut/mod.rs` y `handler.rs` necesarias) → `crates/medict-core/src/shortcuts.rs`

**Interfaces:**
- Consumes: `Core::input`, `Settings.shortcut`, `Settings.activation`.
- Produces: `pub struct Shortcuts` con `pub fn start(shortcut: &str, on_input: impl Fn(DictationInput) + Send + 'static) -> Result<Shortcuts>`, `pub fn rebind(&self, shortcut: &str) -> Result<()>`, `pub fn capture_next(&self) -> Result<String>` (para el campo "pulsa tu atajo" de ajustes; bloquea hasta la próxima combinación o 10 s), `pub fn validate_shortcut(raw: &str) -> Result<()>` (portada). `Core::start` crea `Shortcuts` y enruta a `input`. Tecla Escape durante grabación ⇒ `Cancel(Keyboard)` (comportamiento actual).

- [ ] **Step 1:** Portar tests de `validate_shortcut`; test `rebind_rejects_invalid` (`rebind("ctrl+")` ⇒ `Err`).
- [ ] **Step 2-4:** FAIL → portar → `cargo test -p medict-core --no-default-features shortcuts` PASS. Verificación manual en Tarea 14.
- [ ] **Step 5:** Commit `feat(core): port global shortcuts`.

---

## Hito B — Dictáfonos

### Task 12: Perfiles de dispositivo y decodificación

**Files:**
- Create: `crates/medict-devices/Cargo.toml`, `src/lib.rs`, `src/profile.rs`, `src/decode.rs`, `devices/*.toml`
- Test: `crates/medict-devices/tests/decode.rs`

**Interfaces:**
- Produces:
  - `DictationButton`, `DeviceEvent`, `Led` como en la spec §3.2; `pub type DeviceId = String` (`"{vid:04x}:{pid:04x}:{serial|path}"`).
  - `pub struct DeviceProfile { pub name: String, pub vendor_id: u16, pub product_ids: Vec<u16>, pub usage_page: Option<u16>, pub buttons: Vec<ButtonSpec>, pub leds: Vec<LedSpec>, pub verified: bool }`, `pub struct ButtonSpec { pub button: DictationButton, pub byte: usize, pub mask: u8 }`, `pub struct LedSpec { pub led: Led, pub report: Vec<u8> }`.
  - `pub fn builtin_profiles() -> Vec<DeviceProfile>` (TOML incluidos con `include_str!`) y `pub fn load_profiles(dir: &Path) -> Vec<DeviceProfile>` (perfiles del usuario en `data_dir/devices/`, tienen prioridad por VID/PID).
  - `pub struct Decoder` con `pub fn new(profile: &DeviceProfile) -> Self` y `pub fn feed(&mut self, report: &[u8]) -> Vec<(DictationButton, bool /* pressed */)>` — emite solo transiciones respecto al informe anterior.
- Datos iniciales: VID Philips `0x0911` (SpeechMike III `0x0c1c` según speechmike-ptt; resto de PIDs y bits a completar desde ese proyecto y libspeechmike), Nuance PowerMic VID `0x0554`. Todos los perfiles con `verified = false` hasta la validación con hardware (spec P1). El implementador toma los mapas de bits de esas fuentes; si una fuente no da un dato, el botón se omite del perfil (no se inventa).

- [ ] **Step 1: Tests**: `decoder_emits_transitions` (perfil sintético con `Record` en byte 1 mask `0x01`: informes `[0,0]`, `[0,1]`, `[0,1]`, `[0,0]` ⇒ `[(Record,true)]`, `[]`, `[(Record,false)]`); `two_buttons_same_report`; `builtin_profiles_parse` (todos los TOML cargan y no hay VID/PID duplicados); `user_profile_overrides_builtin`.
- [ ] **Step 2-4:** FAIL → implementar → `cargo test -p medict-devices` PASS.
- [ ] **Step 5:** Commit `feat(devices): add dictation device profiles and report decoder`.

### Task 13: Monitor HID, LEDs y diagnóstico

**Files:**
- Create: `crates/medict-devices/src/monitor.rs`, `src/led.rs`, `examples/hid_dump.rs`, `crates/medict-devices/udev/70-medict-dictation.rules`

**Interfaces:**
- Consumes: `DeviceProfile`, `Decoder` (T12).
- Produces: `pub struct DeviceMonitor` con `pub fn start(profiles: Vec<DeviceProfile>, diagnostic: Arc<AtomicBool>) -> (DeviceMonitor, Receiver<DeviceEvent>)`, `pub fn set_led(&self, device: &DeviceId, led: Led)`, `pub fn connected(&self) -> Vec<DeviceInfo>`, `pub fn stop(self)`. `pub struct DeviceInfo { pub id: DeviceId, pub name: String, pub profile: String, pub verified: bool }`. Un hilo por dispositivo abierto con `read_timeout(100 ms)`; sondeo de enumeración cada 1 s; un error de lectura ⇒ `Disconnected` y cierre del hilo; si `diagnostic` está activo, cada informe ⇒ `RawReport`.
- `hid_dump`: `cargo run -p medict-devices --example hid_dump [-- --vid 0911]` lista dispositivos HID e imprime cada informe en hex con los bits cambiados resaltados.
- Regla udev: acceso `hidraw` para VID `0911` y `0554` (`TAG+="uaccess"`).

- [ ] **Step 1:** Test unitario con una costura `trait HidBackend { fn enumerate(&self) -> Vec<RawDevice>; fn open(&self, d: &RawDevice) -> Result<Box<dyn HidHandle>>; }` y un backend falso: `disconnect_emits_event` (el falso devuelve error de lectura ⇒ `Disconnected(id)`), `hotplug_emits_connected`, `diagnostic_emits_raw`.
- [ ] **Step 2-4:** FAIL → implementar (backend real con `hidapi`) → `cargo test -p medict-devices` PASS; `cargo run -p medict-devices --example hid_dump` lista los HID del equipo sin pánico.
- [ ] **Step 5:** Commit `feat(devices): add HID monitor, LEDs and diagnostic dump`.

---

## Hito C — Aplicación

### Task 14: Esqueleto de `medict-app`, cableado y primera prueba de bandeja (R1)

**Files:**
- Create: `crates/medict-app/Cargo.toml` (`[[bin]] name = "medict"`), `build.rs` (`slint_build::compile_with_config("ui/app.slint", CompilerConfiguration::new().with_bundled_translations("i18n"))`), `ui/app.slint`, `ui/tray.slint`, `src/main.rs`, `src/wiring.rs`, `src/single_instance.rs`, `src/tray.rs`, `i18n/{es,en}/LC_MESSAGES/medict.po`
- Move: iconos `src-tauri/icons/*` y `src-tauri/resources/{tray_*,handy*.png,recording.png,transcribing.png,*.wav}` → `crates/medict-app/assets/` (copiar; los originales siguen para la app Tauri hasta la Tarea 19). Renombrar `handy.png`→`tray_colored.png`, `handy_warning.png`→`tray_colored_warning.png` en la copia.

**Interfaces:**
- Consumes: `Core`, `CoreEvent`, `Shortcuts` (vía `Core`), `DeviceMonitor`, `ButtonAction`.
- Produces:
  - `main`: si `engine::is_worker_invocation()` ⇒ `std::process::exit(engine::run_worker())` antes de cualquier otra cosa; CLI con `clap`: `--toggle-transcription`, `--cancel`, `--start-hidden`, `--debug`.
  - `single_instance::acquire(name: &str) -> Instance` con `enum Instance { Primary(Receiver<CliCommand>), Secondary(Sender) }`; una segunda instancia envía su comando por el socket local (`interprocess`) y termina.
  - `wiring::run(core, events, monitor, ui)`: hilo que lee `CoreEvent` y aplica en la UI con `slint::invoke_from_event_loop`; hilo que lee `DeviceEvent`, traduce `Button` con `Settings.button_map` a `DictationInput` (`HoldToRecord`: press⇒`Press`, release⇒`Release`; `ToggleRecording`: press⇒`Toggle`; `StopAndPaste`: press⇒`Release` si graba; `Cancel`⇒`Cancel`; `NextProfile`/`SetProfile` ⇒ `core.set_active_profile`), y ante `Disconnected` de un dispositivo que inició la grabación ⇒ `core.input(Cancel(Device(id)))` + `Notice DeviceDisconnected`; LEDs: `Recording`⇒`Led::Record`, `Idle`⇒`Led::Standby`.
  - Logs con `log` + archivo rotativo en `Paths.logs_dir`.
- **Prueba de R1:** `SystemTrayIcon` con menú Empezar/Parar, Perfil ▸ (submenú con los perfiles), Ajustes, Salir en Windows. Si el submenú no es posible en Slint 1.17, implementar `src/tray.rs` con el crate `tray-icon` (+ `muda`) y anotar la decisión en el commit.

- [ ] **Step 1:** Test `button_mapping` (unitario en `wiring.rs`): con el mapa por defecto, `Button{Trigger, pressed:true}` ⇒ `Press(Device(id))`, `pressed:false` ⇒ `Release`, `Record` ⇒ `Toggle`, `F4` ⇒ `Cancel`, `F1` ⇒ llamada a siguiente perfil.
- [ ] **Step 2:** FAIL → implementar → `cargo test -p medict-app` PASS.
- [ ] **Step 3: Verificación manual (Windows):** `cargo run -p medict-app --no-default-features` ⇒ icono en bandeja, menú con submenú de perfiles, el atajo graba y pega en el Bloc de notas (con un modelo ya descargado en `models_dir`; si no hay, `Notice NoModelSelected` visible como tooltip/notificación). `medict --toggle-transcription` desde otra terminal alterna la grabación.
- [ ] **Step 4:** Commit `feat(app): add Slint app shell, tray, wiring and single instance`.

### Task 15: Píldora flotante

**Files:**
- Create: `crates/medict-app/ui/overlay.slint`, `src/overlay_native.rs`

**Interfaces:**
- Consumes: `CoreEvent::{State, Level, LiveText, Notice}`, `StreamingOutput`.
- Produces: componente `Overlay` (estados `recording` con barra de nivel, `transcribing` con spinner, `preview` que crece hasta panel de ~420×160 lógico mostrando `committed` en color normal y `tentative` atenuado, `notice` con título traducido del `NoticeCode`, que se desvanece a los 4 s). `overlay_native::make_passive(window: &slint::Window)`:
  - Windows: añadir `WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT | WS_EX_LAYERED` y `HWND_TOPMOST` vía `windows-sys` sobre el `HWND` de winit.
  - macOS: convertir a panel no activante (`NSWindowStyleMaskNonactivatingPanel`, nivel `NSStatusWindowLevel`, `ignoresMouseEvents = YES`, `collectionBehavior` en todos los espacios) vía `objc2-app-kit`.
  - Linux X11: `WindowLevel::AlwaysOnTop`, `set_cursor_hittest(false)`, sin decoración, tipo `_NET_WM_WINDOW_TYPE_NOTIFICATION`.
  - Linux Wayland: no crear la ventana; mostrar el estado en la bandeja y una notificación del sistema (`notify-rust`) para `Notice`.
- Posición: centrada abajo en el monitor del cursor, 48 px sobre el borde.

- [ ] **Step 1: Verificación manual por plataforma** (no automatizable): en Windows, con el Bloc de notas enfocado, dictar ⇒ la píldora aparece, el foco sigue en el Bloc de notas (el cursor de texto parpadea), los clics atraviesan la píldora, el texto se pega. Repetir en macOS cuando haya equipo.
- [ ] **Step 2:** Commit `feat(app): add passive recording overlay`.

### Task 16: Ventana de ajustes

**Files:**
- Create: `crates/medict-app/ui/settings/{window,general,models,text,devices,advanced,about}.slint`, `src/settings_bridge.rs`

**Interfaces:**
- Consumes: `Core::{settings, update_settings, profiles, save_profile, delete_profile, set_active_profile, models, download_model, cancel_download, select_model, audio_devices}`, `Shortcuts::capture_next`, `DeviceMonitor::{connected, set_led}`, `CoreEvent::{SettingsChanged, ProfilesChanged, ModelsChanged, DownloadProgress}`, `DeviceEvent::{Button, RawReport}`.
- Produces: páginas según spec §6.3:
  - General: micrófono (lista + "usar el del dictáfono al conectarlo"), atajo (botón "cambiar" ⇒ `capture_next`), activación, idioma (`auto`/`es`/`en`), inicio automático (`auto-launch`), iniciar oculto, silenciar al grabar.
  - Modelos: lista de `ModelInfo` con tamaño, idiomas, streaming sí/no, descargar/cancelar con barra de progreso, borrar, seleccionar.
  - Texto y perfiles: perfil activo, crear/renombrar/borrar perfil, idioma del perfil, modo de puntuación, números on/off, lista editable de vocabulario, tabla editable de reemplazos (desde/hacia/mayúsculas).
  - Dictáfonos: dispositivos conectados (con marca "no verificado" si `verified=false`), prueba en vivo (cada `DictationButton` como chip que se ilumina al pulsar), tabla de mapeo botón⇒`ButtonAction`, prueba de LEDs, interruptor de diagnóstico que muestra `RawReport` en hex con bits cambiados resaltados.
  - Avanzado: los cuatro valores de troceado (con el aviso de precisión), salida de streaming, método de pegado.
  - Acerca de: versión, licencia MIT, créditos a Handy, `AboutSlint`.
- Todos los textos con `@tr()`; añadir las cadenas a `es` y `en` `.po`.

- [ ] **Step 1:** Test `settings_bridge` unitario: convertir `Settings` ⇄ modelo Slint ida y vuelta sin pérdida (`Settings::default()` y un caso con todos los campos cambiados).
- [ ] **Step 2:** FAIL → implementar → `cargo test -p medict-app` PASS.
- [ ] **Step 3: Verificación manual:** cambiar cada ajuste, reiniciar la app y comprobar que persiste; descargar un modelo pequeño con progreso; editar un perfil y ver el efecto en un dictado (reemplazo `fa→FA`); con un dictáfono conectado, los chips se iluminan.
- [ ] **Step 4:** Commit `feat(app): add settings window`.

### Task 17: Primer arranque

**Files:**
- Create: `crates/medict-app/ui/wizard.slint`, `src/permissions.rs`

**Interfaces:**
- Consumes: `Core::{models, download_model, select_model, input}`, `CoreEvent::{DownloadProgress, Pasted}`.
- Produces: asistente de 4 pasos mostrado si `Settings.model` es `None`: (1) bienvenida; (2) permisos — macOS: micrófono y accesibilidad con botones que abren Preferencias del Sistema y comprobación en vivo (`permissions::microphone_granted()`, `permissions::accessibility_granted()`; en Windows/Linux devuelven `true`); (3) elegir modelo recomendado según idioma (es ⇒ el recomendado multilingüe del catálogo) y descargarlo; (4) dictado de prueba en un campo de texto propio del asistente mostrando el resultado procesado.

- [ ] **Step 1: Verificación manual:** borrar `data_dir`, arrancar ⇒ asistente; completar ⇒ queda en bandeja con modelo seleccionado; segundo arranque ⇒ sin asistente.
- [ ] **Step 2:** Commit `feat(app): add first-run wizard`.

### Task 18: Empaquetado, documentación y medición

**Files:**
- Create: `crates/medict-app/Cargo.toml` `[package.metadata.packager]` (producto `Medict`, identificador `com.ajroas.medict`, iconos de `assets/`, recursos: `assets/`, librerías de transcribe.cpp preparadas como hoy por `scripts/ci/stage-transcribe-libs.sh`, formatos `nsis`, `dmg`, `deb`, `appimage`), `BUILD-native.md`, `scripts/measure.ps1`
- Modify: `README.md` (sección "Native build (preview)")

**Interfaces:**
- Produces: `cargo packager -p medict-app --release` genera instalador Windows; `BUILD-native.md` documenta requisitos (Rust, CMake, Vulkan SDK opcional con feature `gpu`, regla udev en Linux, modo HID del SpeechMike).
- `scripts/measure.ps1`: arranca un ejecutable, espera a que exista su icono/ventana (máx. 30 s), mide el tiempo y el `WorkingSet64` total de su árbol de procesos tras 10 s en reposo; imprime `startup_ms` y `idle_mb`.

- [ ] **Step 1:** `cargo packager -p medict-app --release` ⇒ instalador; instalarlo, arrancar, dictar ⇒ OK.
- [ ] **Step 2:** Medir medict nativo y Handy v0.10.3 (`src-tauri` en release o instalador oficial) con `scripts/measure.ps1`; registrar resultados en `BUILD-native.md`. Criterio de éxito: nativo < Tauri en ambos valores.
- [ ] **Step 3:** Commit `chore(app): add packaging, native build docs and measurements`.

### Task 19: Retirar Tauri y React (requiere confirmación del usuario)

**Files:**
- Delete: `src/`, `src-tauri/`, `public/`, `tests/` (Playwright), `package.json`, `bun.lock`, `index.html`, `vite.config.ts`, `tsconfig*.json`, `eslint.config.js`, `playwright.config.ts`, `.nix/` y `flake.nix`/`nix/` si no se portan, workflows de `.github/` ligados a Tauri.
- Modify: `Cargo.toml` (quitar `src-tauri` de members), `README.md`, `AGENTS.md`/`CLAUDE.md`, `BUILD.md` (sustituir por `BUILD-native.md`).

- [ ] **Step 1:** Pedir confirmación explícita al usuario tras mostrarle las mediciones de la Tarea 18 y una sesión de prueba real. **No ejecutar sin ella.**
- [ ] **Step 2:** Borrar, `cargo build --workspace` y `cargo test --workspace --no-default-features` ⇒ OK.
- [ ] **Step 3:** Commit `chore: remove Tauri and React app`.

---

## Orden y dependencias

T1 → T2 → T3 → T4 (texto) · T1 → T5 → T6 → T7 → T8 → T9 → T10 → T11 (núcleo) · T12 → T13 (dispositivos, independiente del núcleo tras T1) · T10+T11+T13 → T14 → T15 → T16 → T17 → T18 → T19.

**MVP utilizable** = T1–T17 (dictar con atajo o dictáfono, píldora, ajustes, perfiles). T18 lo empaqueta y mide; T19 limpia.
