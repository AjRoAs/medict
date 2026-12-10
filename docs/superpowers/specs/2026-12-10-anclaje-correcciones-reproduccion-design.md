# Anclaje a un campo, bloc de dictado, registro de correcciones y reproducción del audio — Diseño

- **Fecha:** 2026-12-10
- **Estado:** pendiente de revisión
- **Relación:** amplía el *Subproyecto 2 — Personalización por correcciones* de la especificación de la fase uno (`2026-12-10-medict-nativo-slint-design.md`) y prepara los datos del *Subproyecto 3 — Fine-tuning*.
- **Plataforma:** Windows primero. macOS (Accessibility API) y Linux (AT-SPI) quedan diseñados como backends posteriores (§5.6).

## 1. Objetivo y contexto

Cuatro funciones pedidas por el usuario, que comparten una misma base (un almacén de dictados):

1. **Anclaje:** fijar el dictado a un campo de texto concreto, de modo que el texto llegue ahí aunque el campo no tenga el foco o su ventana esté debajo de otra aplicación.
2. **Registro de correcciones:** guardar lo que el usuario corrige a mano sobre el texto dictado, para reentrenar, generar una LoRA o hacer fine-tuning más adelante.
3. **Reproducción:** con el cursor sobre un texto dictado, el botón Play del dictáfono reproduce el audio de ese texto.
4. **Bloc de dictado integrado:** un editor de texto propio de medict, para dictar ahí cuando la aplicación de trabajo no admite dictado en segundo plano (web, Citrix, escritorio remoto, aplicaciones elevadas), revisar y luego enviar el texto a esa aplicación.

**Situación actual (comprobada en el código):**

- El texto se pega en la ventana activa (`output::active_window_id`, `GetForegroundWindow`) por portapapeles o teclas simuladas. Ambos caminos necesitan el foco.
- El audio se transcribe y se descarta (`stop_recording` → `TranscriptionManager::transcribe_recording` en `core.rs`). No hay historial.
- El dictáfono ya decodifica `DictationButton::Play`, `Rewind`, `FastForward`, pero `ButtonAction` no tiene acciones de reproducción.
- `transcribe-cpp` 0.6 ya devuelve segmentos, **palabras con `t0_ms`/`t1_ms`** y **tokens con probabilidad `p`**, si se piden marcas de tiempo (`timestamps` en las opciones de `run`). El catálogo marca qué modelos lo admiten (`capabilities.timestamps`). medict hoy no las pide.
- No hay salida de audio en `medict-core`; `handy-cpal` ya está en el árbol de dependencias (vía `handy-recorder`).

**Criterio de éxito:**

- Con un campo anclado en una aplicación Win32 clásica o en Word, dictar con su ventana tapada deja el texto en ese campo, en su posición de cursor, sin cambiar el foco.
- Tras editar a mano un informe dictado, la exportación produce pares *(audio, texto del modelo, texto corregido)* utilizables por un script de fine-tuning, sin intervención manual.
- Con el cursor dentro de un fragmento dictado, Play reproduce su audio en menos de 300 ms.
- En cualquier aplicación, incluida una sesión Citrix, el usuario puede dictar en el bloc, corregir, escuchar el audio y enviar el texto con una sola acción.

## 2. Alcance

### Dentro

- Almacén local de dictados (audio + textos + origen + marcas de tiempo), **desactivado por defecto** y con su política de privacidad (§4).
- Anclaje en Windows para: controles Edit/RichEdit, controles con `ValuePattern` de UI Automation (WPF, WinUI, la mayoría de .NET), Microsoft Word; y "anclaje con salto" (traer, pegar, devolver el foco) para el resto.
- Detección de correcciones por relectura del campo y exportación de un conjunto de datos.
- Acciones de dictáfono: reproducir, parar, retroceder y avanzar sobre el audio del texto bajo el cursor.
- Bloc de dictado integrado (§8): ventana propia, destino de dictado, reproducción y correcciones exactas, envío a la aplicación de trabajo.
- Ajustes e indicadores en la interfaz.

### Fuera

- El entrenamiento en sí (LoRA/fine-tuning) y la carga del modelo resultante: Subproyecto 3.
- Aprendizaje automático de reemplazos o vocabulario a partir de las correcciones (se deja el hueco en §6.5, sin implementarlo).
- Leer o escribir en Citrix, escritorio remoto y aplicaciones que no exponen sus controles: no es posible desde fuera. Para ellas, el camino es el bloc (§8) y enviar el texto con portapapeles o teclas simuladas.
- Texto con formato en el bloc (negritas, listas, tablas): solo texto plano.
- Sincronizar el almacén entre equipos o subirlo a ningún servidor.

## 3. Decisiones que debe tomar el usuario antes de implementar

Estas preguntas condicionan el diseño y no se pueden resolver desde el código:

| # | Pregunta | Por qué importa | Propuesta por defecto |
|---|---|---|---|
| D1 | ¿En qué aplicaciones se dicta (HIS/RIS, Word, web, Citrix)? | Decide qué backends de anclaje (§5.3) valen la pena y si el anclaje es viable. | Medir primero con la herramienta de diagnóstico (§5.7) en las aplicaciones reales. |
| D2 | ¿Cuánto tiempo se guardan audio y textos? | Datos de pacientes en disco. | 30 días; lo marcado para entrenamiento, hasta exportarlo o borrarlo. |
| D3 | ¿Cifrado en reposo? | Un portátil perdido expone audio clínico. | Sí: DPAPI de Windows ligado al usuario (§4.3). |
| D4 | ¿Se anonimiza al exportar? | Los pares de entrenamiento contienen nombres, fechas, números de historia. | Exportar sin anonimizar pero solo con confirmación explícita; anonimización como trabajo posterior. |
| D5 | ¿Quién puede exportar? | Normativa del centro. | Cualquiera con la sesión de Windows; la exportación queda registrada en el log. |
| D6 | ¿Requisitos legales del centro (RGPD, ley local, comité de ética para usar datos en entrenamiento)? | Puede prohibir el registro o exigir consentimiento informado. | Bloqueante: no activar el registro para uso real sin esta respuesta. |

## 4. Almacén de dictados (`medict-core::store`)

Base común de las tres funciones.

### 4.1 Qué se guarda por dictado

```text
DictationRecord {
    id: Uuid,                     // también nombre del archivo de audio
    started_at, ended_at: DateTime<Utc>,
    profile_id: String,
    model_id: String,
    language: Option<String>,
    audio: AudioRef,              // archivo .wav (16 kHz mono f32→i16) o cifrado (§4.3)
    raw_text: String,             // salida del modelo, sin pipeline
    inserted_text: String,        // lo que se escribió en el campo, tras el pipeline
    words: Vec<WordTiming>,       // texto, t0_ms, t1_ms, p (confianza); vacío si el modelo no da marcas
    raw_to_inserted: Vec<SpanMap>,// correspondencia de tramos raw → inserted (§4.4)
    target: Option<TargetInfo>,   // dónde se insertó (§5.2)
    insertion: Option<Insertion>, // posición y contexto (unas palabras antes y después) en el campo
    status: Fresh | Reviewed { final_text, diff } | Discarded,
    for_training: bool,           // marcado para exportar
}
```

### 4.2 Disposición en disco

```text
<data_dir>/dictations/
    index.sqlite            // metadatos y textos (una tabla, consultas por fecha/estado/target)
    audio/2026/12/<id>.wav  // o .wav.dpapi si va cifrado
```

- SQLite (`rusqlite`, con `bundled`) en lugar de JSON por línea: hacen falta búsquedas por texto y por ventana para la reproducción (§7) y borrados por fecha.
- Escritura en un hilo propio con cola; el dictado nunca espera al disco. Si la escritura falla se emite un `Notice` y se sigue dictando.

### 4.3 Privacidad

- **Desactivado por defecto.** Se activa en Ajustes con un texto que explica qué se guarda y dónde.
- **Cifrado:** audio y textos cifrados con DPAPI (`CryptProtectData`, ámbito de usuario). Solo la misma cuenta de Windows puede leerlos. En macOS/Linux, la clave en el llavero del sistema (fase posterior).
- **Retención:** tarea de limpieza al arrancar y cada hora que borra lo caducado (D2). Borrado seguro no es posible en SSD; se documenta.
- **Borrar todo:** botón en Ajustes, con confirmación.
- **Pausa:** acción de dictáfono/atajo "No guardar este dictado" y una opción por perfil ("este perfil nunca guarda").
- Nada sale del equipo. La exportación (§6.4) escribe en una carpeta que elige el usuario.

### 4.4 Correspondencia raw → insertado

El pipeline de texto (`text::process`) cambia el texto: puntuación, números ("tres miligramos" → "3 mg"), reemplazos. Para reproducir el audio de una palabra insertada y para separar correcciones del pipeline de correcciones del usuario, el pipeline debe devolver, además del texto, una lista de tramos `(rango en raw, rango en inserted)`. Es un cambio en `text/` que no altera su salida: solo añade la traza.

### 4.5 Marcas de tiempo

- Si el modelo las admite (`capabilities.timestamps`), se piden en `run` y se guardan las palabras con `t0_ms`, `t1_ms` y la probabilidad media de sus tokens.
- En streaming y en troceado, los tiempos de cada trozo se desplazan por su inicio en la grabación al unirlos (`join_transcripts`).
- Si el modelo no las da: solo se guardan los límites de cada trozo (el troceado ya los conoce). La reproducción será por trozo, no por palabra.

## 5. Anclaje a un campo

### 5.1 Experiencia de uso

- **Anclar:** con el cursor en el campo deseado, el usuario pulsa el atajo "Anclar al campo actual" (configurable) o un botón del dictáfono asignado a `ButtonAction::AnchorToFocused`. medict guarda la referencia al campo con el foco en ese momento.
- **Indicador:** la píldora muestra un icono de ancla y el nombre de la aplicación (y del campo si UI Automation lo da). El menú de la bandeja muestra "Anclado a: <aplicación>" con la opción "Soltar ancla".
- **Dictar:** mientras hay ancla, todo dictado va a ese campo, esté o no delante.
- **Soltar:** atajo, botón, menú de la bandeja, o automáticamente si el campo deja de existir (ventana cerrada), con un `Notice`.
- Sin ancla, el comportamiento es el de hoy (ventana activa).

### 5.2 Identidad del campo (`TargetInfo`)

```text
TargetInfo {
    process_id, process_name,       // p. ej. "RIS.exe"
    top_hwnd, control_hwnd: Option<HWND>,
    uia_runtime_id: Option<Vec<i32>>,
    automation_id, name, class_name, control_type,
    backend: TargetBackend,          // el elegido al anclar (§5.3)
}
```

Antes de cada inserción se comprueba que el campo sigue vivo (`IsWindow`, mismo proceso, mismo `RuntimeId`). Si no, se intenta reencontrarlo en la misma ventana por `AutomationId` + `ClassName`. Si tampoco, el texto se deja en el portapapeles y se avisa (`Notice::AnchorLost`).

### 5.3 Backends de inserción (`medict-core::target`)

Un trait con una implementación por tipo de control. Se elige al anclar, en este orden, según lo que el control admite:

```rust
trait TextTarget {
    fn insert_at_caret(&self, text: &str) -> Result<InsertReport, TargetError>;
    fn read_text(&self) -> Result<String, TargetError>;          // para correcciones (§6)
    fn caret(&self) -> Result<Option<usize>, TargetError>;       // para reproducción (§7)
    fn is_alive(&self) -> bool;
}
```

| Backend | Controles | Inserción sin foco | Notas |
|---|---|---|---|
| `Win32Edit` | Edit, RichEdit (WinForms, Delphi, VB6, MFC) | `SendMessageW(EM_REPLACESEL, TRUE, text)` en la posición de selección del propio control | El más fiable. Conserva el deshacer del control. `EM_GETSEL`/`WM_GETTEXT` para leer. |
| `UiaValue` | Controles con `ValuePattern` y sin `TextPattern` editable (WPF `TextBox`, WinUI) | Leer `Value`, combinar en la posición del cursor guardada, `SetValue` | Pierde el deshacer de la aplicación. Se avisa en la interfaz. Inviable en textos de más de ~50 kB. |
| `WordCom` | Microsoft Word | COM: `Application.Selection` del documento anclado, o un `Range` guardado | El cursor de Word es por documento, así que funciona con la ventana tapada. |
| `FocusHop` | Todo lo demás (navegadores, Electron, Java) | Traer la ventana al frente (`SetForegroundWindow` con el truco de `AttachThreadInput`), enfocar el control por UIA (`SetFocus`), pegar con el camino actual, devolver el foco a la ventana anterior | Parpadeo visible. Puede fallar si Windows niega el primer plano; entonces portapapeles + `Notice`. |

- **Procesos elevados:** si la aplicación anclada corre como administrador y medict no, Windows (UIPI) bloquea `SendMessage` y UIA. Ya existe `foreground_window_is_elevated`; se extiende a la ventana anclada y se avisa al anclar.
- **Escritura progresiva (streaming):** con ancla, cada fragmento confirmado se inserta con el backend del ancla. El aviso actual `FocusChangedDuringProgressive` deja de aplicar con ancla (el foco ya no importa).
- **Hilo:** UI Automation y COM viven en un hilo propio con COM inicializado (STA para Word), alimentado por un canal; nunca en el hilo de la interfaz.

### 5.4 Cambios en `output`

`output::paste` pasa a recibir un destino: `Target::Active` (hoy) o `Target::Anchored(Arc<dyn TextTarget>)`. La transacción de portapapeles se usa solo en `Active` y `FocusHop`.

### 5.5 Coordinador

- Nuevas entradas: `DictationInput::Anchor`, `DictationInput::ReleaseAnchor`.
- El ancla es estado del coordinador, no de la grabación: sobrevive entre dictados.
- `CoreEvent::AnchorChanged(Option<AnchorSummary>)` para la píldora, la bandeja y los ajustes.

### 5.6 Otras plataformas (diseño, no implementación)

- **macOS:** `AXUIElement` del campo; `AXValue`/`kAXSelectedTextAttribute` para insertar sin foco donde la aplicación lo permita; si no, salto de foco.
- **Linux:** AT-SPI `EditableText.InsertText`, bien soportado en GTK/Qt; en X11/Wayland sin AT-SPI, salto de foco solo en X11.

**Soporte actual por plataforma.** Lo que depende del campo (lectura del control con foco, diagnóstico, anclaje, reproducción fuera del bloc, revisión de correcciones fuera del bloc) solo existe en Windows; todo el código Win32/UIA/DPAPI está tras `#[cfg(windows)]`. En macOS y Linux:

- `FocusReader` y el diagnóstico responden `TargetError::Unsupported` (`--inspect-target` lo dice y sale con error).
- Anclar emite `AnchorUnavailable`; el destino sigue siendo la ventana activa o el bloc.
- Play fuera del bloc no hace nada (`play_at_focus` devuelve `false`) y el bloc reproduce como siempre.
- Las correcciones solo se registran desde el bloc; la exportación funciona igual.
- El envío del bloc a la ventana anterior no puede traerla al frente: el texto queda en el portapapeles con `NotepadSendFailed`.
- El almacén se guarda sin cifrar (se registra una vez en el log).

### 5.7 Herramienta de diagnóstico

Antes de prometer el anclaje en una aplicación concreta, una opción oculta (`--inspect-target` o un botón en Avanzado) que, con el foco en un campo, escribe en el log qué expone: clase, patrones UIA, si acepta `EM_REPLACESEL`, si es elevado. Sirve para responder D1 con datos.

## 6. Registro de correcciones

### 6.1 Cuándo se relee el campo

Tras insertar, el dictado queda `Fresh`. Se relee el campo con `read_text` cuando ocurre lo primero de:

- el usuario dicta otra vez en el mismo campo (antes de insertar lo nuevo);
- el campo pierde el foco durante más de 10 s o el usuario cambia de campo/ventana;
- el usuario suelta el ancla;
- pasan 15 minutos desde la inserción;
- acción manual "Revisar último dictado" (atajo o botón).

Si el campo ya no existe, el dictado se marca `Reviewed` sin cambios conocidos (sin par de corrección).

### 6.2 Localizar el texto dictado dentro del campo

Las posiciones se desplazan cuando el usuario edita, así que no basta con el desplazamiento de la inserción:

1. Buscar `inserted_text` exacto; si aparece una vez, ya está.
2. Si no, alinear por contexto: las palabras de antes y después guardadas en `insertion`, y una búsqueda aproximada (distancia de edición por palabras) en una ventana alrededor de la posición original.
3. Si la mejor coincidencia queda por debajo de un umbral (p. ej. 60 % de palabras en común), se descarta: el texto se reescribió demasiado para ser una corrección.

### 6.3 Comparar y clasificar

- Alineado por palabras (Levenshtein a nivel de palabra) entre `inserted_text` y el fragmento encontrado.
- Cada diferencia se clasifica:
  - **Reconocimiento:** sustitución de 1–3 palabras con alta similitud fonética o de caracteres ("ecogénico" → "hipoecogénico"), o palabras con baja confianza `p`. Es lo útil para entrenar.
  - **Pipeline:** la diferencia cae en un tramo transformado por el pipeline (§4.4), por ejemplo un número mal formateado. Se registra aparte: corrige reglas, no el modelo.
  - **Redacción:** inserciones o borrados largos, reordenaciones. No se usan para entrenar.
- El texto corregido que se usa como referencia de entrenamiento se reconstruye **en el espacio raw**: se aplican solo las correcciones de reconocimiento sobre `raw_text` mediante `raw_to_inserted`. Así el par audio→texto no hereda las transformaciones del pipeline.

### 6.4 Exportación del conjunto de datos

Desde Ajustes, "Exportar datos de entrenamiento" a una carpeta:

```text
export-2026-12-10/
    manifest.jsonl     // una línea por dictado
    audio/<id>.wav     // descifrado, 16 kHz mono PCM16
    README.md          // qué contiene, fecha, filtros usados, aviso de datos de pacientes
```

Cada línea de `manifest.jsonl`:

```json
{"audio_filepath": "audio/<id>.wav", "duration": 12.4, "text": "<referencia corregida en espacio raw>",
 "pred_text": "<raw_text>", "lang": "es", "model": "<model_id>", "profile": "<profile_id>",
 "corrections": [{"from": "ecogénico", "to": "hipoecogénico", "t0_ms": 3120, "t1_ms": 3810, "kind": "recognition"}]}
```

- `audio_filepath`, `duration`, `text` siguen el formato de manifiesto de NeMo (Parakeet, Canary) y se convierten trivialmente al de Hugging Face `datasets` (Whisper).
- Filtros al exportar: rango de fechas, perfil, modelo, "solo con correcciones de reconocimiento", "incluir dictados sin corregir" (útiles como ejemplos positivos).
- Para trozos largos, opción de cortar el audio por segmentos usando las marcas de tiempo, con un máximo de 30 s por ejemplo (límite habitual de entrenamiento).

### 6.5 Hueco para aprendizaje de reglas (fuera de alcance)

Las correcciones de tipo *pipeline* y las sustituciones de reconocimiento repetidas son candidatas a reemplazos o vocabulario del perfil. Se dejan consultables en el almacén; proponerlas al usuario es trabajo posterior.

## 7. Reproducción desde el dictáfono

### 7.1 Acciones

`ButtonAction` gana:

- `PlayDictationAudio`: reproduce desde la palabra bajo el cursor. Pulsado otra vez, pausa.
- `StopPlayback`.
- `SeekBack(ms)` / `SeekForward(ms)`: por defecto 3 s, para Rewind/FastForward.

Mapeo por defecto en SpeechMike: Play → `PlayDictationAudio`, Stop → `StopPlayback`, Rewind/FastForward → `SeekBack`/`SeekForward`. Solo cuando el almacén está activado; si no, Play no hace nada y la interfaz lo explica.

Un `settings.json` anterior a estas acciones no las nombra: al cargar, cada botón que falte en `button_map` recibe su acción por defecto. Por eso desasignar un botón en Ajustes guarda `None` en vez de borrar la entrada.

### 7.2 Encontrar el dictado bajo el cursor

1. Determinar el campo con el foco (o el anclado) y su `TargetInfo`.
2. Leer el texto y la posición del cursor: `EM_GETSEL` + `WM_GETTEXT` en Win32; `TextPattern.GetSelection` + `DocumentRange` en UIA; `Selection.Start` en Word.
3. Buscar en el almacén los dictados insertados en ese campo (mismo proceso y control) en los últimos N días, del más reciente al más antiguo, y localizarlos en el texto con el mismo método de §6.2.
4. El dictado cuyo fragmento contiene el cursor es el elegido. La palabra bajo el cursor se lleva al espacio raw (§4.4) y de ahí a `t0_ms`.
5. Si no hay coincidencia: un pitido corto y un `Notice` leve ("Este texto no tiene audio guardado").

### 7.3 Salida de audio

- Nuevo módulo `audio::playback` sobre `cpal` (ya presente vía `handy-cpal`), en el dispositivo de salida por defecto.
- Durante la reproducción, la píldora muestra el estado ("Reproduciendo · 0:07 / 0:24") y, si es posible, se resalta el fragmento en el campo con una selección (`EM_SETSEL` / `TextRange.Select`), sin mover el foco.
- Empezar a grabar detiene la reproducción.
- Si la opción de silenciar mientras se graba está activa, no afecta a la reproducción.

## 8. Bloc de dictado integrado

### 8.1 Para qué

Un destino que **siempre funciona**, porque es de medict: no depende de UI Automation, del foco ni de lo que exponga otra aplicación. Cubre:

- aplicaciones donde el anclaje no es posible (web sin campos accesibles, Citrix, escritorio remoto, procesos elevados);
- redactar un informe entero con calma, revisarlo escuchando el audio y enviarlo de una vez;
- un registro de correcciones **exacto**, porque medict ve cada edición (§8.5).

### 8.2 Experiencia de uso

- **Abrir:** atajo configurable, menú de la bandeja ("Bloc de dictado"), o un botón del dictáfono con `ButtonAction::ToggleNotepad`. Se abre junto a la aplicación de trabajo, con opción "siempre encima".
- **Dictar:** mientras el bloc está abierto y marcado como destino (interruptor en su barra, activo por defecto al abrirlo), todo dictado entra en él, en la posición del cursor del bloc, **tenga o no el foco**. La píldora muestra "Bloc" como destino. Si el bloc tiene ancla y destino a la vez, manda el bloc.
- **Editar:** como un editor de texto plano; deshacer y rehacer propios.
- **Escuchar:** Play/Stop/Rewind/FastForward del dictáfono funcionan sobre el texto del bloc (§7), sin buscar nada: el bloc sabe qué dictado hay en cada tramo. La palabra que suena se marca con la selección.
- **Revisar:** las palabras de baja confianza (`p` bajo, §4.5) se listan en una franja bajo el texto; al pulsar una, el cursor salta a ella y suena su audio.
- **Enviar:** botón "Enviar a <aplicación>" (y atajo). Destino, por orden: el campo anclado si lo hay (§5); si no, la ventana que estaba activa justo antes de abrir o enfocar el bloc. Se envía con el camino de pegado actual (portapapeles o teclas simuladas), que también funciona en Citrix y escritorio remoto porque allí la ventana sí recibe el pegado. Tras enviar: opción de limpiar el bloc (por defecto, preguntar).
- **Otras acciones:** Copiar todo, Limpiar, Guardar como `.txt`, selector de perfil (el perfil del bloc puede ser distinto del activo).
- **Cerrar con texto sin enviar:** se pide confirmación, salvo que el almacén esté activo (el borrador queda guardado, §8.4).

### 8.3 Ventana

- `NotepadWindow` en Slint, con el mismo tema que los ajustes: barra superior (destino sí/no, perfil, Enviar), área de texto, franja de palabras dudosas, barra inferior (palabras, duración del audio, estado de guardado, tiempo "0:07 / 0:24", controles de reproducción y "siempre encima").
- Controles de reproducción en el orden del dictáfono, como botones de icono (`IconBtn` del tema, 34×30 px, con nombre accesible): Retroceder, Reproducir/Pausa (el principal, en acento), Detener, Avanzar. Retroceder/Detener/Avanzar se desactivan si no suena nada; Retroceder/Avanzar mueven `playback.seek_ms`, igual que los botones del dictáfono.
- Mientras suena, una línea de progreso de 3 px (`Theme.line`, relleno `Theme.accent`) sobre la barra inferior, con rol de indicador de progreso. No es arrastrable.
- La palabra que suena se marca con la selección del editor (`accent-soft`) y el editor recibe el foco al empezar, para que la selección se vea.
- El editor no puede ser el `TextEdit` estándar: en Slint 1.19 solo expone `set-selection-offsets` y no publica la posición del cursor, que hace falta para insertar en su sitio y para Play. Se construye sobre el elemento base `TextInput` (posición de cursor y ancla en bytes) dentro de un `Flickable`, con su propio deshacer.
- Sin formato dentro del texto (Slint no admite estilos por tramo en un campo editable): por eso las dudosas van en la franja aparte y no subrayadas.

### 8.4 Persistencia

- Con el almacén activo: el borrador se guarda cifrado en el almacén cada pocos segundos y al cerrar, con la misma retención (§4.3). Lista de borradores recientes en el menú del bloc.
- Con el almacén desactivado: el texto solo vive en memoria; no se guarda audio, así que Play solo funciona en la sesión actual con el audio retenido en memoria hasta cerrar el bloc.

### 8.5 Correcciones exactas

El bloc mantiene una lista de tramos `(rango en el texto, id de dictado, rango en inserted_text)`. Cada edición del usuario desplaza o recorta los tramos afectados. Al enviar, limpiar o cerrar, cada dictado pasa a `Reviewed` con su texto final exacto, sin la búsqueda aproximada de §6.2. La clasificación (§6.3) y la exportación (§6.4) son las mismas.

### 8.6 Encaje en el núcleo

- El núcleo no depende de Slint, así que el bloc entra como un destino más: `TextTarget` implementado en `medict-app` e inyectado mediante el `Host` (`Target::Notepad`). El coordinador lo trata como un ancla que nunca se pierde mientras la ventana existe.
- Evita un error sutil: si el bloc tiene el foco, el camino actual "pegar en la ventana activa" pegaría en el propio bloc con teclas simuladas. Con el bloc como destino, el texto se inserta directamente en su modelo, nunca por portapapeles.
- `CoreEvent::DestinationChanged` sustituye a `AnchorChanged` (§5.5) y cubre ventana activa, ancla y bloc.

## 9. Cambios por crate

| Crate | Cambios |
|---|---|
| `medict-core` | `store/` (SQLite, cifrado, retención, exportación); `target/` (trait, backends Windows, hilo COM/UIA, diagnóstico); `audio/playback`; `text/` devuelve la traza raw→inserted; `transcription/` pide y une marcas de tiempo; coordinador con ancla y acciones de reproducción; nuevos `Notice` (§10); ajustes nuevos. |
| `medict-devices` | Sin cambios de decodificación; mapeos por defecto nuevos para Play/Stop/Rewind/FastForward. |
| `medict-app` | Página de Ajustes "Datos y privacidad" (activar registro, retención, cifrado, exportar, borrar todo); indicador de destino (ancla o bloc) en la píldora y la bandeja; atajos de anclar y de bloc; `NotepadWindow` con su editor sobre `TextInput` y su `TextTarget`; cadenas en `en`/`es`. |

Dependencias nuevas: `rusqlite` (`bundled`), `uuid`. Características nuevas del crate `windows`: `Win32_UI_Accessibility` (UIA), `Win32_Security_Cryptography` (DPAPI), `Win32_System_Com` ya está.

Ajustes nuevos (`settings.json`):

```json
{
  "recording_store": { "enabled": false, "retention_days": 30, "encrypt": true, "review_after_minutes": 15 },
  "anchor": { "shortcut": null, "allow_focus_hop": true },
  "playback": { "seek_ms": 3000 },
  "notepad": { "shortcut": null, "always_on_top": true, "clear_after_send": "ask", "profile": null }
}
```

## 10. Errores y avisos

Nuevos `NoticeCode` (el núcleo envía códigos; la interfaz los traduce):

- `AnchorLost`: el campo anclado ya no existe; texto en el portapapeles.
- `AnchorElevated`: la aplicación anclada es administrador; no se puede escribir en ella.
- `AnchorInsertFailed`: el backend falló; texto en el portapapeles.
- `StoreWriteFailed`: no se pudo guardar el dictado (se dictó igualmente).
- `NoAudioForText`: Play sin dictado guardado bajo el cursor.
- `NotepadSendFailed`: no se pudo enviar el texto del bloc; el texto queda en el bloc y en el portapapeles.

## 11. Pruebas

- **Unitarias:** localización aproximada (§6.2) y clasificación (§6.3) con casos sintéticos; traza raw→inserted del pipeline con números, reemplazos y puntuación; desplazamiento de marcas de tiempo al unir trozos; manifiesto exportado válido; desplazamiento y recorte de tramos del bloc ante inserciones, borrados y pegados (§8.5).
- **Integración en Windows (manual + automatizable):** una aplicación de prueba propia con Edit, RichEdit, WPF TextBox y un WebView, para cada backend: insertar con la ventana tapada, leer, posición del cursor. Word con un documento de prueba.
- **Privacidad:** el archivo de audio cifrado no se puede leer con otro usuario de Windows; la limpieza por retención borra lo caducado; con el registro desactivado no se escribe nada en `dictations/`.
- **Rendimiento:** guardar un dictado no añade latencia al pegado (cola en otro hilo); Play responde en menos de 300 ms con 10 000 dictados en el índice.

## 12. Riesgos

| Riesgo | Impacto | Mitigación |
|---|---|---|
| Las aplicaciones reales (HIS/RIS web, Citrix) no exponen sus campos | El anclaje solo funciona con salto de foco o no funciona | Diagnóstico (§5.7) antes de implementar backends; empezar por los que las aplicaciones reales usan |
| Normativa impide guardar audio clínico | El registro no se puede usar en producción | D6 bloqueante; registro desactivado por defecto |
| Correcciones de redacción contaminan el conjunto de datos | Fine-tuning peor | Clasificación (§6.3) y revisión manual opcional antes de exportar |
| `SetValue` borra el historial de deshacer de la aplicación | Pérdida de trabajo del usuario al deshacer | Aviso en la interfaz al anclar con `UiaValue`; preferir otros backends |
| Windows niega el primer plano en `FocusHop` | El texto no llega | Portapapeles + `Notice`; documentar |
| El editor propio del bloc (sobre `TextInput`) tiene menos comodidades que un editor del sistema (corrector ortográfico, IME complejos) | Usuarios que prefieren su editor | Mantenerlo simple; el bloc es una herramienta de reserva, no un procesador de textos |
| Disco: audio a 16 kHz PCM16 ≈ 1,9 MB por minuto | Unos 2–3 GB al mes con uso intenso | Retención; opción futura de comprimir (FLAC/Opus) |

## 13. Fases

1. **Almacén de dictados** (§4) con marcas de tiempo y traza del pipeline, privacidad incluida, y la página de Ajustes. Base de todo lo demás.
2. **Bloc de dictado** (§8) con envío, reproducción y correcciones exactas dentro del bloc. Es la vía que funciona en cualquier aplicación y no depende de D1, así que aporta valor antes que el anclaje.
3. **Reproducción** fuera del bloc (§7), en controles Win32 y Word.
4. **Diagnóstico** (§5.7) y respuesta a D1 con las aplicaciones reales.
5. **Anclaje** (§5) con los backends que D1 justifique, más el salto de foco.
6. **Correcciones fuera del bloc y exportación** (§6).
7. macOS y Linux (§5.6), si se necesitan.

Cada fase termina con fmt, clippy, tests y una prueba manual en las aplicaciones de destino, y se especifica en detalle (plan de implementación) al empezarla.
