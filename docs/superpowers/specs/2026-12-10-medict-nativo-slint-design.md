# medict nativo con Slint — Diseño (fase uno)

- **Fecha:** 2026-12-10
- **Estado:** pendiente de revisión
- **Repositorio:** `AjRoAs/medict` (fork de `cjpais/handy`, ya renombrado a medict)

## 1. Objetivo y contexto

medict deja Tauri y React por completo y pasa a ser una aplicación **nativa y multiplataforma** (Windows, macOS, Linux) escrita solo en Rust, con interfaz en **Slint**.

**Motivos (del usuario):**

1. **Rendimiento y recursos:** sin navegador embebido; menos memoria y arranque más rápido.
2. **Fiabilidad:** eliminar los problemas de WebView2/WebKitGTK, la píldora flotante y los permisos ligados al webview.
3. **Control y simplicidad:** una sola base de código en Rust, sin toolchain web, fácil de extender hacia funciones médicas.

**Criterio de éxito de la fase uno:** dictar con el atajo de teclado o con un botón de SpeechMike/PowerMic y obtener el texto pegado en la aplicación activa, ya procesado (puntuación, números, vocabulario), con menor memoria en reposo y menor tiempo de arranque que la versión Tauri actual (v0.10.3) en la misma máquina.

**Consecuencia aceptada:** se pierde la posibilidad de fusionar cambios de Handy de forma automática; las mejoras del original se portarán a mano si interesan.

## 2. Alcance

### Dentro de la fase uno

- Bandeja del sistema, atajo de dictado (mantener/alternar), píldora flotante.
- Transcripción local con aislamiento de proceso, streaming nativo y troceado en vivo con parámetros configurables.
- Pegado fiable de texto.
- Ajustes básicos: micrófono, atajo, modo, modelo, idioma, inicio automático.
- Gestión de modelos: catálogo, descarga verificada, selección.
- Pipeline de texto: puntuación automática/dictada/híbrida, números y unidades, vocabulario y reemplazos, todo en **español e inglés**.
- Perfiles (vocabulario + reemplazos + puntuación + idioma).
- Dictáfonos USB en vivo: Philips SpeechMike/SpeechOne y Nuance PowerMic (botones + LEDs).
- Interfaz en español e inglés; tema claro/oscuro según el sistema.

### Fuera de la fase uno

- Historial, post-procesado con LLM, transcripción de archivos, detección de idioma propia, script chino, hook de transcripción, modo portable, actualizador automático, firma de código.
- Los 28 idiomas de interfaz de Handy (se podrán convertir más adelante).
- Comandos de voz tipo Dragon Medical (más allá de la puntuación dictada).
- Importación de grabadoras portátiles (DSS/DS2).
- Fechas, horas y expresiones numéricas complejas en el pipeline de texto (fase dos).

### Subproyectos posteriores (cada uno con su propia especificación)

- **Subproyecto 2 — Personalización por correcciones:** ventana de revisión del último dictado, aprendizaje de reemplazos/vocabulario a partir de correcciones, y guardado opcional (con consentimiento) de pares audio + texto corregido.
- **Subproyecto 3 — Fine-tuning:** ajuste del modelo (p. ej. LoRA sobre Whisper) con esos pares, exportación a GGUF y carga en medict como un modelo más.

## 3. Arquitectura

```
medict/
├── Cargo.toml              (workspace)
└── crates/
    ├── medict-core/        biblioteca: sin interfaz, sin Tauri
    ├── medict-devices/     biblioteca: dictáfonos HID
    └── medict-app/         binario "medict": Slint, bandeja, píldora, cableado
```

Cuando la fase uno alcance el criterio de éxito se eliminan `src/` (React), `src-tauri/`, `package.json`, `bun.lock`, `index.html`, `vite.config.ts` y la configuración de Tauri. Hasta entonces conviven y la app Tauri sigue compilando como referencia.

### 3.1 `medict-core`

Se adapta (copiando y recortando) desde `src-tauri/src`:

| Módulo | Origen | Responsabilidad |
|---|---|---|
| `audio` | `managers/audio.rs`, `audio_toolkit/{audio,vad}`, crate `handy-recorder` | Captura, VAD, niveles, mute durante grabación |
| `engine` | `engine_supervisor/` | transcribe.cpp en proceso hijo (el binario `medict` relanzado con el flag de worker); recuperación de caídas y reintento en CPU |
| `transcription` | `managers/transcription.rs`, `transcription/{live,chunked}.rs`, `audio_toolkit/chunking.rs` | Por lotes, streaming nativo y troceado en vivo |
| `models` | `managers/model.rs`, `model/download.rs`, `catalog/`, `gguf_meta.rs`, `model_capabilities.rs` | Catálogo embebido, descarga reanudable y verificada, capacidades |
| `coordinator` | `transcription_coordinator.rs` | Máquina de estados mantener/alternar con fuentes múltiples |
| `output` | `clipboard.rs`, `paste_tx/`, `input.rs` | Pegado fiable con restauración del portapapeles tras el recibo |
| `shortcuts` | `shortcut/handy_keys.rs`, crate `handy-keys` | Atajos globales (solo backend `handy-keys`) |
| `settings` | nuevo | `Settings` reducido, serializado a JSON |
| `profiles` | nuevo | Perfiles en TOML |
| `text` | nuevo + `audio_toolkit/text.rs` | Pipeline de texto (sección 5) |
| `notices` | `notices.rs` simplificado | Códigos de aviso y niveles |

**Contrato con la interfaz** (sustituye `AppHandle`, los 135 comandos y los 61 `emit`):

```rust
pub struct Core { /* … */ }

impl Core {
    pub fn start(config: CoreConfig) -> Result<(Core, Receiver<CoreEvent>), CoreError>;
    pub fn input(&self, input: DictationInput);        // pulsaciones de cualquier fuente
    pub fn settings(&self) -> Settings;
    pub fn update_settings(&self, f: impl FnOnce(&mut Settings)) -> Result<(), CoreError>;
    pub fn profiles(&self) -> Vec<Profile>;
    pub fn save_profile(&self, p: Profile) -> Result<(), CoreError>;
    pub fn set_active_profile(&self, id: &ProfileId) -> Result<(), CoreError>;
    pub fn models(&self) -> Vec<ModelInfo>;
    pub fn download_model(&self, id: &ModelId);
    pub fn select_model(&self, id: &ModelId) -> Result<(), CoreError>;
    pub fn audio_devices(&self) -> Vec<AudioDevice>;
    pub fn shutdown(self);
}

pub enum DictationInput {
    Press(InputSource), Release(InputSource), Toggle(InputSource), Cancel(InputSource),
}
pub enum InputSource { Keyboard, Device(DeviceId), Tray, Cli }

pub enum CoreEvent {
    State(DictationState),                 // Idle, Recording, Transcribing, Pasting
    Level(f32),
    LiveText { committed: String, tentative: String },
    Pasted { text: String },
    Notice(Notice),
    DownloadProgress { model: ModelId, done: u64, total: u64 },
    ModelsChanged,
    SettingsChanged,
}
```

`medict-core` no depende de Slint ni de ningún toolkit; se prueba sin ventana. Las firmas exactas se ajustan durante la implementación, pero la forma (métodos para mandar, canal para recibir) es fija.

### 3.2 `medict-devices`

- `hidapi` para enumerar, leer informes y escribir LEDs; sondeo de conexión/desconexión.
- **Perfiles de dispositivo como datos** (`devices/*.toml`): VID/PID, nombre, y para cada botón el byte/bit (o valor) del informe; para cada LED, el informe de salida.
- API:

```rust
pub enum DictationButton {
    Record, Stop, Play, Rewind, FastForward, EndOfLetter, Insert,
    F1, F2, F3, F4, Trigger, Other(u8),
}
pub enum DeviceEvent {
    Connected(DeviceInfo), Disconnected(DeviceId),
    Button { device: DeviceId, button: DictationButton, pressed: bool },
    RawReport { device: DeviceId, bytes: Vec<u8> },   // solo en modo diagnóstico
}
pub enum Led { Off, Record, Standby, Insert }
```

- **Modelos de la fase uno:** SpeechMike III, Premium, Premium Touch, Premium Air y SpeechOne; PowerMic II, III y 4. Los VID/PID e informes se toman de proyectos de ingeniería inversa (speechmike-ptt, libspeechmike) y **se validan con el hardware del usuario** (ver sección 10).
- **Modo diagnóstico:** muestra cada informe y los bits que cambian, para crear el perfil de un modelo nuevo sin recompilar.
- Linux: se distribuye una regla `udev` para acceso a `hidraw`. SpeechMike debe estar en modo HID de fábrica (no emulación de teclado); se documenta.

### 3.3 `medict-app`

- Arranca `Core` y `medict-devices`, reenvía `CoreEvent` al hilo de Slint con `slint::invoke_from_event_loop`.
- Traduce `DeviceEvent::Button` a `DictationInput` según el mapeo de botones de `Settings`.
- Actualiza LEDs según `DictationState`.
- Contiene bandeja, píldora, ventana de ajustes y asistente de primer arranque (sección 6).
- Instancia única + CLI (`--toggle-transcription`, `--cancel`, `--start-hidden`) mediante socket local.
- El mismo binario actúa como worker de transcripción cuando recibe el flag correspondiente.

## 4. Flujo de un dictado

```
 Atajo ───────────┐
 Botón SpeechMike ┼─► coordinator ─► audio (graba + VAD) ─► engine (proceso hijo)
 Botón PowerMic ──┘        │                                     │ texto crudo / fragmentos
                           │                                     ▼
                           │                      text::pipeline (perfil + idioma)
                           ▼                                     │
               CoreEvent → interfaz y LEDs ◄── output (pegado) ◄─┘
```

- El coordinador conserva la lógica actual (gracia de liberación por auto-repetición en X11, pulsaciones encoladas mientras procesa, cancelación) y añade `InputSource`.

### 4.1 Streaming y troceado

- **Streaming nativo** cuando el modelo lo soporta (Moonshine Streaming, familia Parakeet): texto `committed` (inmutable) + `tentative`.
- **Troceado en vivo** con el resto (Whisper): se corta en pausas mientras se graba.
- **Parámetros configurables** (antes constantes en `chunking.rs`):

| Ajuste | Defecto | Rango |
|---|---|---|
| Duración objetivo del trozo | 30 s | 5–30 s |
| Mínimo | 5 s | 2 s – objetivo |
| Máximo | 40 s | objetivo – 60 s |
| Pausa mínima para cortar | 100 ms | 50–1000 ms |

  La interfaz advierte que trozos más cortos responden antes pero pueden perder precisión.

- **Modo de salida del streaming:**
  - *Vista previa y pegar al final* (defecto): la píldora muestra el texto en vivo; al terminar se pega el resultado completo procesado.
  - *Escritura progresiva* (opcional): cada fragmento `committed` se procesa y se pega al confirmarse. Se detiene si cambia la ventana activa durante el dictado y se avisa con un `Notice`.

## 5. Pipeline de texto (`medict-core::text`)

Etapas puras `fn(&TextChunk, &Profile, &LangRules) -> TextChunk`, en este orden:

1. **Números y unidades** (normalización inversa):
   - Cardinales y decimales: "tres coma cinco" → `3,5` (es) / "three point five" → `3.5` (en). La palabra "coma"/"point" entre números es decimal, no puntuación.
   - Unidades clínicas: mg, g, mcg, ml, l, kg, cm, mm, mmHg, lpm/bpm, rpm, UI/IU, %, °C. "cinco miligramos" → `5 mg`.
   - Presión arterial: "ciento veinte sobre ochenta" → `120/80`.
   - Temperatura: "treinta y siete coma dos grados" → `37,2 °C`.
2. **Puntuación**, según el modo del perfil:
   - *Automática:* se conserva la del modelo.
   - *Dictada:* se elimina la puntuación del modelo y se aplican comandos hablados.
   - *Híbrida:* se conserva la del modelo y los comandos hablados se aplican además.
   - Comandos (es): coma, punto, punto y seguido, punto y aparte, nueva línea, nuevo párrafo, dos puntos, punto y coma, abrir/cerrar paréntesis, abrir/cerrar interrogación, abrir/cerrar exclamación, guion, comillas. Equivalentes en inglés.
3. **Vocabulario y reemplazos** del perfil (coincidencia por palabra completa, sin distinguir mayúsculas salvo indicación).
4. **Limpieza:** muletillas, espacios, mayúscula tras punto y al inicio.

- **Reglas por idioma como datos:** `rules/es.toml`, `rules/en.toml` (comandos, palabras numéricas, unidades, separador decimal). Añadir un idioma no requiere código.
- **Fragmentos:** cada etapa recibe un `TextChunk { text, carry }`, donde `carry` es la cola sin resolver del fragmento anterior (p. ej. "tres coma" esperando "cinco"). El pipeline sobre el texto completo y sobre los fragmentos debe dar el mismo resultado; un test lo comprueba.
- **Vocabulario como sesgo del modelo:** los términos del perfil activo también se pasan como prompt inicial (mecanismo actual de *custom words*).
- **Registro para el subproyecto 2:** se define `DictationRecord { audio_ref, raw_text, final_text, profile, lang, timestamp }`. En la fase uno **no se guarda nada**.

### 5.1 Perfiles

```toml
# profiles/cardiologia.toml
name = "Cardiología"
language = "es"
punctuation = "hybrid"          # auto | dictated | hybrid
numbers = true
vocabulary = ["fibrilación auricular", "ecocardiograma", "bisoprolol"]

[[replacements]]
from = "fa"
to = "FA"
```

Hay un perfil activo; se cambia desde la bandeja, la ventana de ajustes o un botón del dictáfono.

## 6. Interfaz (Slint)

1. **Bandeja:** `SystemTrayIcon` de Slint. Menú: Empezar/Parar, Perfil activo ▸, Ajustes, Salir. Iconos por estado (reposo, grabando, transcribiendo, aviso). Si la bandeja de Slint no soporta submenús en las tres plataformas, se usa el crate `tray-icon` (ver riesgo R1).
2. **Píldora flotante:** sin marco, transparente, siempre encima, sin robar foco, sin capturar clics. Estados: grabando (nivel), transcribiendo, vista previa en vivo (crece a panel), aviso.
   - Windows: `WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT` vía la ventana nativa.
   - macOS: `NSPanel` no activante vía `objc2`.
   - Linux X11: atributos de winit.
   - Linux Wayland: sin píldora en la fase uno; estado en la bandeja y notificación del sistema.
3. **Ajustes** (barra lateral): General · Modelos · Texto y perfiles · Dictáfonos (dispositivos, prueba en vivo, mapeo, LEDs, diagnóstico) · Avanzado (troceado, salida de streaming) · Acerca de (versión, licencias, aviso *Made with Slint*).
4. **Primer arranque:** permisos (micrófono; accesibilidad en macOS), elegir y descargar un modelo, dictado de prueba.

Textos con `@tr()` (gettext), catálogos `es` y `en`. Tema según el sistema. Los iconos de medict (micrófono) ya están en `src-tauri/icons` y `src-tauri/resources` y se mueven a `crates/medict-app/assets`.

## 7. Errores

- `Notice { code, level, detail }`; nivel *Error* (no hubo resultado) o *Warning* (resultado distinto del esperado). Los textos viven en la interfaz.
- Se mantienen: recuperación del worker con reintento en CPU, aviso de micrófono en silencio, aviso de pegado fallido, fallo de descarga.
- Nuevos: dictáfono desconectado durante un dictado, cambio de ventana durante escritura progresiva, perfil o reglas inválidos (se usa el último válido y se avisa).
- Nunca se pierde un dictado en silencio: si el pegado falla, el texto queda en el portapapeles y se avisa.

## 8. Persistencia y empaquetado

- Carpeta de datos de la app (`com.ajroas.medict`): `settings.json`, `profiles/*.toml`, `models/`, `logs/` (rotación).
- No hay migración desde la configuración de Handy.
- Inicio automático con `auto-launch`.
- Empaquetado con `cargo-packager`: MSI/NSIS (Windows), DMG/.app (macOS), DEB/RPM/AppImage (Linux), incluyendo las librerías de transcribe.cpp como hoy (`scripts/ci/stage-transcribe-libs.sh`, lógica de `build.rs`).
- Sin actualizador ni firma en la fase uno.

## 9. Pruebas

- **Pipeline de texto:** tablas de casos es/en por etapa; test de equivalencia texto completo vs. fragmentado.
- **Coordinador y troceado:** se portan los tests existentes.
- **Dispositivos:** tests de decodificación con volcados HID reales grabados en modo diagnóstico.
- **Integración:** `Core` + WAV de prueba → texto final esperado, sin interfaz.
- **Rendimiento:** memoria en reposo y tiempo hasta bandeja lista, comparados con Handy v0.10.3 en la misma máquina (criterio de éxito).
- **Interfaz:** lista de comprobación manual por plataforma; pruebas básicas con el backend de testing de Slint.
- Requisito de compilación local: CMake instalado (lo necesita `transcribe-cpp`).

## 10. Riesgos y datos pendientes

| Id | Riesgo / dato | Mitigación |
|---|---|---|
| R1 | La bandeja de Slint 1.17 podría no soportar submenús en todas las plataformas | Prueba rápida al inicio; alternativa `tray-icon` |
| R2 | Píldora sin foco y sin clics requiere código por plataforma | Acceso a la ventana nativa desde Slint; prueba temprana en Windows y macOS |
| R3 | Wayland sin *layer-shell* | Sin píldora en Wayland en la fase uno; documentado |
| R4 | Protocolos HID de SpeechMike/PowerMic no documentados | Perfiles como datos + modo diagnóstico + validación con hardware real |
| R5 | Reglas de números/puntuación con falsos positivos ("punto de vista") | Tests de tabla con frases reales; modo automático por defecto |
| R6 | Licencia de Slint | Licencia *Royalty-free*: mostrar *Made with Slint* en Acerca de |
| P1 | **Validación con hardware real** | El usuario tiene acceso a varios modelos de SpeechMike y PowerMic; se probarán cuando `medict-devices` y el modo diagnóstico estén listos, y los perfiles se ajustarán con esos volcados |
